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
        .args(["definition", "src/Some File.java", "1", "6"])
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

fn fanout() -> tempfile::TempDir {
    use scip::types::symbol_information::Kind;
    use scip::types::{Document, Index, Occurrence, SymbolInformation, SymbolRole};
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    let bin = root.path().join("bazel-bin");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(root.path().join("MODULE.bazel"), "").unwrap();
    let mut shard = Index::new();
    let mut target = Document::new();
    target.relative_path = "src/Target.java".into();
    std::fs::write(
        src.join("Target.java"),
        "class Target { static void call() {} static void unused() {} }",
    )
    .unwrap();
    let method = "semanticdb maven . . Target#call().";
    for (name, start) in [("call", 27), ("unused", 49)] {
        let mut info = SymbolInformation::new();
        info.symbol = format!("semanticdb maven . . Target#{name}().");
        info.display_name = name.into();
        info.kind = Kind::StaticMethod.into();
        let mut def = Occurrence::new();
        def.symbol = info.symbol.clone();
        def.range = vec![0, start, start + name.len() as i32];
        def.symbol_roles = SymbolRole::Definition as i32;
        target.symbols.push(info);
        target.occurrences.push(def);
    }
    shard.documents.push(target);
    for i in 0..103 {
        let name = format!("Caller{i:03}");
        let text = format!("class {name} {{ void invoke() {{ Target.call(); }} }}");
        let mut doc = Document::new();
        doc.relative_path = format!("src/{name}.java");
        std::fs::write(root.path().join(&doc.relative_path), &text).unwrap();
        for (label, kind, symbol) in [
            (name.as_str(), Kind::Class, format!("semanticdb maven . . {name}#")),
            ("invoke", Kind::Method, format!("semanticdb maven . . {name}#invoke().")),
        ] {
            let mut info = SymbolInformation::new();
            info.symbol = symbol;
            info.display_name = label.into();
            info.kind = kind.into();
            let mut def = Occurrence::new();
            def.symbol = info.symbol.clone();
            let start = text.find(label).unwrap() as i32;
            def.range = vec![0, start, start + label.len() as i32];
            def.enclosing_range = vec![0, start, text.len() as i32 - 1];
            def.symbol_roles = SymbolRole::Definition as i32;
            doc.occurrences.push(def);
            doc.symbols.push(info);
        }
        let mut call = Occurrence::new();
        call.symbol = method.into();
        let start = text.find("call").unwrap() as i32;
        call.range = vec![0, start, start + 4];
        doc.occurrences.push(call);
        shard.documents.push(doc);
    }
    std::fs::write(bin.join("fanout.scip"), shard.write_to_bytes().unwrap()).unwrap();
    root
}

