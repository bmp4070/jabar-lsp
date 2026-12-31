//! FIFO workers execute reads themselves. The owner only hands out snapshots,
//! handles control operations and recovers failures of the current generation.
use super::*;
use std::ops::ControlFlow;
use std::sync::Weak;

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

pub(super) enum Event {
    Snapshot(Sender<(Workspace, u64)>),
    Control(Request, Box<Session>, Sender<Response>),
    Failed(Weak<index_cache::DefinitionHit>),
    Stop,
}

impl Event {
    pub(super) fn handle(self, owner: &mut Server) -> ControlFlow<()> {
        match self {
            Self::Snapshot(reply) => {
                let epoch = owner.cache_epoch.load(Ordering::SeqCst);
                let _ = reply.send((owner.state.clone(), epoch));
            }
            Self::Control(request, session, reply) => {
                let response = respond(request.id.clone(), || match request.method.as_str() {
                    STATUS_REQUEST => Ok(serde_json::to_value(owner.status_for(&session))?),
                    _ if owner.state.waits_for_startup(&request) => Err(wait()),
                    "jabar/reindex" => owner.reindex(request.params),
                    _ => Err(RequestError::new(ErrorCode::MethodNotFound, request.method)),
                });
                let _ = reply.send(response);
            }
            Self::Failed(generation) => {
                if let Some(current) = &owner.state.sqlite
                    && Weak::ptr_eq(&generation, &Arc::downgrade(current))
                {
                    owner.recover_sqlite();
                }
            }
            Self::Stop => return ControlFlow::Break(()),
        }
        ControlFlow::Continue(())
    }
}

fn wait() -> RequestError {
    RequestError::new(ErrorCode::RequestFailed, DAEMON_WAIT.to_owned())
}

fn respond(
    id: RequestId,
    run: impl FnOnce() -> Result<serde_json::Value, RequestError>,
) -> Response {
    match std::panic::catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(value)) => Response::new_ok(id, value),
        Ok(Err(err)) => Response::new_err(id, err.code as i32, err.message),
        Err(_) => Response::new_err(
            id,
            ErrorCode::InternalError as i32,
            "navigation handler panicked".into(),
        ),
    }
}

#[derive(Clone)]
pub struct Daemon(Sender<Event>);

impl Daemon {
    pub fn start(
        root: AbsPathBuf,
        config: Config,
    ) -> (Self, std::thread::JoinHandle<anyhow::Result<()>>) {
        let (tx, rx) = crossbeam_channel::bounded(0);
        let worker = std::thread::spawn(move || {
            // Daemons have no editor to receive unsolicited LSP notifications.
            let mut owner =
                Server::new(crossbeam_channel::unbounded().0, PositionEncoding::Utf16, Some(root));
            owner.apply_config(config);
            owner.schedule_startup();
            owner.run(crossbeam_channel::never(), rx)
        });
        (Self(tx), worker)
    }

    pub fn stop(&self) -> anyhow::Result<()> {
        Ok(self.0.send(Event::Stop)?)
    }

    pub fn call(
        &self,
        overlay: &mut Overlay,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<Response> {
        let mut session = Session::new(PositionEncoding::Utf16);
        let request = if method == "jabar/shared" {
            let query: SharedQuery = serde_json::from_value(params)?;
            if query.utf8 {
                session.encoding = PositionEncoding::Utf8;
            }
            for doc in query.open {
                if let Some(path) = Server::resolve(&doc.uri) {
                    session.documents.open(path, doc.version, doc.text);
                }
            }
            session.stale_documents.extend(query.stale.iter().filter_map(Server::resolve));
            query.request
        } else {
            Request::new(0.into(), method.into(), params)
        };
        if matches!(DaemonRoute::rpc(&request.method, &request.params), DaemonRoute::Control) {
            let (tx, rx) = crossbeam_channel::bounded(1);
            self.0.send(Event::Control(request, Box::new(session), tx))?;
            return Ok(rx.recv()?);
        }

        let (tx, rx) = crossbeam_channel::bounded(1);
        self.0.send(Event::Snapshot(tx))?;
        let (state, epoch) = rx.recv()?;
        Ok(respond(request.id.clone(), || {
            if state.waits_for_startup(&request) {
                return Err(wait());
            }
            let mut query =
                QueryContext { state: &state, session: &session, overlay, epoch, revision: 0 };
            let result = query.dispatch(request);
            if result.as_ref().is_err_and(|err| err.sqlite_failed)
                && let Some(hit) = &state.sqlite
            {
                let _ = self.0.send(Event::Failed(Arc::downgrade(hit)));
            }
            result
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn admission_pins_one_generation_until_the_reader_finishes() {
        let (server, _client) = Connection::memory();
        let mut owner = Server::new(server.sender, PositionEncoding::Utf16, None);
        let index = Arc::new(SymbolIndex::default());
        let weak = Arc::downgrade(&index);
        owner.state.index = Some(index);
        let (tx, rx) = crossbeam_channel::bounded(1);
        assert!(Event::Snapshot(tx).handle(&mut owner).is_continue());
        owner.state.index = None;
        owner.cache_epoch.fetch_add(1, Ordering::SeqCst);
        let (state, epoch) = rx.recv().unwrap();
        assert_eq!(epoch, 0);
        assert!(state.has_index());
        drop(state);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn consecutive_shared_requests_keep_buffers_and_encoding_private() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Example.java"), "class Disk {}").unwrap();
        let uri = lsp_types::Url::from_file_path(root.path().join("Example.java")).unwrap();
        let abs = AbsPathBuf::try_from(root.path().to_str().unwrap()).unwrap();
        let (daemon, worker) = Daemon::start(abs, Config::default());
        let mut overlay = Overlay::new();
        for (id, name) in [(1, "First"), (2, "Second")] {
            let params = json!({
                "request":{"id":id,"method":"textDocument/documentSymbol","params":{"textDocument":{"uri":uri}}},
                "open":[{"uri":uri,"version":1,"languageId":"java","text":format!("class {name} {{}}")}],
                "stale":[uri],"utf8":id == 1,
            });
            let reply = daemon.call(&mut overlay, "jabar/shared", params).unwrap();
            assert_eq!(reply.id, RequestId::from(id));
            assert_eq!(reply.result.unwrap()[0]["name"], name);
        }
        let status = daemon.call(&mut overlay, STATUS_REQUEST, json!({})).unwrap().result.unwrap();
        assert_eq!(status["openDocuments"], 0);
        assert_eq!(status["staleDocuments"], 0);
        assert_eq!(status["positionEncoding"], "utf-16");
        daemon.stop().unwrap();
        worker.join().unwrap().unwrap();
    }
}
