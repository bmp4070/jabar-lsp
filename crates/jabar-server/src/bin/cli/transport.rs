//! Control operations stay on the listener. Each worker handles one client
//! through all pages, acquiring a fresh workspace snapshot for each lookup.
use super::*;
use crossbeam_channel::{Receiver, select};
use jabar_server::server::DaemonRoute;
use lsp_server::Response;
use overlay::Overlay;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub(super) const WORKERS: usize = 2;
const QUEUE_SIZE: usize = 32;

pub(super) struct Client<'a> {
    daemon: &'a Daemon,
    overlay: &'a mut Overlay,
    directory: &'a Path,
}

impl Client<'_> {
    pub fn call(&mut self, method: &str, params: Value) -> Result<Response> {
        ensure!(self.directory.is_dir(), "client disconnected");
        self.daemon.call(self.overlay, method, params)
    }
}

pub(super) fn reply(dir: &Path, result: Result<Value>) {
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
    fn execute(self, daemon: &Daemon, overlay: &mut Overlay, root: &Path) {
        let mut client = Client { daemon, overlay, directory: &self.dir };
        // Keep the worker and its completion signal alive if a handler unwinds.
        let result = catch_unwind(AssertUnwindSafe(|| {
            if self.args.is_object() {
                shared::forward(&mut client, self.args)
            } else {
                let args: Vec<String> = serde_json::from_value(self.args)?;
                query(&mut client, root, &args)
            }
        }))
        .unwrap_or_else(|_| Err(anyhow!("workspace request panicked")));
        reply(&self.dir, result);
    }

    fn route(&self) -> DaemonRoute {
        let args = &self.args;
        if args.is_object() {
            return DaemonRoute::shared(args);
        }
        match args[0].as_str() {
            Some("status" | "reindex") => DaemonRoute::Control,
            Some("explain") if args[1] == "--file" => DaemonRoute::Interactive,
            Some("explain") => DaemonRoute::operation(args[1].as_str()),
            name => DaemonRoute::operation(name),
        }
    }
}

pub(super) fn listen(
    root: &Path,
    pipe: &Path,
    daemon: &Daemon,
    incoming: Receiver<std::io::Result<String>>,
    idle: Duration,
    workers_per_lane: usize,
) -> Result<Option<PathBuf>> {
    let mut control = Overlay::new();
    let (bulk, bulk_rx) = crossbeam_channel::bounded::<Job>(QUEUE_SIZE);
    let (fast, fast_rx) = crossbeam_channel::bounded::<Job>(QUEUE_SIZE);
    let (done, completed) = crossbeam_channel::unbounded();
    for lane in [&fast_rx, &bulk_rx] {
        for _ in 0..workers_per_lane {
            let daemon = daemon.clone();
            let rx = lane.clone();
            let root = root.to_owned();
            let done = done.clone();
            std::thread::spawn(move || {
                let mut overlay = Overlay::new();
                for job in rx {
                    job.execute(&daemon, &mut overlay, &root);
                    let _ = done.send(());
                }
            });
        }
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
            recv(timer) -> _ => return Ok(None),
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
            return Ok(Some(dir));
        }
        let job = Job { dir, args };
        let lane = match job.route() {
            DaemonRoute::Control => {
                job.execute(daemon, &mut control, root);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_requests_bypass_both_full_transport_queues() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let abs = paths::AbsPathBuf::try_from(root.to_str().unwrap()).unwrap();
        fs::write(root.join("A.java"), "class A {}").unwrap();
        let mut config = jabar_server::config::Config::default();
        config.index.mode = jabar_server::config::Mode::Native;
        let (daemon, worker) = Daemon::start(abs, config);
        let mut overlay = Overlay::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon.call(&mut overlay, "jabar/status", json!({})).unwrap().result.unwrap()["startupState"]
            != "ready"
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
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
        let shared = |method| json!({"request":{"id":5,"method":method,"params":{}},"open":[],"stale":[],"utf8":true});
        // With no consumers, each queue fills deterministically.
        enqueue("outline", json!(["outline", "A.java"]), QUEUE_SIZE + 1);
        enqueue("search", json!(["symbol", "get", "--all"]), QUEUE_SIZE + 1);
        enqueue("cli-status", json!(["status"]), 1);
        enqueue("status", shared("jabar/status"), 1);
        enqueue("reindex", json!(["reindex"]), 1);
        enqueue("shared-reindex", shared("jabar/reindex"), 1);
        enqueue("stop", json!(["stop"]), 1);
        let stop = listen(root, &root.join("pipe"), &daemon, rx, Duration::ZERO, 0).unwrap();
        assert_eq!(stop, Some(root.join("query-stop")));
        assert!(!root.join("query-stop/result").exists());
        daemon.stop().unwrap();
        worker.join().unwrap().unwrap();
        let result = |key: &str| -> Result<Value, String> {
            serde_json::from_slice(&fs::read(root.join(format!("query-{key}/result"))).unwrap())
                .unwrap()
        };
        for key in ["outline", "search"] {
            assert!(result(key).unwrap_err().contains("queue is full"));
        }
        assert_eq!(result("cli-status").unwrap()["daemonPid"], std::process::id());
        assert_eq!(result("status").unwrap()["result"]["positionEncoding"], "utf-8");
        assert_eq!(result("reindex").unwrap()["scheduled"], true);
        assert_eq!(result("shared-reindex").unwrap()["result"]["scheduled"], true);
    }

    #[test]
    fn stop_waits_for_the_acknowledgement_after_fifo_removal() {
        let root = tempfile::tempdir().unwrap();
        let pipe = root.path().join("workspace.fifo");
        let listener = crate::cli::listen(&pipe).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut name = String::new();
                BufReader::new(listener).read_line(&mut name).unwrap();
                fs::remove_file(&pipe).unwrap();
                // Hold the reply past the client's normal disconnect check.
                std::thread::sleep(Duration::from_millis(300));
                reply(&root.path().join(name.trim()), Ok(json!({"stopping":true})));
            });
            let result = exchange(root.path(), &pipe, &json!(["stop"]), None).unwrap();
            assert_eq!(result["stopping"], true);
        });
    }
}