#[test]
fn fanout_and_external_edits() {
    let root = fanout();
    let refs =
        |column| run(&root, &["references", "src/Target.java", "0", column, "--limit", "200"]);
    let start = Instant::now();
    assert_eq!(refs("27")["total"], 103);
    eprintln!("cold references {:?}", start.elapsed());
    let status = run(&root, &["status"]);
    assert_eq!(status["indexBackend"], "sqlite");
    for args in [
        &["symbol", "Caller"][..],
        &["callers", "src/Target.java", "0", "27"],
        &["references", "src/Target.java", "0", "27"],
    ] {
        let mut samples = Vec::new();
        for _ in 0..10 {
            let start = Instant::now();
            let result = run(&root, args);
            samples.push(start.elapsed());
            if let Some(array) = result.as_array() {
                assert_eq!(array.len(), if args[0] == "symbol" { 50 } else { 100 });
            }
        }
        samples.sort();
        eprintln!("{} median {:?} max {:?}", args[0], samples[5], samples[9]);
    }
    for args in [
        &["symbol", "Caller", "--all", "--limit", "25"][..],
        &["callers", "src/Target.java", "0", "27", "--all", "--limit", "25"],
        &["references", "src/Target.java", "0", "27", "--all", "--limit", "25"],
    ] {
        let page = run(&root, args);
        assert_eq!(page["total"], 103);
        assert_eq!(page["returned"], 103);
        assert_eq!(page["truncated"], false);
        let rows = page["results"].as_array().unwrap();
        assert_eq!(
            rows.iter().map(Value::to_string).collect::<std::collections::HashSet<_>>().len(),
            103
        );
    }
    let result = command(&root)
        .args(["references", "src/Target.java", "0", "27", "--require-fresh", "--require-complete"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["status"],
        "requirements_unsatisfied"
    );
    let first = run(&root, &["symbol", "Caller", "--limit", "2"]);
    let cursor = first["nextCursor"].as_str().unwrap();
    let changed = command(&root).args(["symbol", "Other", "--cursor", cursor]).output().unwrap();
    assert_eq!(changed.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&changed.stdout).unwrap()["status"],
        "cursor_expired"
    );
    for i in 0..103 {
        let name = format!("Caller{i:03}");
        let call = if i == 0 { "Target.unused();" } else { "" };
        std::fs::write(
            root.path().join(format!("src/{name}.java")),
            format!("class {name} {{ void invoke() {{ {call} }} }}"),
        )
        .unwrap();
    }
    for _ in 0..2 {
        let removed = refs("27");
        assert_eq!(removed["total"], 0);
        assert_eq!(removed["staleResultsSuppressed"], 103);
        assert_eq!(removed["status"], "stale");
        assert_eq!(run(&root, &["callers", "src/Target.java", "0", "27"]), json!([]));
        assert_eq!(run(&root, &["symbol", "Caller000"])[0]["name"], "Caller000");
        let status = run(&root, &["status"]);
        assert_eq!(status["staleDocuments"], 103);
        assert_eq!(status["shardsVerified"], true);
        run(&root, &["stop"]);
    }
}

#[test]
fn source_only_navigation_survives_restart_and_external_edits() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    std::fs::write(root.path().join(".gitignore"), "Ignore.java\n").unwrap();
    std::fs::write(src.join("Ignore.java"), "class Ignored {}").unwrap();
    std::fs::write(src.join("Service.java"), "package example; class Service { void pay() {} }")
        .unwrap();
    assert_eq!(run(&root, &["symbol", "Service"])[0]["name"], "Service");
    assert_eq!(run(&root, &["outline", "src/Service.java"])[0]["children"][0]["name"], "pay");
    assert_eq!(run(&root, &["symbol", "Ignored"]), json!([]));
    run(&root, &["stop"]);
    assert_eq!(run(&root, &["symbol", "Service"])[0]["name"], "Service");
    assert_eq!(run(&root, &["status"])["native"]["reused"], 1);
    std::fs::write(src.join("New.java"), "class New { void unfinished() {").unwrap();
    std::fs::remove_file(src.join("Service.java")).unwrap();
    assert_eq!(run(&root, &["reindex", "--file", "src/New.java"])["scheduled"], true);
    let deadline = Instant::now() + Duration::from_secs(6);
    while run(&root, &["symbol", "New"]) == json!([]) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(run(&root, &["symbol", "Service"]), json!([]));
    run(&root, &["stop"]);
}

