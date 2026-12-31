//! Bounded read lanes for the workspace daemon. Only the owner handles control
//! messages and publishes generations. A queued job pins its admission snapshot.
use super::*;
use std::sync::Weak;

type Failure = Weak<index_cache::DefinitionHit>;
type Job = Box<dyn FnOnce(&mut Server, &Sender<Failure>) + Send>;

/// Both the FIFO transport and daemon dispatcher must reserve the control
/// connection for the same RPCs, including requests from shared editors.
pub enum DaemonRoute {
    Control,
    Interactive,
    Bulk,
}

impl DaemonRoute {
    pub fn shared(envelope: &serde_json::Value) -> Self {
        let inner = &envelope["request"];
        Self::rpc(inner["method"].as_str().unwrap_or_default(), &inner["params"])
    }

    fn rpc(method: &str, params: &serde_json::Value) -> Self {
        match method {
            STATUS_REQUEST | "jabar/reindex" => Self::Control,
            "textDocument/documentSymbol" | "textDocument/definition" | "textDocument/hover" => {
                Self::Interactive
            }
            "jabar/query" | "jabar/explain" => Self::operation(params["operation"].as_str()),
            _ => Self::Bulk,
        }
    }

    pub fn operation(operation: Option<&str>) -> Self {
        match operation {
            Some("definition" | "outline" | "hover") => Self::Interactive,
            _ => Self::Bulk,
        }
    }
}

pub(super) struct Readers {
    bulk: Sender<Job>,
    interactive: Sender<Job>,
    pub(super) failed: Receiver<Failure>,
}

impl Readers {
    pub(super) fn new(sender: Sender<Message>) -> Self {
        let (tx, failed) = crossbeam_channel::unbounded();
        let lane = || {
            let (jobs, rx) = crossbeam_channel::bounded::<Job>(8);
            for _ in 0..2 {
                let (rx, sender, tx) = (rx.clone(), sender.clone(), tx.clone());
                std::thread::spawn(move || {
                    let (mut worker, _) = Server::state(sender, PositionEncoding::Utf16, None);
                    for job in rx {
                        job(&mut worker, &tx);
                        // Do not retain retired generations or keep a writer alive while idle.
                        worker.index = None;
                        worker.sqlite = None;
                        worker.source = None;
                        worker.observations = Default::default();
                        worker.coverage = None;
                        worker.index_shards = None;
                        worker.external_stale = Default::default();
                    }
                });
            }
            jobs
        };
        Self { bulk: lane(), interactive: lane(), failed }
    }

    pub(super) fn dispatch(&self, owner: &mut Server, request: Request) {
        let route = if request.method == "jabar/shared" {
            DaemonRoute::shared(&request.params)
        } else {
            DaemonRoute::rpc(&request.method, &request.params)
        };
        if owner.shutdown_requested || matches!(route, DaemonRoute::Control) {
            owner.daemon_request(request, None);
            return;
        }
        let lane =
            if matches!(route, DaemonRoute::Interactive) { &self.interactive } else { &self.bulk };
        let id = request.id.clone();
        if lane.try_send(owner.read_job(request)).is_err() {
            owner.send(
                Response::new_err(
                    id,
                    ErrorCode::RequestFailed as i32,
                    "workspace query queue is full, retry later".into(),
                )
                .into(),
            );
        }
    }
}

impl Server {
    fn read_job(&self, request: Request) -> Job {
        let root = self.workspace_root.clone();
        let config = self.config.clone();
        let index = self.index.clone();
        let sqlite = self.sqlite.clone();
        let source = self.source.clone();
        let observations = self.observations.clone();
        let external_stale = self.external_stale.clone();
        let coverage = self.coverage.clone();
        let shards = self.index_shards.clone();
        let verified = self.shards_verified;
        let keys = self.reference_cursor_keys.clone();
        let epoch = self.cache_epoch.load(Ordering::SeqCst);
        let telemetry = self.telemetry.clone();
        let startup = self.startup.loading();
        let refresh = self.refresh_running;
        let loading = self.explicit_load_running;
        Box::new(move |worker, failures| {
            worker.workspace_root = root;
            worker.config = config;
            worker.index = index;
            worker.sqlite = sqlite;
            worker.source = source;
            worker.observations = observations;
            worker.external_stale = external_stale;
            worker.coverage = coverage;
            worker.index_shards = shards;
            worker.shards_verified = verified;
            worker.reference_cursor_keys = keys;
            worker.cache_epoch.store(epoch, Ordering::SeqCst);
            worker.telemetry = telemetry;
            worker.startup = if startup { Startup::Loading } else { Startup::Ready };
            worker.refresh_running = refresh;
            worker.explicit_load_running = loading;
            worker.daemon_request(request, Some(failures));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn saturated_bulk_lane_leaves_control_and_private_outlines_available() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Example.java");
        let uri = lsp_types::Url::from_file_path(&path).unwrap();
        let abs = AbsPathBuf::try_from(root.path().to_str().unwrap()).unwrap();
        let (server, client) = Connection::memory();
        let mut owner = Server::new(server.sender, PositionEncoding::Utf16, Some(abs));
        owner.index = Some(Arc::new(SymbolIndex::default()));
        let readers = Readers::new(owner.sender.clone());
        let (started, ready) = crossbeam_channel::bounded(2);
        let (release, blocked) = crossbeam_channel::bounded::<()>(0);
        for _ in 0..2 {
            let (started, blocked) = (started.clone(), blocked.clone());
            readers
                .bulk
                .send(Box::new(move |_, _| {
                    started.send(()).unwrap();
                    let _ = blocked.recv();
                }))
                .unwrap();
        }
        for _ in 0..2 {
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        for (id, name) in [(1, "First"), (2, "Second")] {
            let params = json!({
                "request":{"id":42,"method":"textDocument/documentSymbol","params":{"textDocument":{"uri":uri}}},
                "open":[{"uri":uri,"version":1,"languageId":"java","text":format!("class {name} {{}}")}],
                "stale":[uri],"utf8":id == 1,
            });
            readers.dispatch(&mut owner, Request::new(id.into(), "jabar/shared".into(), params));
        }
        readers.dispatch(&mut owner, Request::new(3.into(), STATUS_REQUEST.into(), json!({})));
        let mut replies = std::collections::HashMap::new();
        for _ in 0..3 {
            let Message::Response(response) =
                client.receiver.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!()
            };
            assert!(response.error.is_none(), "{response:?}");
            replies.insert(response.id, response.result.unwrap());
        }
        assert_eq!(replies[&RequestId::from(1)][0]["name"], "First");
        assert_eq!(replies[&RequestId::from(2)][0]["name"], "Second");
        assert_eq!(replies[&RequestId::from(3)]["openDocuments"], 0);
        assert_eq!(replies[&RequestId::from(3)]["staleDocuments"], 0);
        drop(release);
    }
}
