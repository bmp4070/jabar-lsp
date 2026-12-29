//! Short-lived shell clients share one workspace-scoped, in-process LSP session.
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use jabar_server::server::DAEMON_WAIT as WAIT;
use lsp_server::{Connection, Message, Notification, Request};
use lsp_types::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) mod shared;

const HELP: &str = "jabar [--root DIR] COMMAND
  --shared                      Connect a stdio LSP client to the workspace daemon
  start [OPTIONS.json] [--mode MODE]          Start a background server for DIR
  serve [OPTIONS.json]          Run the same server in the foreground
  status | coverage | stop      Inspect readiness, coverage or stop the server
  reindex [--file PATH | --target LABEL]  Schedule a source scan or Bazel build
  explain COMMAND ...           Return the extended navigation response
  symbol QUERY                  Search indexed workspace symbols
  outline FILE                  List declarations
  definition | hover | callers | callees FILE LINE COLUMN
  implementation FILE LINE COLUMN [--limit N] [--offset N]
  references FILE LINE COLUMN [--limit N] [--cursor JSON] [--include-declaration]

Modes are auto, native, scip and hybrid. Navigation starts a workspace daemon.
Use --extended for evidence and coverage, --limit N and --cursor TOKEN for
pages, or --all to collect every page. Strict flags are --require-fresh,
--require-semantic, --require-compiler and --require-complete.
JABAR_OPTIONS selects an initialization JSON file. JABAR_TIMEOUT_SECS defaults
to 600 and JABAR_IDLE_SECS to 1800 (0 disables idle shutdown).
FILE is workspace-relative, absolute or a file URI. Positions use zero-based
UTF-16 LSP coordinates. Results are JSON. Options are LSP initializationOptions.
Without arguments (or with --stdio), jabar runs as a standard LSP server.";

pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (root, args) = match args.as_slice() {
        [flag, path, rest @ ..] if flag == "--root" => (Some(path), rest),
        rest => (None, rest),
    };
    let Some((command, rest)) = args.split_first() else { bail!("{HELP}") };
    if matches!(command.as_str(), "-h" | "--help" | "help") {
        println!("{HELP}");
        return Ok(());
    }
    let root = match root {
        Some(path) => fs::canonicalize(path).context("cannot resolve workspace")?,
        None => discover(&std::env::current_dir()?),
    };
    ensure!(root.is_dir(), "workspace must be a directory");
    let pipe = pipe_path(&root)?;
    match command.as_str() {
        "serve" | "start" => {
            let (files, mode) = match rest {
                [files @ .., flag, mode] if flag == "--mode" => (files, Some(mode)),
                _ => (rest, None),
            };
            ensure!(files.len() <= 1, "{HELP}");
            let mut options = options(files.first().map(Path::new))?;
            if let Some(mode) = mode {
                ensure!(
                    matches!(mode.as_str(), "auto" | "scip" | "native" | "hybrid"),
                    "invalid indexing mode"
                );
                options["index"]["mode"] = json!(mode);
            }
            if command == "start" {
                println!("{}", start(&root, &pipe, &options)?);
                return Ok(());
            }
            serve(&root, &pipe, options)
        }
        "status" | "stop" if rest.is_empty() => {
            println!("{}", exchange(&root, &pipe, &json!(args), None)?);
            Ok(())
        }
        "coverage" => navigate(&root, &pipe, args),
        "explain" if rest.len() >= 2 => navigate(&root, &pipe, args),
        "reindex" if rest.is_empty() => navigate(&root, &pipe, args),
        "reindex" if rest.len() == 2 && matches!(rest[0].as_str(), "--file" | "--target") => {
            navigate(&root, &pipe, args)
        }
        "symbol" if !rest.is_empty() => navigate(&root, &pipe, args),
        "outline" if !rest.is_empty() => navigate(&root, &pipe, args),
        "references" | "implementation" | "definition" | "hover" | "callers" | "callees"
            if rest.len() >= 3 =>
        {
            navigate(&root, &pipe, args)
        }
        _ => bail!("{HELP}"),
    }
}

