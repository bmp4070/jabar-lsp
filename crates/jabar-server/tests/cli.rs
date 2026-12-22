#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use lsp_server::{Message, Notification, Request, Response};
use protobuf::Message as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn workspace() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".jabar/index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut doc = scip::types::Document::new();
    doc.relative_path = "src/Some File.java".to_owned();
    doc.language = "java".to_owned();
    let mut info = scip::types::SymbolInformation::new();
    info.symbol = "semanticdb maven . . example/Foo#".to_owned();
    info.display_name = "Foo".to_owned();
    info.kind = scip::types::symbol_information::Kind::Class.into();
    for line in 0..3 {
        let mut occurrence = scip::types::Occurrence::new();
        occurrence.symbol = info.symbol.clone();
        occurrence.range = vec![line, 6, 9];
        if line == 0 {
            occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
        }
        doc.occurrences.push(occurrence);
    }
    doc.symbols.push(info);
    let mut shard = scip::types::Index::new();
    shard.documents.push(doc);
    std::fs::write(dir.join("foo.scip"), shard.write_to_bytes().unwrap()).unwrap();
    std::fs::write(root.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/Some File.java"), "class Foo {}").unwrap();
    root
}

fn command(root: &tempfile::TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jabar"));
    cmd.current_dir(root.path().join("src"))
        .env("JABAR_RUNTIME_DIR", root.path().join("run"))
        .env_remove("JABAR_OPTIONS")
        .env("JABAR_TIMEOUT_SECS", "8")
        .env("JABAR_IDLE_SECS", "15");
    cmd
}

fn run(root: &tempfile::TempDir, args: &[&str]) -> Value {
    let output = command(root).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn separate_cli_invocations_share_a_workspace_and_cursor() {
    let root = workspace();
    let cmd = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jabar"));
        cmd.env("JABAR_RUNTIME_DIR", root.path().join("run")).arg("--root").arg(root.path());
        cmd
    };
    let mut worker = Worker(cmd().arg("serve").stdout(Stdio::piped()).spawn().unwrap());
    let mut ready = String::new();
    BufReader::new(worker.0.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert!(!ready.is_empty());
    let run = |args: &[&str]| -> Value {
        let result = cmd().args(args).output().unwrap();
        assert!(result.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&result.stderr));
        serde_json::from_slice(&result.stdout).unwrap()
    };
    assert!(!cmd().arg("start").output().unwrap().status.success());
    let symbols = run(&["symbol", "Foo"]);
    let uri = symbols[0]["location"]["uri"].as_str().unwrap();
    assert!(uri.ends_with("Some%20File.java"));
    let definition = run(&["definition", uri, "1", "6"]);
    assert_eq!(definition["range"]["start"]["line"], 0);
    let implementations = run(&["implementation", uri, "0", "6", "--limit", "1"]);
    assert_eq!(implementations["total"], 0);
    assert!(implementations["nextOffset"].is_null());
    let page = run(&["references", "src/Some File.java", "0", "6", "--limit", "1"]);
    assert_eq!(page["total"], 2);
    assert_eq!(page["locations"][0]["range"]["start"]["line"], 1);
    let last = run(&["references", uri, "0", "6", "--cursor", &page["nextCursor"].to_string()]);
    assert_eq!(last["locations"][0]["range"]["start"]["line"], 2);
    assert!(last["nextCursor"].is_null());
    assert_eq!(run(&["status"])["indexedDefinitions"], 1);
    run(&["stop"]);
    assert!(worker.0.wait().unwrap().success());
    assert!(!cmd().arg("status").output().unwrap().status.success());
}

