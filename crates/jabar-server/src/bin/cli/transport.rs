//! The listener owns control requests. Fixed transport workers can each have
//! one outstanding RPC, including during --all, with a private reply mailbox.
use super::*;
use crossbeam_channel::{Receiver, Sender, select};
use jabar_server::server::DaemonRoute;
use lsp_server::{RequestId, Response};

pub(super) struct Client {
    pub sender: Sender<Message>,
    id: RequestId,
    replies: Receiver<Response>,
    directory: Option<PathBuf>,
}

impl Client {
    pub fn call(&self, method: &str, params: Value) -> Result<Response> {
        if let Some(dir) = &self.directory {
            ensure!(dir.is_dir(), "client disconnected");
        }
        self.sender.send(Request::new(self.id.clone(), method.into(), params).into())?;
        Ok(self.replies.recv()?)
    }
}

pub(super) fn connect(connection: Connection) -> (Client, Vec<Client>) {
    let mut routes = std::collections::HashMap::new();
    let mut clients = Vec::new();
    for n in 0..=6 {
        let id = RequestId::from(n);
        let (tx, replies) = crossbeam_channel::bounded(1);
        routes.insert(id.clone(), tx);
        clients.push(Client { sender: connection.sender.clone(), id, replies, directory: None });
    }
    std::thread::spawn(move || {
        for message in connection.receiver {
            if let Message::Response(response) = message
                && let Some(tx) = routes.get(&response.id)
            {
                let _ = tx.send(response);
            }
        }
    });
    (clients.pop().unwrap(), clients)
}

fn reply(dir: &Path, result: Result<Value>) {
    let pending = dir.join("pending");
    if let Ok(data) = serde_json::to_vec(&result.map_err(|err| err.to_string()))
        && fs::write(&pending, data).is_ok()
    {
        let _ = fs::rename(pending, dir.join("result"));
    }
}

struct Job {
    dir: PathBuf,
    args: Value,
}

impl Job {
    fn execute(self, client: &mut Client, root: &Path) {
        client.directory = Some(self.dir.clone());
        let result = if self.args.is_object() {
            shared::forward(client, self.args)
        } else {
            serde_json::from_value::<Vec<String>>(self.args)
                .map_err(anyhow::Error::from)
                .and_then(|args| query(client, root, &args))
        };
        reply(&self.dir, result);
        client.directory = None;
    }

    fn route(&self) -> DaemonRoute {
        let args = &self.args;
        if args.is_object() {
            return DaemonRoute::shared(args);
        }
        match args[0].as_str() {
            Some("reindex") => DaemonRoute::Control,
            Some("explain") if args[1] == "--file" => DaemonRoute::Interactive,
            Some("explain") => DaemonRoute::operation(args[1].as_str()),
            name => DaemonRoute::operation(name),
        }
    }
}

pub(super) fn listen(
    root: &Path,
    pipe: &Path,
    control: &mut Client,
    workers: Vec<Client>,
    incoming: Receiver<std::io::Result<String>>,
    idle: Duration,
) -> Result<()> {
    let (bulk, bulk_rx) = crossbeam_channel::bounded::<Job>(32);
    let (fast, fast_rx) = crossbeam_channel::bounded::<Job>(32);
    let (done, completed) = crossbeam_channel::unbounded();
    for (i, mut client) in workers.into_iter().enumerate() {
        let rx = if i < 2 { fast_rx.clone() } else { bulk_rx.clone() };
        let root = root.to_owned();
        let done = done.clone();
        std::thread::spawn(move || {
            for job in rx {
                job.execute(&mut client, &root);
                let _ = done.send(());
            }
        });
    }
    let mut active = 0usize;
    loop {
        let timer = if active == 0 && !idle.is_zero() {
            crossbeam_channel::after(idle)
        } else {
            crossbeam_channel::never()
        };
        let name = select! {
            recv(incoming) -> line => line??,
            recv(completed) -> _ => { active -= 1; continue; },
            recv(timer) -> _ => break,
        };
        if !name.starts_with("query-") || name.contains('/') {
            continue;
        }
        let dir = pipe.parent().unwrap().join(name);
        let args = fs::read(dir.join("args"))
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<Value>(&bytes)?));
        let args = match args {
            Ok(args) if args.is_object() || args.as_array().is_some_and(|a| !a.is_empty()) => args,
            _ => {
                reply(&dir, Err(anyhow!("invalid workspace request")));
                continue;
            }
        };
        if args == json!(["stop"]) {
            reply(&dir, Ok(json!({"stopping":true})));
            break;
        }
        if args == json!(["status"]) {
            let result = request(control, "jabar/status", json!({})).map(|mut state| {
                state["daemonPid"] = json!(std::process::id());
                state
            });
            reply(&dir, result);
            continue;
        }
        let job = Job { dir, args };
        let lane = match job.route() {
            DaemonRoute::Control => {
                job.execute(control, root);
                continue;
            }
            DaemonRoute::Interactive => &fast,
            DaemonRoute::Bulk => &bulk,
        };
        if let Err(e) = lane.try_send(job) {
            reply(&e.into_inner().dir, Err(anyhow!("workspace query queue is full, retry later")));
        } else {
            active += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_requests_bypass_both_full_transport_queues() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (connection, server) = Connection::memory();
        let (mut control, _) = connect(connection);
        let (tx, rx) = crossbeam_channel::unbounded();
        let enqueue = |key: &str, args: Value, count: usize| {
            let name = format!("query-{key}");
            let dir = root.join(&name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("args"), args.to_string()).unwrap();
            for _ in 0..count {
                tx.send(Ok(name.clone())).unwrap();
            }
        };
        // With no consumers, the 33rd request in each queue must fail.
        enqueue("outline", json!(["outline", "A.java"]), 33);
        enqueue("search", json!(["symbol", "get", "--all"]), 33);
        enqueue("status", json!({"request":{"method":"jabar/status","params":{}}}), 1);
        enqueue("reindex", json!(["reindex"]), 1);
        enqueue("shared-reindex", json!({"request":{"method":"jabar/reindex","params":{}}}), 1);
        enqueue("stop", json!(["stop"]), 1);
        std::thread::spawn(move || {
            while let Ok(Message::Request(req)) = server.receiver.recv() {
                let method = if req.method == "jabar/shared" {
                    req.params["request"]["method"].clone()
                } else {
                    json!(req.method)
                };
                server.sender.send(Response::new_ok(req.id, method).into()).unwrap();
            }
        });
        listen(root, &root.join("pipe"), &mut control, vec![], rx, Duration::ZERO).unwrap();
        let result = |key: &str| -> Result<Value, String> {
            serde_json::from_slice(&fs::read(root.join(format!("query-{key}/result"))).unwrap())
                .unwrap()
        };
        for key in ["outline", "search"] {
            assert!(result(key).unwrap_err().contains("queue is full"));
        }
        assert_eq!(result("status").unwrap()["result"], "jabar/status");
        assert_eq!(result("reindex").unwrap(), "jabar/reindex");
        assert_eq!(result("shared-reindex").unwrap()["result"], "jabar/reindex");
    }
}