#[cfg(feature = "native-semantic")]
#[test]
fn native_semantics_resolve_cross_file_edits() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("MODULE.bazel"), "").unwrap();
    std::fs::write(
        src.join("Target.java"),
        "class Target { static void call() {} static void unused() {} }",
    )
    .unwrap();
    let caller = src.join("Caller.java");
    std::fs::write(&caller, "class Caller { void invoke() { Target.call(); } }").unwrap();
    let config = root.path().join("config.json");
    std::fs::write(
        &config,
        json!({"index":{"mode":"native","native":{"semanticEngine":"ristretto"}}}).to_string(),
    )
    .unwrap();
    run(&root, &["start", config.to_str().unwrap()]);
    let lookup = |column| {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let page = run(&root, &["references", "Target.java", "0", column, "--extended"]);
            if page["status"] != "index_loading" {
                return page;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let first = lookup("27");
    assert_eq!(first["resolution"], "native_resolved");
    assert_eq!(first["total"], 1);
    std::fs::write(&caller, "class Caller { void invoke() { Target.unused(); } }").unwrap();
    assert_eq!(lookup("27")["total"], 0);
    assert_eq!(lookup("49")["total"], 1);
    assert_eq!(
        run(&root, &["references", "Target.java", "0", "49"])["locations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let definition = run(&root, &["definition", "Caller.java", "0", "38", "--extended"]);
    assert_eq!(definition["results"][0]["range"]["start"]["character"], 49);
    run(&root, &["stop"]);
}

#[test]
fn a_running_source_daemon_adopts_new_shards() {
    let root = fanout();
    let bin = root.path().join("bazel-bin");
    let data = std::fs::read(bin.join("fanout.scip")).unwrap();
    std::fs::remove_file(bin.join("fanout.scip")).unwrap();
    let before = run(&root, &["symbol", "Caller", "--extended"]);
    assert_eq!(before["resolution"], "syntactic_declaration");
    let pid = run(&root, &["status"])["daemonPid"].clone();
    std::fs::write(bin.join("fanout.scip"), data).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = run(&root, &["status"]);
        if status["indexBackend"] == "sqlite" {
            assert_eq!(status["daemonPid"], pid);
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(run(&root, &["references", "src/Target.java", "0", "27"])["total"], 103);
    run(&root, &["stop"]);
}

#[test]
fn stale_filtering_preserves_pages_and_restores_declarations() {
    let root = fanout();
    run(&root, &["start", "--mode", "hybrid"]);
    wait_for_hybrid(&root);
    assert_eq!(run(&root, &["references", "src/Target.java", "0", "27"])["total"], 103);
    let revision = || run(&root, &["status"])["native"]["revision"].as_i64().unwrap();
    let wait_for_symbol = |previous, name: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while revision() <= previous || run(&root, &["symbol", name])[0]["name"] != name {
            assert!(Instant::now() < deadline, "source update for {name} did not settle");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let caller = root.path().join("src/Caller000.java");
    let original = std::fs::read(&caller).unwrap();
    let first = run(&root, &["symbol", "Caller000"]);
    assert_eq!(first[0]["name"], "Caller000");
    let before_edit = revision();
    std::fs::write(&caller, "class Changed {}").unwrap();
    wait_for_symbol(before_edit, "Changed");
    let page =
        run(&root, &["references", "src/Target.java", "0", "27", "--extended", "--limit", "1"]);
    assert_eq!(page["staleResultsSuppressed"], 1);
    let plain = run(&root, &["references", "src/Target.java", "0", "27", "--limit", "1"]);
    let before_add = revision();
    std::fs::write(root.path().join("src/Unrelated.java"), "class Unrelated {}").unwrap();
    wait_for_symbol(before_add, "Unrelated");
    let plain_next = run(
        &root,
        &[
            "references",
            "src/Target.java",
            "0",
            "27",
            "--limit",
            "1",
            "--cursor",
            &plain["nextCursor"].to_string(),
        ],
    );
    assert_eq!(plain_next["locations"].as_array().unwrap().len(), 1);
    assert_ne!(plain_next["locations"], plain["locations"]);
    let next = run(
        &root,
        &[
            "references",
            "src/Target.java",
            "0",
            "27",
            "--extended",
            "--limit",
            "1",
            "--cursor",
            page["nextCursor"].as_str().unwrap(),
        ],
    );
    assert_eq!(next["total"], 102);
    assert_eq!(next["generation"], page["generation"]);
    assert_ne!(page["results"], next["results"]);
    assert_eq!(next["results"], plain_next["locations"]);
    assert_eq!(run(&root, &["symbol", "Caller000"]), json!([]));
    let assert_expired = |cursor: &Value| {
        let expired = command(&root)
            .args([
                "references",
                "src/Target.java",
                "0",
                "27",
                "--extended",
                "--cursor",
                cursor.as_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(expired.status.code(), Some(2));
        assert_eq!(
            serde_json::from_slice::<Value>(&expired.stdout).unwrap()["status"],
            "cursor_expired"
        );
    };
    // A second edit leaves the same path suppressed but changes its content.
    std::fs::write(&caller, "class ChangedAgain {}").unwrap();
    assert_expired(&next["nextCursor"]);
    let changed =
        run(&root, &["references", "src/Target.java", "0", "27", "--extended", "--limit", "1"]);
    assert_eq!(changed["staleResultsSuppressed"], 1);
    let before_restore = revision();
    std::fs::write(&caller, original).unwrap();
    wait_for_symbol(before_restore, "Caller000");
    assert_expired(&changed["nextCursor"]);
    assert_eq!(run(&root, &["symbol", "Caller000"]), first);
    assert_eq!(run(&root, &["status"])["staleDocuments"], 0);
    run(&root, &["stop"]);
}

#[test]
fn native_outlines_are_bounded_and_strict_queries_fail_closed() {
    let root = workspace();
    let src = root.path().join("src");
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("External.java"), "class External {}").unwrap();
    std::os::unix::fs::symlink(other.path(), src.join("link")).unwrap();
    let file = std::fs::File::create(src.join("Large.java")).unwrap();
    std::io::Write::write_all(&mut &file, b"class Large {}").unwrap();
    file.set_len(8 * 1024 * 1024 + 1).unwrap();
    run(&root, &["start", "--mode", "native"]);
    for path in ["src/link/External.java", "src/Large.java", "src/Missing.java"] {
        let result = command(&root).args(["outline", path, "--require-compiler"]).output().unwrap();
        assert_eq!(result.status.code(), Some(2));
        let response: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(response["status"], "requirements_unsatisfied");
        assert_eq!(response["results"], json!([]));
        assert_eq!(run(&root, &["outline", path]), json!([]));
    }
    run(&root, &["stop"]);
}

// A first symbol query can legitimately run against the source index alone.
fn wait_for_hybrid(root: &tempfile::TempDir) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = run(root, &["status"]);
        if matches!(status["indexBackend"].as_str(), Some("memory" | "sqlite"))
            && status["native"]["initialScanComplete"] == true
        {
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn mixed_pages_keep_native_evidence_and_strict_queries_reject_it() {
    let root = workspace();
    std::fs::write(root.path().join("src/FooNew.java"), "class FooNew {}").unwrap();
    std::fs::write(root.path().join("src/Empty.java"), "// no symbols").unwrap();
    run(&root, &["start", "--mode", "hybrid"]);
    wait_for_hybrid(&root);
    let q = run(&root, &["symbol", "Foo", "--all", "--limit", "1"]);
    assert_eq!(q["returned"], 2);
    assert_eq!(q["resolution"], "syntactic_declaration");
    assert_eq!(q["backends"].as_array().unwrap().len(), 2);
    let result =
        command(&root).args(["outline", "src/Empty.java", "--require-compiler"]).output().unwrap();
    assert_eq!(result.status.code(), Some(2));
    run(&root, &["stop"]);
}

#[test]
fn cold_requests_wait_for_source_discovery() {
    let root = tempfile::tempdir().unwrap();
    // Keep workspace discovery independent of neighboring test daemons.
    std::fs::create_dir(root.path().join("src")).unwrap();
    std::fs::create_dir(root.path().join("src/.git")).unwrap();
    std::fs::write(root.path().join("src/A.java"), "class A {}").unwrap();
    assert_eq!(run(&root, &["coverage"])["source"]["indexed"], 1);
    run(&root, &["stop"]);
    assert_eq!(run(&root, &["reindex", "--file", "A.java"])["scheduled"], true);
    run(&root, &["stop"]);
    assert_eq!(run(&root, &["explain", "--file", "A.java"])["status"], "resolved");
    run(&root, &["stop"]);
}

#[test]
fn sqlite_search_filters_all_changed_files_before_pagination() {
    let root = fanout();
    // Isolate the SQLite page from legitimate native generation changes.
    run(&root, &["start", "--mode", "scip"]);
    assert_eq!(run(&root, &["symbol", "Caller", "--limit", "1"])["total"], 103);
    for file in ["Caller000.java", "Caller001.java"] {
        std::fs::write(root.path().join("src").join(file), "class Renamed {}").unwrap();
    }
    let page = run(&root, &["symbol", "Caller", "--limit", "1"]);
    assert_eq!(page["total"], 101);
    assert_eq!(page["results"][0]["name"], "Caller002");
    let next = run(
        &root,
        &["symbol", "Caller", "--limit", "1", "--cursor", page["nextCursor"].as_str().unwrap()],
    );
    assert_eq!(next["total"], 101);
    assert_eq!(next["results"][0]["name"], "Caller003");
    run(&root, &["stop"]);
}

#[test]
fn hybrid_pages_count_off_page_native_matches_once() {
    let root = fanout();
    run(&root, &["start", "--mode", "hybrid"]);
    wait_for_hybrid(&root);
    assert_eq!(run(&root, &["status"])["indexBackend"], "sqlite");
    let revision = run(&root, &["symbol", "Caller", "--limit", "1"]);
    assert_eq!(revision["total"], 103);
    let before = run(&root, &["status"])["native"]["revision"].as_i64().unwrap();
    for file in ["Caller000.java", "Caller001.java"] {
        let path = root.path().join("src").join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{text} // edited")).unwrap();
    }
    run(&root, &["reindex"]);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = run(&root, &["status"]);
        if status["native"]["revision"].as_i64().unwrap() >= before + 2
            && status["native"]["scanning"] == false
            && status["indexLoading"] == false
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(30));
    }
    let page = run(&root, &["symbol", "Caller", "--limit", "1"]);
    assert_eq!(page["total"], 103);
    let next = run(
        &root,
        &["symbol", "Caller", "--limit", "1", "--cursor", page["nextCursor"].as_str().unwrap()],
    );
    assert_eq!(next["total"], 103);
    assert_ne!(page["results"], next["results"]);
    let all = run(&root, &["symbol", "Caller", "--limit", "1", "--all"]);
    assert_eq!(all["returned"], 103);
    assert_eq!(
        all["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        103
    );
    run(&root, &["stop"]);
}

#[test]
fn warm_declarations_are_available_while_compiler_discovery_is_blocked() {
    use std::os::unix::fs::PermissionsExt;
    let root = workspace();
    run(&root, &["start", "--mode", "native"]);
    assert_eq!(run(&root, &["symbol", "Foo"])[0]["name"], "Foo");
    assert_eq!(run(&root, &["stop"])["stopping"], true);
    // The old daemon must release ownership before the next mode can start.
    let lock = std::fs::read_dir(root.path().join("run"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .unwrap();
    std::fs::File::open(lock).unwrap().try_lock().expect("stop replied before unlock");

    let bazel = root.path().join("slow-bazel");
    std::fs::write(&bazel, "#!/bin/sh\nsleep 3\nexit 1\n").unwrap();
    std::fs::set_permissions(&bazel, std::fs::Permissions::from_mode(0o755)).unwrap();
    let opts = root.path().join("config.json");
    std::fs::write(&opts, json!({"bazel":bazel,"outputBase":root.path().join("base")}).to_string())
        .unwrap();
    for mode in ["hybrid", "auto"] {
        run(&root, &["start", opts.to_str().unwrap(), "--mode", mode]);
        let started = Instant::now();
        let outline = run(&root, &["outline", "src/Some File.java", "--extended"]);
        assert_eq!(outline["results"][0]["name"], "Foo");
        assert!(started.elapsed() < Duration::from_secs(1));
        let symbol = run(&root, &["symbol", "Foo", "--extended"]);
        assert_eq!(symbol["resolution"], "syntactic_declaration");
        assert_eq!(symbol["coverage"]["state"], "partial");
        assert_eq!(symbol["results"][0]["name"], "Foo");
        let status = run(&root, &["status"]);
        assert_eq!(status["startupState"], "loading");
        assert_eq!(status["native"]["reused"], 1);
        assert_eq!(status["indexBackend"], "native");
        run(&root, &["stop"]);
    }
}

#[test]
fn a_negative_symbol_result_survives_reconciliation_and_restart() {
    let root = workspace();
    // Keep the CLI's own request directories outside the source selection
    // while this test deliberately holds the writer's SQLite lock.
    std::fs::write(root.path().join(".gitignore"), "run/\n").unwrap();
    for _ in 0..2 {
        run(&root, &["start", "--mode", "native"]);
        let deadline = Instant::now() + Duration::from_secs(3);
        // A warm cache can report completion before startup reconciliation ends.
        loop {
            let native = &run(&root, &["status"])["native"];
            if native["initialScanComplete"] == true && native["scanning"] == false {
                break;
            }
            assert!(Instant::now() < deadline);
        }
        // Pin the writer in its next reconciliation. Readers still have a
        // complete WAL snapshot, making this assertion independent of scan speed.
        let db = rusqlite::Connection::open(
            root.path().join(".jabar/index/native/declarations-v3.sqlite"),
        )
        .unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        run(&root, &["reindex"]);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let native = &run(&root, &["status"])["native"];
            if native["scanning"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "{native}");
        }
        let result = run(&root, &["symbol", "Absent", "--extended"]);
        assert_eq!(result["status"], "no_match");
        assert_eq!(result["freshness"], "checking");
        assert_eq!(result["coverage"]["state"], "partial");
        assert_eq!(result["total"], 0);
        db.execute_batch("ROLLBACK").unwrap();
        run(&root, &["stop"]);
    }
}

#[test]
fn slow_enumeration_does_not_serialize_other_cli_clients() {
    let root = fanout();
    run(&root, &["start", "--mode", "scip"]);
    assert_eq!(run(&root, &["symbol", "Caller", "--limit", "1"])["total"], 103);
    let initial = run(&root, &["status"]);
    let before = initial["health"]["ops"][0]["total"].as_u64().unwrap();
    let mut slow = command(&root)
        .args(["symbol", "Caller", "--all", "--limit", "1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = run(&root, &["status"]);
        assert_eq!(status["daemonPid"], initial["daemonPid"]);
        if status["health"]["ops"][0]["total"].as_u64().unwrap() > before {
            break;
        }
        assert!(Instant::now() < deadline);
    }
    let outline = run(&root, &["outline", "src/Caller000.java"]);
    assert_eq!(outline[0]["name"], "Caller000");
    assert!(slow.try_wait().unwrap().is_none(), "outline waited for full enumeration");
    assert!(slow.wait().unwrap().success());
    run(&root, &["stop"]);
}

#[test]
fn bounded_native_search_preserves_ranking_across_pages() {
    let root = workspace();
    std::fs::write(
        root.path().join("src/Methods.java"),
        "class Methods { void target() {} void getZulu() {} void getAble() {} void get() {} }",
    )
    .unwrap();
    run(&root, &["start", "--mode", "native"]);
    for needle in ["GeT", "ge"] {
        let first = run(&root, &["symbol", needle, "--limit", "2"]);
        assert_eq!(first["total"], 4);
        assert_eq!(first["results"][0]["name"], "get");
        assert_eq!(first["results"][1]["name"], "getAble");
        let next = run(
            &root,
            &["symbol", needle, "--limit", "2", "--cursor", first["nextCursor"].as_str().unwrap()],
        );
        assert_eq!(next["results"][0]["name"], "getZulu");
        assert_eq!(next["results"][1]["name"], "target");
        assert_eq!(next["truncated"], false);
    }
    run(&root, &["stop"]);
}