fn navigate(root: &Path, pipe: &Path, args: &[String]) -> Result<()> {
    let options = options(None)?;
    let output = exchange(root, pipe, &json!(args), Some(&options))?;
    println!("{output}");
    if matches!(output["status"].as_str(), Some("requirements_unsatisfied" | "cursor_expired")) {
        std::process::exit(2)
    }
    Ok(())
}

fn is_workspace(dir: &Path) -> bool {
    ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE", "REPO.bazel"]
        .iter()
        .any(|name| dir.join(name).is_file())
        || dir.join(".jabar/index").is_dir()
}

fn discover(dir: &Path) -> PathBuf {
    let mut java_root = None;
    for path in dir.ancestors() {
        if java_root.is_none()
            && [
                "pom.xml",
                "settings.gradle",
                "settings.gradle.kts",
                "build.gradle",
                "build.gradle.kts",
            ]
            .iter()
            .any(|name| path.join(name).is_file())
        {
            java_root = Some(path);
        }
        if is_workspace(path) {
            return path.to_owned();
        }
        // A checkout may contain one nested Bazel workspace. Look just one
        // level down from the Git root, without following Bazel output links.
        if path.join(".git").exists() {
            if let Ok(entries) = fs::read_dir(path) {
                let mut roots = entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path())
                    .filter(|path| is_workspace(path));
                if let Some(only) = roots.next()
                    && roots.next().is_none()
                {
                    return only;
                }
            }
            return java_root.unwrap_or(path).to_owned();
        }
    }
    java_root.unwrap_or(dir).to_owned()
}

// On macOS an editor may open /var/... while the daemon uses /private/var/...
// Resolve only the aliased prefix, preserving workspace-local symlinks and
// documents that have not been saved yet.
fn workspace_uri(root: &Path, uri: Url) -> Url {
    let Ok(path) = uri.to_file_path() else { return uri };
    if path.starts_with(root) {
        return uri;
    }
    for parent in path.ancestors().skip(1) {
        if let Ok(base) = fs::canonicalize(parent)
            && base.starts_with(root)
        {
            return Url::from_file_path(base.join(path.strip_prefix(parent).unwrap()))
                .unwrap_or(uri);
        }
    }
    uri
}

fn options(explicit: Option<&Path>) -> Result<Value> {
    let path = explicit
        .map(Path::to_owned)
        .or_else(|| std::env::var_os("JABAR_OPTIONS").map(PathBuf::from));
    match path {
        Some(path) => Ok(serde_json::from_reader(
            File::open(&path).with_context(|| format!("opening {}", path.display()))?,
        )?),
        None => Ok(Value::Null),
    }
}

fn seconds(name: &str, default: u64) -> Result<Duration> {
    let secs = match std::env::var(name) {
        Ok(value) => value.parse::<u64>().with_context(|| format!("invalid {name}"))?,
        Err(_) => default,
    };
    Ok(Duration::from_secs(secs))
}

fn pipe_path(root: &Path) -> Result<PathBuf> {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::var_os("JABAR_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("jabar-{uid}")));
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.permissions().mode() & 0o077 == 0,
        "use a private runtime directory (mode 0700): {}",
        dir.display()
    );
    let key = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
    Ok(dir.join(format!("{}.fifo", &key[..24])))
}