#[test]
fn racing_clients_discover_one_daemon_and_restart_after_idle() {
    let root = workspace();
    let clients: Vec<_> = (0..8)
        .map(|_| {
            command(&root)
                .env("JABAR_IDLE_SECS", "1")
                .args(["symbol", "Foo"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for client in clients {
        let output = client.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap()[0]["name"], "Foo");
    }
    let status = run(&root, &["status"]);
    assert_eq!(status["health"]["ops"][0]["total"], 8);
    let pid = status["daemonPid"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // Poll the directory only, since issuing status would reset the idle timer.
    while std::fs::read_dir(root.path().join("run"))
        .unwrap()
        .any(|e| e.unwrap().path().extension().is_some_and(|e| e == "fifo"))
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!command(&root).arg("status").output().unwrap().status.success());
    run(&root, &["symbol", "Foo"]);
    assert_ne!(run(&root, &["status"])["daemonPid"], pid);
    run(&root, &["stop"]);
}

#[test]
fn crash_leaving_a_stale_fifo_recovers_on_next_query() {
    let root = workspace();
    let mut old = Worker(command(&root).arg("serve").stdout(Stdio::piped()).spawn().unwrap());
    let mut ready = String::new();
    BufReader::new(old.0.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert!(!ready.is_empty());
    old.0.kill().unwrap();
    old.0.wait().unwrap();
    assert_eq!(run(&root, &["symbol", "Foo"])[0]["name"], "Foo");
    assert_ne!(run(&root, &["status"])["daemonPid"], old.0.id());
    run(&root, &["stop"]);
}

#[test]
fn a_pending_lookup_does_not_block_status_and_respects_the_client_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let root = workspace();
    let bazel = root.path().join("slow-bazel");
    std::fs::write(&bazel, "#!/bin/sh\nsleep 3\nexit 1\n").unwrap();
    std::fs::set_permissions(&bazel, std::fs::Permissions::from_mode(0o755)).unwrap();
    let opts = root.path().join("config.json");
    std::fs::write(&opts, json!({"bazel":bazel,"outputBase":root.path().join("base")}).to_string())
        .unwrap();
    let lookup = command(&root)
        .env("JABAR_OPTIONS", opts)
        .env("JABAR_TIMEOUT_SECS", "1")
        .args(["symbol", "Foo"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let output = command(&root).arg("status").output().unwrap();
        if output.status.success() {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap()["indexLoading"],
                true
            );
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = lookup.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("timed out"));
    assert_eq!(run(&root, &["status"])["indexLoading"], true);
    run(&root, &["stop"]);
}

#[test]
fn shared_stdio_auto_starts_and_keeps_edits_and_shutdown_private() {
    let root = workspace();
    let mut child = Worker(
        command(&root)
            .arg("--shared")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    let rpc = |input: &mut std::process::ChildStdin,
               output: &mut BufReader<std::process::ChildStdout>,
               method: &str,
               params: Value|
     -> Response {
        Message::Request(Request::new(42.into(), method.into(), params)).write(input).unwrap();
        let Some(Message::Response(reply)) = Message::read(output).unwrap() else {
            panic!("missing response")
        };
        assert_eq!(reply.id, 42.into());
        reply
    };
    let root_uri = lsp_types::Url::from_directory_path(root.path().join("src")).unwrap();
    let file = root_uri.join("Some%20File.java").unwrap();
    let init = rpc(
        &mut input,
        &mut output,
        "initialize",
        json!({"rootUri":root_uri,"capabilities":{"general":{"positionEncodings":["utf-8"]}}}),
    );
    assert_eq!(init.result.unwrap()["capabilities"]["positionEncoding"], "utf-8");
    Message::Notification(Notification::new("initialized".into(), json!({})))
        .write(&mut input)
        .unwrap();
    let symbols = rpc(&mut input, &mut output, "workspace/symbol", json!({"query":"Foo"}));
    assert_eq!(symbols.result.unwrap()[0]["name"], "Foo");
    let status = run(&root, &["status"]);
    assert_eq!(status["health"]["ops"][0]["total"], 1);
    let empty = rpc(
        &mut input,
        &mut output,
        "textDocument/hover",
        json!({"textDocument":{"uri":file},"position":{"line":50,"character":0}}),
    );
    assert!(empty.error.is_none());
    Message::Notification(Notification::new(
        "textDocument/didOpen".into(),
        json!({
            "textDocument":{"uri":file,"languageId":"java","version":1,"text":"class Foo {}"}
        }),
    ))
    .write(&mut input)
    .unwrap();
    Message::Notification(Notification::new(
        "textDocument/didChange".into(),
        json!({
            "textDocument":{"uri":file,"version":2},"contentChanges":[{"text":"class OnlyHere {}"}]
        }),
    ))
    .write(&mut input)
    .unwrap();
    let overlay = rpc(&mut input, &mut output, "workspace/symbol", json!({"query":"OnlyHere"}));
    assert_eq!(overlay.result.unwrap()[0]["name"], "OnlyHere");
    let error = rpc(
        &mut input,
        &mut output,
        "textDocument/definition",
        json!({"textDocument":{"uri":file},"position":{"line":0,"character":6}}),
    );
    assert_eq!(error.error.unwrap().code, lsp_server::ErrorCode::ContentModified as i32);
    assert_eq!(run(&root, &["symbol", "OnlyHere"]), json!([]));
    let canonical = lsp_types::Url::from_file_path(
        root.path().canonicalize().unwrap().join("src/Some File.java"),
    )
    .unwrap();
    assert_eq!(run(&root, &["definition", file.as_str(), "0", "6"])["uri"], json!(canonical));
    rpc(&mut input, &mut output, "shutdown", Value::Null);
    Message::Notification(Notification::new("exit".into(), Value::Null)).write(&mut input).unwrap();
    assert!(child.0.wait().unwrap().success());
    let after = run(&root, &["status"]);
    assert_eq!(after["daemonPid"], status["daemonPid"]);
    assert_eq!(after["positionEncoding"], "utf-16");
    assert_eq!(after["openDocuments"], 0);
    run(&root, &["stop"]);
}
