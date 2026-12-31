//! The listener owns control requests. Fixed transport workers can each have
//! one outstanding RPC, including during --all, with a private reply mailbox.
use super::*;
use crossbeam_channel::{Receiver, Sender, select};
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

    fn interactive(&self) -> bool {
        let args = &self.args;
        let command = if args[0] == "explain" { &args[1] } else { &args[0] };
        matches!(command.as_str(), Some("definition" | "outline" | "hover" | "--file"))
            || matches!(
                args.pointer("/request/method").and_then(Value::as_str),
                Some(
                    "textDocument/definition"
                        | "textDocument/documentSymbol"
                        | "textDocument/hover"
                        | "jabar/status"
                )
            )
            || matches!(
                args.pointer("/request/params/operation").and_then(Value::as_str),
                Some("definition" | "outline" | "hover")
            )
    }
}

pub(super) fn listen(
    root: &Path,
    pipe: &Path,
    control: &Client,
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
        let lane = if job.interactive() { &fast } else { &bulk };
        if let Err(e) = lane.try_send(job) {
            reply(&e.into_inner().dir, Err(anyhow!("workspace query queue is full, retry later")));
        } else {
            active += 1;
        }
    }
    Ok(())
}