// Some shell sandboxes allow local files but deny even Unix sockets. One
// atomic pipe write signals each private request directory. Large results
// never block the server on a reader that went away.
fn connect(pipe: &Path) -> Result<Option<File>> {
    match File::options().write(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(pipe) {
        Ok(file) => {
            ensure!(file.metadata()?.file_type().is_fifo(), "invalid workspace endpoint");
            Ok(Some(file))
        }
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENXIO) => {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

// Navigation requests are read-only. A peer that disappears mid-request can
// safely be replaced once. Never start a new daemon for status or stop.
fn exchange(root: &Path, pipe: &Path, args: &Value, options: Option<&Value>) -> Result<Value> {
    let timeout = seconds("JABAR_TIMEOUT_SECS", 600)?;
    let started = Instant::now();
    let mut restarts = 0;
    let mut waiting = false;
    // Probe with a small status request while loading. A shared stdio
    // query may include several open files and should only cross twice.
    let mut probing = false;
    let definition = args.pointer("/request/method").and_then(Value::as_str)
        == Some("textDocument/definition")
        || args.get(0).and_then(Value::as_str) == Some("definition");
    let mutation = args.get(0).and_then(Value::as_str) == Some("reindex")
        || args.pointer("/request/method").and_then(Value::as_str) == Some("jabar/reindex");
    let status = json!(["status"]);
    loop {
        ensure!(
            started.elapsed() < timeout,
            "workspace query timed out after {}s",
            timeout.as_secs()
        );
        let mut writer = match connect(pipe)? {
            Some(writer) => writer,
            None => {
                let options = options.context("no workspace server running")?;
                ensure!(!waiting || pipe.exists(), "workspace server was stopped");
                ensure!(!waiting || restarts < 1, "workspace server repeatedly stopped");
                // Serialize the check and spawn, including the child's ready
                // handshake, across independent shells racing on first use.
                let launch = File::options()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(pipe.with_extension("launch"))?;
                match launch.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
                if connect(pipe)?.is_none() {
                    if waiting {
                        restarts += 1;
                    }
                    start(root, pipe, options)?;
                }
                connect(pipe)?.context("workspace server exited during startup")?
            }
        };
        let dir = tempfile::Builder::new().prefix("query-").tempdir_in(pipe.parent().unwrap())?;
        fs::write(
            dir.path().join("args"),
            serde_json::to_vec(if probing { &status } else { args })?,
        )?;
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        if let Err(err) = writer.write_all(format!("{name}\n").as_bytes()) {
            if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::WouldBlock) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            return Err(err.into());
        }
        waiting = true;
        let response = dir.path().join("result");
        let mut delay = Duration::from_millis(2);
        loop {
            ensure!(
                started.elapsed() < timeout,
                "workspace query timed out after {}s",
                timeout.as_secs()
            );
            match fs::read(&response) {
                Ok(bytes) => {
                    let result: Result<Value, String> = serde_json::from_slice(&bytes)?;
                    match result {
                        Ok(state) if probing => {
                            probing = state["startupState"] == "loading"
                                && state["indexLoaded"] != true
                                && !(definition && state["definitionIndexLoaded"] == true);
                            if probing {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            break;
                        }
                        Err(message) if message == WAIT => {
                            probing = true;
                            std::thread::sleep(Duration::from_millis(100));
                            break;
                        }
                        other => return other.map_err(|message| anyhow!(message)),
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if delay >= Duration::from_millis(100)
                && !same_daemon(pipe, &writer)
                && !response.exists()
            {
                ensure!(
                    !mutation && options.is_some() && restarts < 1,
                    "workspace server stopped before answering"
                );
                break;
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(100));
        }
    }
}

fn same_daemon(pipe: &Path, writer: &File) -> bool {
    let Ok(meta) = writer.metadata() else { return false };
    pipe.symlink_metadata().is_ok_and(|p| p.ino() == meta.ino() && p.dev() == meta.dev())
        && File::open(pipe.with_extension("lock")).is_ok_and(|lock| lock.try_lock().is_err())
}

fn listen(pipe: &Path) -> Result<File> {
    if let Ok(meta) = pipe.symlink_metadata() {
        ensure!(meta.file_type().is_fifo(), "unexpected file at {}", pipe.display());
        fs::remove_file(pipe)?;
    }
    let path = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes())?;
    // SAFETY: path is a live NUL-terminated pathname throughout the syscall.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(File::options().read(true).write(true).open(pipe)?)
}

fn start(root: &Path, pipe: &Path, options: &Value) -> Result<Value> {
    let log = pipe.with_extension("log");
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--root")
        .arg(root)
        .arg("serve")
        .env_remove("JABAR_OPTIONS")
        .env("JABAR_CHILD_OPTIONS", serde_json::to_string(options)?)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::options().create(true).append(true).open(&log)?)
        .spawn()?;
    let mut ready = String::new();
    if BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready)? == 0 {
        child.wait()?;
        bail!("server failed to start, see {}", log.display());
    }
    // Reap a child if the initiating client is a long-lived stdio bridge.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(serde_json::from_str(&ready)?)
}

fn serve(root: &Path, pipe: &Path, options: Value) -> Result<()> {
    jabar_server::init_tracing();
    jabar_server::bench::init();
    let background = std::env::var("JABAR_CHILD_OPTIONS").ok();
    let options = match &background {
        Some(json) => serde_json::from_str(json)?,
        None => options,
    };
    let options = if options.is_null() {
        jabar_server::server::cached_navigation_options(root).unwrap_or_else(|| json!({}))
    } else {
        options
    };
    serde_json::from_value::<jabar_server::config::Config>(options.clone())?;
    let idle = seconds("JABAR_IDLE_SECS", if background.is_some() { 1800 } else { 0 })?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(pipe.with_extension("lock"))?;
    lock.try_lock().context("workspace server already running")?;
    let listener = listen(pipe)?;
    let (client, server) = Connection::memory();
    let worker = std::thread::spawn(move || jabar_server::server::run_daemon(server));
    let uri = Url::from_directory_path(root).map_err(|_| anyhow!("invalid workspace path"))?;
    request(
        &client,
        "initialize",
        json!({
            "processId":null, "rootUri":uri, "capabilities":{}, "initializationOptions":options,
        }),
    )?;
    notify(&client, "initialized")?;
    println!("{}", json!({"pid":std::process::id(), "root":root}));
    std::io::stdout().flush()?;
    let (tx, rx) = crossbeam_channel::bounded(128);
    std::thread::spawn(move || {
        for line in BufReader::new(listener).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    loop {
        let name = if idle.is_zero() {
            rx.recv()?
        } else {
            match rx.recv_timeout(idle) {
                Ok(line) => line,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => break,
                Err(e) => return Err(e.into()),
            }
        }?;
        if !name.starts_with("query-") || name.contains('/') {
            continue;
        }
        let dir = pipe.parent().unwrap().join(name);
        let mut stop = false;
        let result = (|| -> Result<Value> {
            let data = fs::read(dir.join("args"))?;
            if data.first() == Some(&b'{') {
                return shared::forward(&client, serde_json::from_slice(&data)?);
            }
            let args: Vec<String> = serde_json::from_slice(&data)?;
            if matches!(args.as_slice(), [cmd] if cmd == "stop") {
                stop = true;
                return Ok(json!({"stopping":true}));
            }
            let mut result = query(&client, root, &args)?;
            if matches!(args.as_slice(),[cmd] if cmd=="status") {
                result["daemonPid"] = json!(std::process::id());
            }
            Ok(result)
        })()
        .map_err(|err| err.to_string());
        let pending = dir.join("pending");
        if fs::write(&pending, serde_json::to_vec(&result)?).is_ok() {
            let _ = fs::rename(pending, dir.join("result"));
        }
        if stop {
            break;
        }
    }
    fs::remove_file(pipe)?;
    request(&client, "shutdown", Value::Null)?;
    notify(&client, "exit")?;
    worker.join().map_err(|_| anyhow!("LSP worker panicked"))?
}

fn notify(client: &Connection, method: &str) -> Result<()> {
    client.sender.send(Notification::new(method.to_owned(), json!({})).into())?;
    Ok(())
}

// The local listener serializes requests, so only one ID is outstanding.
fn request(client: &Connection, method: &str, params: Value) -> Result<Value> {
    client.sender.send(Request::new(1.into(), method.to_owned(), params).into())?;
    loop {
        if let Message::Response(response) = client.receiver.recv()? {
            if let Some(error) = response.error {
                if error.message == WAIT {
                    bail!(WAIT);
                }
                bail!("{} (LSP {})", error.message, error.code);
            }
            return Ok(response.result.unwrap_or_default());
        }
    }
}

fn query(client: &Connection, root: &Path, args: &[String]) -> Result<Value> {
    if let [cmd, flag, path] = args
        && cmd == "explain"
        && flag == "--file"
    {
        let uri = Url::from_file_path(root.join(path)).map_err(|_| anyhow!("invalid path"))?;
        return request(
            client,
            "jabar/explain",
            json!({"operation":"outline","textDocument":{"uri":uri}}),
        );
    }
    if args.first().is_some_and(|cmd| cmd == "explain") {
        return navigation(client, root, &args[1..], true);
    }
    let extended = args
        .iter()
        .any(|arg| arg == "--extended" || arg == "--all" || arg.starts_with("--require-"))
        || (matches!(args[0].as_str(), "symbol" | "callers" | "callees")
            && args.iter().any(|a| a == "--limit" || a == "--cursor"));
    match args {
        [cmd, flags @ ..] if cmd == "coverage" => {
            let mut options = json!({});
            let mut flags = flags.iter();
            while let Some(flag) = flags.next() {
                match flag.as_str() {
                    "--failed" => options["failed"] = json!(true),
                    "--unindexed" => options["unindexed"] = json!(true),
                    "--tests" => options["tests"] = json!(true),
                    "--target" => {
                        options["target"] = json!(flags.next().context("missing target")?)
                    }
                    "--limit" => {
                        options["limit"] =
                            json!(flags.next().context("missing limit")?.parse::<usize>()?)
                    }
                    "--cursor" => {
                        options["cursor"] = json!(flags.next().context("missing cursor")?)
                    }
                    _ => bail!("{HELP}"),
                }
            }
            request(client, "jabar/coverage", options)
        }
        [cmd, flag, target] if cmd == "reindex" && flag == "--target" => {
            request(client, "jabar/reindex", json!({"target":target}))
        }
        [cmd, flag, file] if cmd == "reindex" && flag == "--file" => {
            request(client, "jabar/reindex", json!({"file":file}))
        }
        [cmd] if cmd == "reindex" => request(client, "jabar/reindex", json!({})),
        [cmd] if cmd == "status" => request(client, "jabar/status", json!({})),
        _ => navigation(client, root, args, extended),
    }
}

fn navigation(client: &Connection, root: &Path, args: &[String], extended: bool) -> Result<Value> {
    let [command, subject, rest @ ..] = args else { bail!("{HELP}") };
    let command = command.as_str();
    let mut params = json!({});
    let mut flags = rest.iter();
    if command == "symbol" {
        params["query"] = json!(subject);
    } else {
        let uri = if subject.starts_with("file:") {
            Url::parse(subject)?
        } else {
            Url::from_file_path(root.join(subject)).map_err(|_| anyhow!("invalid path"))?
        };
        params["textDocument"] = json!({"uri":workspace_uri(root,uri)});
        if command != "outline" {
            let line = flags.next().context("missing line")?.parse::<u32>()?;
            let character = flags.next().context("missing column")?.parse::<u32>()?;
            params["position"] = json!({"line":line,"character":character});
        }
    }
    if command == "references" {
        params["context"] = json!({"includeDeclaration":false});
    }
    let mut all = false;
    let mut offset = 0usize;
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--extended" if extended => {}
            "--all" if extended => all = true,
            "--limit" if extended || matches!(command, "references" | "implementation") => {
                params["limit"] = json!(flags.next().context("missing limit")?.parse::<usize>()?);
            }
            "--offset" if !extended && command == "implementation" => {
                offset = flags.next().context("missing offset")?.parse()?
            }
            "--cursor" if extended || command == "references" => {
                let token = flags.next().context("missing cursor")?;
                params["cursor"] = if extended || !token.starts_with('{') {
                    json!(token)
                } else {
                    serde_json::from_str(token)?
                };
            }
            "--include-declaration" if command == "references" => {
                params["context"]["includeDeclaration"] = json!(true)
            }
            "--require-fresh" => params["requireFresh"] = json!(true),
            "--require-complete" => params["requireComplete"] = json!(true),
            "--require-compiler" => params["requireCompiler"] = json!(true),
            "--require-semantic" => params["requireSemantic"] = json!(true),
            _ => bail!("{HELP}"),
        }
    }
    if extended {
        params["operation"] = json!(command);
        let page = request(client, "jabar/query", params.clone())?;
        return if all { collect_pages(client, params, page) } else { Ok(page) };
    }
    if command == "references" {
        if params["limit"].is_null() {
            params["limit"] = json!(100)
        }
        return request(client, "jabar/references", params);
    }
    if command == "implementation" {
        // The standard LSP returns all implementors. Keep that potentially
        // large array inside the server instead of flooding agent stdout.
        let limit = params["limit"].as_u64().unwrap_or(100) as usize;
        ensure!((1..=5000).contains(&limit), "limit must be between 1 and 5000");
        let Value::Array(all) = request(client, "textDocument/implementation", params)? else {
            bail!("expected an implementation array");
        };
        let total = all.len();
        let locations: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
        let end = offset + locations.len();
        return Ok(json!({"locations":locations, "returned":locations.len(), "total":total,
            "nextOffset":(end < total).then_some(end)}));
    }
    let method = match command {
        "symbol" => "workspace/symbol",
        "outline" => "textDocument/documentSymbol",
        "definition" => "textDocument/definition",
        "hover" => "textDocument/hover",
        "callers" | "callees" => {
            let items = request(client, "textDocument/prepareCallHierarchy", params)?;
            let Some(item) = items.get(0) else { return Ok(Value::Null) };
            params = json!({"item":item});
            if command == "callers" {
                "callHierarchy/incomingCalls"
            } else {
                "callHierarchy/outgoingCalls"
            }
        }
        _ => bail!("{HELP}"),
    };
    request(client, method, params)
}

fn collect_pages(client: &Connection, mut params: Value, mut result: Value) -> Result<Value> {
    while let Some(token) = result["nextCursor"].as_str() {
        params["cursor"] = json!(token);
        let mut page = request(client, "jabar/query", params.clone())?;
        if page["status"] != "resolved" {
            return Ok(page);
        }
        if page["generation"] != result["generation"]
            || page["total"] != result["total"]
            || page["symbol"] != result["symbol"]
            || page["returned"] == 0
        {
            return Ok(
                json!({"status":"cursor_expired","retryable":true,"message":"Query results changed during enumeration"}),
            );
        }
        for key in ["backends", "warnings"] {
            let values = result[key].as_array_mut().context("invalid page metadata")?;
            for item in page[key].as_array().context("invalid page metadata")? {
                if !values.contains(item) {
                    values.push(item.clone())
                }
            }
        }
        if result["resolution"] != page["resolution"] {
            result["resolution"] = json!("syntactic_declaration");
        }
        if page["freshness"] != "current" {
            result["freshness"] = page["freshness"].take()
        }
        if page["coverage"]["state"] == "partial" {
            result["coverage"] = page["coverage"].take()
        }
        let rows = result["results"].as_array_mut().context("invalid query page")?;
        rows.append(page["results"].as_array_mut().context("invalid query page")?);
        result["returned"] = json!(rows.len());
        result["nextCursor"] = page["nextCursor"].take();
        result["truncated"] = page["truncated"].take();
    }
    Ok(result)
}
