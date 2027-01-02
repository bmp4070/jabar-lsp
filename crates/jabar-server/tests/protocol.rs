//! Drives a real LSP session over an in-memory connection.
//!
//! These exercise the wire protocol rather than any handler's logic: that every
//! request gets exactly one response, that the lifecycle sequence is honoured,
//! and that a client sending nonsense does not take the server down. Those are
//! the properties that are painful to retrofit and easy to break.

use std::thread;
use std::time::{Duration, Instant};

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::Notification as _;
use lsp_types::request::Request as _;
use protobuf::Message as _;
use serde_json::{Value, json};

/// A client talking to a server running on its own thread.
struct Harness {
    client: Connection,
    server: Option<thread::JoinHandle<anyhow::Result<()>>>,
    next_id: i32,
    /// The `InitializeResult` the server replied with.
    initialized: Value,
}

impl Harness {
    /// Starts a server and completes the `initialize` handshake.
    ///
    /// `client_capabilities` is passed through verbatim so tests can control
    /// encoding negotiation.
    fn start(root: Option<&str>, client_capabilities: Value) -> Harness {
        Self::start_with_options(root, client_capabilities, json!({}))
    }

    fn start_with_options(
        root: Option<&str>,
        client_capabilities: Value,
        options: Value,
    ) -> Harness {
        let (server_conn, client_conn) = Connection::memory();
        let server = thread::spawn(move || jabar_server::run_server(server_conn));

        let mut harness = Harness {
            client: client_conn,
            server: Some(server),
            next_id: 0,
            initialized: Value::Null,
        };

        let params = json!({
            "processId": null,
            "clientInfo": { "name": "harness", "version": "1.0" },
            "capabilities": client_capabilities,
            "workspaceFolders": root.map(|r| json!([{ "uri": r, "name": "root" }])),
            "initializationOptions": options,
        });
        let id = harness.send_request(lsp_types::request::Initialize::METHOD, params);
        let result = harness.expect_ok(id);
        harness.send_notification(lsp_types::notification::Initialized::METHOD, json!({}));

        harness.initialized = result;
        harness
    }

    fn capabilities(&self) -> &Value {
        &self.initialized["capabilities"]
    }

    fn send_request(&mut self, method: &str, params: Value) -> RequestId {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        let request = Request { id: id.clone(), method: method.to_owned(), params };
        self.client.sender.send(Message::Request(request)).expect("server should be listening");
        id
    }

    fn send_notification(&self, method: &str, params: Value) {
        let notification = Notification { method: method.to_owned(), params };
        self.client
            .sender
            .send(Message::Notification(notification))
            .expect("server should be listening");
    }

    /// Waits for the response to `id`, failing on anything else.
    fn recv_response(&self, id: &RequestId) -> Response {
        loop {
            match self.client.receiver.recv().expect("server closed the connection") {
                Message::Response(response) => {
                    assert_eq!(&response.id, id, "response arrived for the wrong request");
                    return response;
                }
                // Server-initiated traffic is fine to skip past.
                Message::Notification(_) | Message::Request(_) => continue,
            }
        }
    }

    fn expect_ok(&self, id: RequestId) -> Value {
        let response = self.recv_response(&id);
        assert!(response.error.is_none(), "expected success, got {:?}", response.error);
        response.result.expect("a successful response carries a result")
    }

    fn expect_err(&self, id: RequestId) -> lsp_server::ResponseError {
        let response = self.recv_response(&id);
        assert!(response.result.is_none(), "expected an error, got {:?}", response.result);
        response.error.expect("a failed response carries an error")
    }

    fn status(&mut self) -> Value {
        let id = self.send_request("jabar/status", json!(null));
        self.expect_ok(id)
    }

    /// Runs the shutdown/exit sequence and asserts the server thread ended
    /// cleanly.
    fn shutdown(mut self) {
        let id = self.send_request(lsp_types::request::Shutdown::METHOD, json!(null));
        self.expect_ok(id);
        self.send_notification(lsp_types::notification::Exit::METHOD, json!(null));

        let server = self.server.take().expect("server handle");
        server.join().expect("server thread panicked").expect("server returned an error");
    }
}

#[cfg(unix)]
#[test]
fn initialize_and_status_respond_while_bazel_discovery_is_slow() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    let bazel = temp.path().join("slow-bazel");
    std::fs::write(&bazel, "#!/bin/sh\nsleep 2\nexit 1\n").unwrap();
    let mut permissions = std::fs::metadata(&bazel).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&bazel, permissions).unwrap();
    let uri = format!("file://{}", temp.path().display());
    let started = Instant::now();
    let mut harness = Harness::start_with_options(
        Some(&uri),
        default_client(),
        json!({ "bazel": bazel, "outputBase": temp.path().join("output-base") }),
    );
    assert!(started.elapsed() < Duration::from_secs(1), "initialize waited for Bazel");
    let status = harness.status();
    assert_eq!(status["indexLoading"], json!(true));
    assert_eq!(status["startupState"], json!("loading"));
    let id = harness.send_request("workspace/symbol", json!({ "query": "Foo" }));
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("IndexNotReady"));
    harness.shutdown();
}

#[test]
fn startup_eventually_publishes_a_complete_shard_generation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".jabar/index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut occurrence = scip::types::Occurrence::new();
    occurrence.range = vec![0, 6, 9];
    occurrence.symbol = "semanticdb maven . . example/Foo#".to_owned();
    occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
    let mut info = scip::types::SymbolInformation::new();
    info.symbol = occurrence.symbol.clone();
    info.display_name = "Foo".to_owned();
    info.kind = scip::types::symbol_information::Kind::Class.into();
    let mut document = scip::types::Document::new();
    document.language = "java".to_owned();
    document.relative_path = "src/Foo.java".to_owned();
    document.occurrences.push(occurrence);
    document.symbols.push(info);
    let mut shard = scip::types::Index::new();
    shard.documents.push(document);
    std::fs::write(dir.join("foo.scip"), shard.write_to_bytes().unwrap()).unwrap();

    let uri = format!("file://{}", temp.path().display());
    let mut harness = Harness::start(Some(&uri), default_client());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = harness.status();
        if status["indexLoaded"] == json!(true) {
            assert_eq!(status["startupState"], json!("ready"));
            assert_eq!(status["indexedDefinitions"], json!(1));
            break;
        }
        assert!(Instant::now() < deadline, "startup did not publish: {status}");
        thread::sleep(Duration::from_millis(10));
    }
    let id = harness.send_request("workspace/symbol", json!({ "query": "Foo" }));
    let symbols = harness.expect_ok(id);
    assert_eq!(symbols.as_array().unwrap().len(), 1);
    harness.shutdown();
}

#[test]
fn definition_cache_is_published_and_corruption_falls_back_to_shards() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("bazel-bin");
    std::fs::create_dir_all(&dir).unwrap();
    let mut occurrence = scip::types::Occurrence::new();
    occurrence.range = vec![0, 6, 9];
    occurrence.symbol = "semanticdb maven . . example/Foo#".to_owned();
    occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
    let mut document = scip::types::Document::new();
    document.language = "java".to_owned();
    document.relative_path = "Foo.java".to_owned();
    let mut info = scip::types::SymbolInformation::new();
    info.symbol = occurrence.symbol.clone();
    info.documentation.push("Foo documentation".into());
    document.symbols.push(info);
    let mut usage = occurrence.clone();
    usage.range = vec![1, 0, 3];
    usage.symbol_roles = 0;
    document.occurrences.push(usage);
    document.occurrences.push(occurrence);
    let mut shard = scip::types::Index::new();
    shard.documents.push(document);
    std::fs::write(dir.join("foo.scip"), shard.write_to_bytes().unwrap()).unwrap();
    std::fs::write(root.join("Foo.java"), "class Foo {}\nFoo x;\n").unwrap();
    let uri = lsp_types::Url::from_directory_path(root).unwrap().to_string();
    let doc = lsp_types::Url::from_file_path(root.join("Foo.java")).unwrap().to_string();
    let mut harness = Harness::start(Some(&uri), default_client());
    let pointer = root.join(".jabar/index/definitions/CURRENT");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pointer.exists() || harness.status()["indexBackend"] != "sqlite" {
        assert!(Instant::now() < deadline, "definition cache was not published");
        thread::sleep(Duration::from_millis(20));
    }
    harness.shutdown();
    // Restart without a snapshot. Ask for a definition first so the request
    // requires the SQLite generation even when native symbols publish first.
    let snapshot = root.join(".jabar/index/cache/CURRENT");
    if snapshot.is_file() {
        std::fs::rename(&snapshot, snapshot.with_extension("saved")).unwrap();
    }
    let mut warm = Harness::start(Some(&uri), utf8_client());
    let pos = json!({"textDocument":{"uri":doc},"position":{"line":1,"character":1},"context":{"includeDeclaration":true}});
    let id = warm.send_request("textDocument/definition", pos.clone());
    assert_eq!(warm.expect_ok(id)["uri"], doc);
    let id = warm.send_request("workspace/symbol", json!({"query":"foo"}));
    assert_eq!(warm.expect_ok(id).as_array().unwrap().len(), 1);
    let status = warm.status();
    assert_eq!(status["indexBackend"], "sqlite");
    assert_eq!(status["indexedDefinitions"], 1);
    assert_eq!(status["indexLoaded"], true);
    let id = warm.send_request("jabar/references", pos.clone());
    assert_eq!(warm.expect_ok(id)["total"], 2);
    let id = warm.send_request("textDocument/hover", pos.clone());
    assert!(!warm.expect_ok(id).is_null());
    let id = warm.send_request("textDocument/documentSymbol", pos);
    assert_eq!(warm.expect_ok(id).as_array().unwrap().len(), 1);
    open(&warm, &doc, "class Renamed {}");
    let id = warm.send_request("workspace/symbol", json!({"query":"foo"}));
    assert!(warm.expect_ok(id).as_array().unwrap().is_empty());
    warm.shutdown();
    let generation = std::fs::read_to_string(&pointer).unwrap();
    let data = pointer.parent().unwrap().join(generation.trim());
    let file = symbol_index::disk::piece_path(&data.join("pieces"), 0);
    use std::io::{Read as _, Seek as _, Write as _};
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(file).unwrap();
    file.seek(std::io::SeekFrom::Start(128)).unwrap();
    let mut byte = [0];
    file.read_exact(&mut byte).unwrap();
    file.seek(std::io::SeekFrom::Start(128)).unwrap();
    file.write_all(&[byte[0] ^ 1]).unwrap();
    drop(file);
    let mut harness = Harness::start(Some(&uri), default_client());
    let id = harness.send_request(
        "textDocument/definition",
        json!({ "textDocument": {"uri": doc}, "position": {"line": 0, "character": 7} }),
    );
    let answer = harness.expect_ok(id);
    assert_eq!(answer["uri"], json!(doc));
    harness.shutdown();
}

fn utf8_client() -> Value {
    json!({ "general": { "positionEncodings": ["utf-8", "utf-16"] } })
}

fn default_client() -> Value {
    json!({})
}

fn open(harness: &Harness, uri: &str, text: &str) {
    harness.send_notification(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": uri, "languageId": "java", "version": 1, "text": text } }),
    );
}

#[test]
fn completes_the_full_lifecycle() {
    let harness = Harness::start(None, default_client());
    harness.shutdown();
}

#[test]
fn negotiates_utf8_when_the_client_offers_it() {
    let harness = Harness::start(None, utf8_client());
    assert_eq!(harness.capabilities()["positionEncoding"], json!("utf-8"));
    harness.shutdown();
}

#[test]
fn falls_back_to_utf16_when_the_client_is_silent() {
    // The protocol default. Guessing utf-8 here would skew every range on any
    // file containing a non-ASCII character.
    let harness = Harness::start(None, default_client());
    assert_eq!(harness.capabilities()["positionEncoding"], json!("utf-16"));
    harness.shutdown();
}

#[test]
fn advertises_implemented_operations_before_the_index_is_ready() {
    let harness = Harness::start(None, utf8_client());
    let caps = harness.capabilities();
    for implemented in [
        "documentSymbolProvider",
        "workspaceSymbolProvider",
        "definitionProvider",
        "referencesProvider",
        "hoverProvider",
        "implementationProvider",
        "callHierarchyProvider",
    ] {
        assert!(caps.get(implemented).is_some(), "{implemented} should be advertised");
    }
    assert!(caps.get("completionProvider").is_none());
    assert!(caps.get("textDocumentSync").is_some(), "text sync is implemented");
    harness.shutdown();
}

#[test]
fn an_unknown_method_is_refused_rather_than_answered_empty() {
    // All nine client operations are served now, so this uses one that is
    // deliberately out of scope. The property under test is that jabar never
    // answers a method it does not serve.
    let mut harness = Harness::start(None, utf8_client());
    let id = harness.send_request("textDocument/completion", json!({}));
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::MethodNotFound as i32);
    assert!(error.message.contains("completion"), "message: {}", error.message);
    harness.shutdown();
}

#[test]
fn an_implemented_query_without_an_index_refuses_rather_than_returning_null() {
    // `definition` is implemented, but there is no index. A null result would
    // read as "no definition exists", which is a different and false claim.
    let mut harness = Harness::start(Some("file:///repo"), utf8_client());
    let id = harness.send_request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": "file:///repo/A.java" },
            "position": { "line": 0, "character": 0 }
        }),
    );
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("IndexNotReady"), "message: {}", error.message);
    harness.shutdown();
}

#[test]
fn text_sync_reaches_the_vfs() {
    let mut harness = Harness::start(None, utf8_client());
    let before = harness.status();
    assert_eq!(before["openDocuments"], json!(0));
    assert_eq!(before["vfsRevision"], json!(0));

    open(&harness, "file:///repo/A.java", "class A {}\n");
    let after = harness.status();
    assert_eq!(after["openDocuments"], json!(1));
    assert_eq!(after["vfsFiles"], json!(1));
    assert_eq!(after["vfsRevision"], json!(1), "the open should have advanced the revision");
    assert_eq!(after["pendingChanges"], json!(false), "unused VFS payloads are drained");
    assert_eq!(after["staleDocuments"], json!(1));
    harness.shutdown();
}

#[test]
fn incremental_edits_are_applied_in_order() {
    let mut harness = Harness::start(None, utf8_client());
    open(&harness, "file:///repo/A.java", "class A {}\n");

    harness.send_notification(
        lsp_types::notification::DidChangeTextDocument::METHOD,
        json!({
            "textDocument": { "uri": "file:///repo/A.java", "version": 2 },
            "contentChanges": [{
                "range": { "start": { "line": 0, "character": 6 },
                           "end":   { "line": 0, "character": 7 } },
                "text": "Bee"
            }],
        }),
    );
    let status = harness.status();
    assert_eq!(status["vfsRevision"], json!(2), "the edit changed the content");
    assert_eq!(status["pendingChanges"], json!(false));
    assert_eq!(status["staleDocuments"], json!(1));
    harness.shutdown();
}

#[test]
fn an_edit_that_changes_nothing_does_not_advance_the_revision() {
    // Agents rewrite files with identical bytes constantly. If that counted as a
    // change, every such write would invalidate the world.
    let mut harness = Harness::start(None, utf8_client());
    open(&harness, "file:///repo/A.java", "class A {}\n");
    let before = harness.status()["vfsRevision"].clone();

    harness.send_notification(
        lsp_types::notification::DidChangeTextDocument::METHOD,
        json!({
            "textDocument": { "uri": "file:///repo/A.java", "version": 2 },
            "contentChanges": [{ "text": "class A {}\n" }],
        }),
    );
    assert_eq!(harness.status()["vfsRevision"], before);
    harness.shutdown();
}

#[test]
fn malformed_params_do_not_kill_the_session() {
    // A notification gets no response, so a client cannot learn it was rejected.
    // The server must stay usable regardless.
    let mut harness = Harness::start(None, utf8_client());
    harness.send_notification(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "nonsense": true }),
    );
    assert_eq!(harness.status()["openDocuments"], json!(0), "the bad notification was dropped");
    harness.shutdown();
}

#[test]
fn an_unsupported_uri_scheme_is_ignored_not_fatal() {
    // `untitled:` is a buffer never written to disk. Editors send these.
    let mut harness = Harness::start(None, utf8_client());
    open(&harness, "untitled:Untitled-1", "class Scratch {}");
    assert_eq!(harness.status()["openDocuments"], json!(0));
    harness.shutdown();
}

#[test]
fn requests_after_shutdown_are_refused() {
    // Per the spec, everything after `shutdown` must fail until `exit`.
    let mut harness = Harness::start(None, utf8_client());
    let id = harness.send_request(lsp_types::request::Shutdown::METHOD, json!(null));
    harness.expect_ok(id);

    let id = harness.send_request("jabar/status", json!(null));
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidRequest as i32);

    harness.send_notification(lsp_types::notification::Exit::METHOD, json!(null));
    let server = harness.server.take().expect("server handle");
    server.join().expect("server thread panicked").expect("server returned an error");
}

#[test]
fn the_custom_references_method_reports_what_the_standard_one_hides() {
    // LSP's `references` returns a bare array, so truncation is invisible. On
    // Gerrit, references to `Project` withhold 1,483 of 1,683 silently, and an
    // agent reads 200 as the whole answer. The custom method carries the count.
    let mut harness = Harness::start(Some("file:///repo"), utf8_client());
    let params = json!({
        "textDocument": { "uri": "file:///repo/A.java" },
        "position": { "line": 0, "character": 0 },
        "context": { "includeDeclaration": false }
    });
    // Without an index both refuse, which is the point: neither invents an
    // empty answer. The shapes are still distinguishable.
    let id = harness.send_request("jabar/references", params.clone());
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);

    let id = harness.send_request(lsp_types::request::References::METHOD, params);
    let error = harness.expect_err(id);
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    harness.shutdown();
}

#[test]
fn the_workspace_root_is_picked_up() {
    let mut harness = Harness::start(Some("file:///repo/workspace"), utf8_client());
    let status = harness.status();
    assert_eq!(status["workspaceRoot"], json!("/repo/workspace"));
    assert_eq!(status["buildGraphAvailable"], json!(false));
    harness.shutdown();
}

#[test]
fn status_reports_a_healthy_server() {
    let mut harness = Harness::start(None, utf8_client());
    let status = harness.status();
    assert_eq!(status["indexLoading"], json!(false));
    assert_eq!(status["health"]["concerns"], json!([]), "nothing should have tripped a threshold");
    assert!(status["health"]["ops"].is_array());
    harness.shutdown();
}

#[test]
fn status_reports_telemetry_export_off_by_default() {
    let mut harness = Harness::start(None, utf8_client());
    let telemetry = harness.status()["telemetry"].clone();
    let compiled = cfg!(feature = "otel");
    let reason = if compiled { "disabled" } else { "feature_not_compiled" };
    assert_eq!(telemetry["compiled"], json!(compiled));
    assert_eq!(telemetry["enabled"], json!(false));
    assert_eq!(telemetry["exportEnabled"], json!(false));
    assert_eq!(telemetry["configurationValid"], json!(true));
    assert_eq!(telemetry["reason"], json!(reason));
    assert_eq!(telemetry["exporter"]["state"], json!("disabled"));
    assert_eq!(telemetry["exporter"]["exported"], json!(0));
    harness.shutdown();
}

#[test]
fn reference_pages_preserve_ranking_and_expire_on_reload() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("src")).unwrap();
    std::fs::write(temp.path().join("src/B.java"), "Foo").unwrap();
    let dir = temp.path().join(".jabar/index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut shard = scip::types::Index::new();
    // Ingestion order intentionally conflicts with proximity and line order.
    for (path, count) in [("a/Z.java", 5001), ("src/B.java", 1), ("src/Foo.java", 2)] {
        let mut doc = scip::types::Document::new();
        doc.relative_path = path.to_owned();
        doc.language = "java".to_owned();
        for line in (0..count).rev() {
            let mut occurrence = scip::types::Occurrence::new();
            occurrence.symbol = "semanticdb maven . . example/Foo#".to_owned();
            occurrence.range = vec![line, 0, 3];
            if path == "src/Foo.java" && line == 0 {
                occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
            }
            doc.occurrences.push(occurrence);
        }
        shard.documents.push(doc);
    }
    std::fs::write(dir.join("foo.scip"), shard.write_to_bytes().unwrap()).unwrap();
    let root = lsp_types::Url::from_directory_path(temp.path()).unwrap();
    let mut harness = Harness::start(Some(root.as_str()), default_client());
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.status()["indexLoaded"] != true {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let mut params = json!({
        "textDocument": {"uri": root.join("src/Foo.java").unwrap()},
        "position": {"line": 0, "character": 0},
        "context": {"includeDeclaration": true},
        "limit": 2,
    });
    let id = harness.send_request("textDocument/references", params.clone());
    let standard = harness.expect_ok(id);
    assert_eq!(standard.as_array().unwrap().len(), 5000);
    let id = harness.send_request("jabar/references", params.clone());
    let first = harness.expect_ok(id);
    assert_eq!(first["total"], 5004);
    assert_eq!(first["returned"], 2);
    assert_eq!(first["truncated"], true);
    assert_eq!(first["locations"][0]["range"]["start"]["line"], 0);
    assert_eq!(first["locations"][1]["range"]["start"]["line"], 1);
    assert!(first["nextCursor"].is_object());
    let caller = root.join("src/B.java").unwrap();
    open(&harness, caller.as_str(), "Foo");
    params["cursor"] = first["nextCursor"].clone();
    params["limit"] = json!(5000);
    let id = harness.send_request("jabar/references", params.clone());
    let middle = harness.expect_ok(id);
    assert_eq!(middle["locations"][0]["uri"], json!(root.join("src/B.java").unwrap()));
    assert_eq!(middle["returned"], 5000);
    assert_eq!(middle["locations"].as_array().unwrap()[..4998], standard.as_array().unwrap()[2..]);
    harness.send_notification(
        lsp_types::notification::DidCloseTextDocument::METHOD,
        json!({"textDocument":{"uri":caller}}),
    );
    params["cursor"] = middle["nextCursor"].clone();
    let id = harness.send_request("jabar/references", params.clone());
    let last = harness.expect_ok(id);
    assert_eq!(last["returned"], 2);
    assert_eq!(last["locations"][0]["range"]["start"]["line"], 4999);
    assert_eq!(last["locations"][1]["range"]["start"]["line"], 5000);
    assert!(last["nextCursor"].is_null());

    let mut changed = params.clone();
    changed["context"]["includeDeclaration"] = json!(false);
    let id = harness.send_request("jabar/references", changed);
    assert_eq!(harness.expect_err(id).code, lsp_server::ErrorCode::ContentModified as i32);
    for limit in [0, 5001] {
        let mut invalid = params.clone();
        invalid["limit"] = json!(limit);
        let id = harness.send_request("jabar/references", invalid);
        assert_eq!(harness.expect_err(id).code, lsp_server::ErrorCode::InvalidParams as i32);
    }
    let id = harness.send_request("jabar/loadIndex", json!({"path":dir}));
    harness.expect_ok(id);
    let id = harness.send_request("jabar/references", params);
    assert_eq!(harness.expect_err(id).code, lsp_server::ErrorCode::ContentModified as i32);
    harness.shutdown();
}

#[test]
fn colocated_class_and_constructor_resolve_to_the_class_and_unrelated_collisions_are_ambiguous() {
    const PAY: &str = "semanticdb maven . . com/acme/pay/";
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".jabar/index");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(temp.path().join("src")).unwrap();
    std::fs::write(temp.path().join("src/Pay.java"), "class PaymentService {\n  int amount;\n}\n")
        .unwrap();
    let class = format!("{PAY}PaymentService#");
    let ctor = format!("{PAY}PaymentService#`<init>`().");
    let field = format!("{PAY}PaymentService#amount.");
    let accessor = format!("{PAY}PaymentService#amount().");
    let mut doc = scip::types::Document::new();
    doc.relative_path = "src/Pay.java".to_owned();
    doc.language = "java".to_owned();
    // The constructor is listed first, which used to decide the answer.
    for (symbol, range) in
        [(&ctor, [0, 6, 20]), (&class, [0, 6, 20]), (&accessor, [1, 6, 12]), (&field, [1, 6, 12])]
    {
        let mut o = scip::types::Occurrence::new();
        o.symbol = symbol.clone();
        o.range = range.to_vec();
        o.symbol_roles = scip::types::SymbolRole::Definition as i32;
        doc.occurrences.push(o);
        let mut info = scip::types::SymbolInformation::new();
        info.symbol = symbol.clone();
        info.display_name =
            if symbol.contains("amount") { "amount" } else { "PaymentService" }.into();
        doc.symbols.push(info);
    }
    let mut shard = scip::types::Index::new();
    shard.documents.push(doc);
    std::fs::write(dir.join("pay.scip"), shard.write_to_bytes().unwrap()).unwrap();

    let root = lsp_types::Url::from_directory_path(temp.path()).unwrap();
    let mut harness = Harness::start(Some(root.as_str()), default_client());
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.status()["indexLoaded"] != true {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let uri = root.join("src/Pay.java").unwrap();
    let at = |line: u32, character: u32| {
        json!({
            "operation": "definition",
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character},
        })
    };
    // Standard definition at the class name lands on the class, and the
    // extended answer is not flagged ambiguous.
    let id = harness.send_request("textDocument/definition", at(0, 8));
    let standard = harness.expect_ok(id);
    assert_eq!(standard["range"]["start"]["line"], 0, "{standard}");
    let id = harness.send_request("jabar/query", at(0, 8));
    let extended = harness.expect_ok(id);
    assert_ne!(extended["status"], "ambiguous", "{extended}");

    // A field and its accessor share one range: nothing is picked.
    let id = harness.send_request("jabar/query", at(1, 8));
    let ambiguous = harness.expect_ok(id);
    assert_eq!(ambiguous["status"], "ambiguous", "{ambiguous}");
    assert!(ambiguous["symbol"].is_null());
    assert_eq!(ambiguous["candidates"].as_array().unwrap().len(), 2);
    assert!(ambiguous["warnings"][0].as_str().unwrap().contains("Multiple symbols"));
    for operation in ["hover", "references", "implementation"] {
        let mut params = at(1, 8);
        params["operation"] = json!(operation);
        params["context"] = json!({"includeDeclaration": true});
        let id = harness.send_request("jabar/query", params);
        let answer = harness.expect_ok(id);
        assert_eq!(answer["status"], "ambiguous", "{operation}: {answer}");
        assert_eq!(answer["results"].as_array().map(Vec::len), Some(0));
    }
    harness.shutdown();
}

/// Scenario fixtures for source provenance. Everything is synthetic: one
/// service class, one consumer, and a shard built from the first version of
/// the service's source.
mod provenance {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::path::Path;

    const SERVICE: &str = "src/PaymentService.java";
    const CLASS: &str = "semanticdb maven . . com/acme/pay/PaymentService#";
    /// What the compiler read.
    const V1: &str = "class PaymentService {\n}\n";
    /// The same class after a edit that moves it down two lines.
    const V2: &str = "// header\n\nclass PaymentService {\n}\n";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sha(text: &str) -> String {
        hex(&Sha256::digest(text.as_bytes()))
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new(source: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".jabar/index")).unwrap();
            std::fs::create_dir_all(dir.path().join("src")).unwrap();
            std::fs::write(dir.path().join(SERVICE), source).unwrap();
            Self { dir }
        }

        fn root(&self) -> lsp_types::Url {
            lsp_types::Url::from_directory_path(self.dir.path()).unwrap()
        }

        fn index(&self) -> std::path::PathBuf {
            self.dir.path().join(".jabar/index")
        }

        /// Writes a shard declaring the class at `line`.
        fn shard(&self, name: &str, line: i32) -> std::path::PathBuf {
            let mut occurrence = scip::types::Occurrence::new();
            occurrence.symbol = CLASS.to_owned();
            occurrence.range = vec![line, 6, 20];
            occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
            let mut info = scip::types::SymbolInformation::new();
            info.symbol = CLASS.to_owned();
            info.display_name = "PaymentService".to_owned();
            info.kind = scip::types::symbol_information::Kind::Class.into();
            let mut document = scip::types::Document::new();
            document.language = "java".to_owned();
            document.relative_path = SERVICE.to_owned();
            document.occurrences.push(occurrence);
            document.symbols.push(info);
            let mut shard = scip::types::Index::new();
            shard.documents.push(document);
            let path = self.index().join(name);
            std::fs::write(&path, shard.write_to_bytes().unwrap()).unwrap();
            path
        }

        /// Writes the manifest beside `shard`, recording that the compiler read
        /// `compiled_source`.
        fn manifest(&self, shard: &Path, compiled_source: &str) {
            let manifest = json!({
                "schemaVersion": 1,
                "shardIdentity": { "algorithm": "sha256", "digest": hex(&Sha256::digest(std::fs::read(shard).unwrap())) },
                "target": "//pay:service",
                "configurationId": "cfg",
                "indexer": "scip-java",
                "documents": [{
                    "path": SERVICE,
                    "algorithm": "sha256",
                    "compilerInputDigest": sha(compiled_source),
                    "origin": "compiler_action_input",
                }],
            });
            let mut name = shard.as_os_str().to_owned();
            name.push("-inputs.json");
            std::fs::write(name, serde_json::to_vec(&manifest).unwrap()).unwrap();
        }

        fn start(&self) -> Harness {
            let mut harness = Harness::start(Some(self.root().as_str()), default_client());
            let deadline = Instant::now() + Duration::from_secs(10);
            // The source index can publish before compiler manifests are loaded.
            while !matches!(harness.status()["indexBackend"].as_str(), Some("memory" | "sqlite")) {
                assert!(Instant::now() < deadline, "compiler index did not load");
                thread::sleep(Duration::from_millis(10));
            }
            harness
        }

        fn query(&self, harness: &mut Harness, line: u32, extra: Value) -> Value {
            self.query_at(harness, line, 8, extra)
        }

        fn query_at(
            &self,
            harness: &mut Harness,
            line: u32,
            character: u32,
            extra: Value,
        ) -> Value {
            let mut params = json!({
                "operation": "definition",
                "textDocument": { "uri": self.root().join(SERVICE).unwrap() },
                "position": { "line": line, "character": character },
            });
            for (key, value) in extra.as_object().unwrap() {
                params[key] = value.clone();
            }
            let id = harness.send_request("jabar/query", params);
            harness.expect_ok(id)
        }
    }

    /// Bytes unchanged in length and mtime, so metadata cannot show the edit.
    fn rewrite_preserving_metadata(path: &Path, text: &str) {
        let before = std::fs::metadata(path).unwrap();
        assert_eq!(before.len() as usize, text.len());
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        std::io::Write::write_all(&mut &file, text.as_bytes()).unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
    }

    fn set_mtime(path: &Path, offset_secs: i64) {
        let now = std::time::SystemTime::now();
        let time = if offset_secs >= 0 {
            now + Duration::from_secs(offset_secs as u64)
        } else {
            now - Duration::from_secs((-offset_secs) as u64)
        };
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    fn assert_unverified(answer: &Value) {
        assert_ne!(answer["freshness"], "current", "{answer}");
        assert_eq!(answer["provenance"]["compilerInputVerified"], false, "{answer}");
    }

    fn assert_strict_fails(answer: &Value) {
        assert_eq!(answer["status"], "requirements_unsatisfied", "{answer}");
        assert_eq!(answer["results"], json!([]));
    }

    #[test]
    fn hover_judges_the_file_the_tooltip_came_from_not_only_the_cursor_file() {
        // Finding 3: the signature and docs shown for a symbol live in its
        // definition file. A stale definition file must not pass strict mode
        // because the cursor file is fine.
        const CALLER: &str = "src/Caller.java";
        let fixture = Fixture::new(V1);
        std::fs::write(
            fixture.dir.path().join(CALLER),
            "class Caller { PaymentService service; }\n",
        )
        .unwrap();
        let mut definition = scip::types::Occurrence::new();
        definition.symbol = CLASS.to_owned();
        definition.range = vec![0, 6, 20];
        definition.symbol_roles = scip::types::SymbolRole::Definition as i32;
        let mut info = scip::types::SymbolInformation::new();
        info.symbol = CLASS.to_owned();
        info.display_name = "PaymentService".to_owned();
        info.kind = scip::types::symbol_information::Kind::Class.into();
        info.documentation.push("Charges the customer card.".to_owned());
        let mut service = scip::types::Document::new();
        service.language = "java".to_owned();
        service.relative_path = SERVICE.to_owned();
        service.occurrences.push(definition);
        service.symbols.push(info);
        let mut reference = scip::types::Occurrence::new();
        reference.symbol = CLASS.to_owned();
        reference.range = vec![0, 15, 29];
        let mut caller = scip::types::Document::new();
        caller.language = "java".to_owned();
        caller.relative_path = CALLER.to_owned();
        caller.occurrences.push(reference);
        let mut shard = scip::types::Index::new();
        shard.documents.push(service);
        shard.documents.push(caller);
        std::fs::write(fixture.index().join("pay.scip"), shard.write_to_bytes().unwrap()).unwrap();

        let mut harness = fixture.start();
        let hover = |harness: &mut Harness, extra: Value| {
            let mut params = json!({
                "operation": "hover",
                "textDocument": { "uri": fixture.root().join(CALLER).unwrap() },
                "position": { "line": 0, "character": 20 },
            });
            for (key, value) in extra.as_object().unwrap() {
                params[key] = value.clone();
            }
            let id = harness.send_request("jabar/query", params);
            harness.expect_ok(id)
        };
        let before = hover(&mut harness, json!({}));
        assert!(before["results"].to_string().contains("Charges the customer card"), "{before}");

        // Only the definition's file changes; the cursor file is untouched.
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let after = hover(&mut harness, json!({}));
        assert!(!after.to_string().contains("Charges the customer card"), "{after}");
        assert_eq!(after["status"], "stale", "{after}");
        for flag in ["requireFresh", "requireCompiler"] {
            let strict = hover(&mut harness, json!({ flag: true }));
            assert_ne!(strict["status"], "resolved", "{strict}");
            assert_eq!(strict["results"], json!([]), "{strict}");
            assert!(!strict.to_string().contains("Charges the customer card"), "{strict}");
        }
        harness.shutdown();
    }

    fn symbol_search(_fixture: &Fixture, harness: &mut Harness, extra: Value) -> Value {
        let mut params = json!({ "operation": "symbol", "query": "NoSuchSymbol" });
        for (key, value) in extra.as_object().unwrap() {
            params[key] = value.clone();
        }
        let id = harness.send_request("jabar/query", params);
        harness.expect_ok(id)
    }

    #[test]
    fn an_empty_answer_is_verified_only_when_every_shard_has_an_accepted_manifest() {
        // Finding 4: "nothing found" used to satisfy --require-compiler in a
        // workspace with no manifests at all.
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        let mut harness = fixture.start();
        let empty = symbol_search(&fixture, &mut harness, json!({}));
        assert_eq!(empty["results"], json!([]), "{empty}");
        assert_eq!(empty["provenance"]["compilerInputVerified"], false, "{empty}");
        for flag in ["requireFresh", "requireCompiler"] {
            let strict = symbol_search(&fixture, &mut harness, json!({ flag: true }));
            assert_strict_fails(&strict);
        }
        // A positional query with no symbol under the cursor is Unresolved, not
        // compiler-indexed, so requireCompiler fails closed. Intended.
        let positional = fixture.query_at(&mut harness, 1, 0, json!({ "requireCompiler": true }));
        assert_strict_fails(&positional);
        harness.shutdown();

        fixture.manifest(&shard, V1);
        let mut harness = fixture.start();
        let ok = symbol_search(&fixture, &mut harness, json!({ "requireCompiler": true }));
        assert_ne!(ok["status"], "requirements_unsatisfied", "{ok}");
        assert_eq!(ok["provenance"]["compilerInputVerified"], true, "{ok}");
        // Verified manifests prove nothing about the workspace being unedited,
        // so freshness is still not claimed.
        let fresh = symbol_search(&fixture, &mut harness, json!({ "requireFresh": true }));
        assert_strict_fails(&fresh);
        harness.shutdown();
    }

    #[test]
    fn a_manifest_written_after_the_shard_is_used_after_a_restart() {
        // Finding 5, end to end: the first run cached "no manifest".
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        let mut harness = fixture.start();
        assert_eq!(
            harness.status()["compilerInputManifests"],
            json!({"accepted": 0, "rejected": 0})
        );
        harness.shutdown();
        fixture.manifest(&shard, V1);
        let mut harness = fixture.start();
        assert_eq!(
            harness.status()["compilerInputManifests"],
            json!({"accepted": 1, "rejected": 0})
        );
        harness.shutdown();
    }

    #[test]
    fn a_edit_before_first_observation_with_no_fingerprint_is_not_presented_as_verified() {
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        // The compiler read V1. The file is edited afterwards, and only then
        // does the server make its first observation of it.
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        set_mtime(&shard, -60);
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_unverified(&answer);
        // The observation matches the edited file, so it cannot call the
        // coordinate stale; it must say it cannot vouch for it either.
        assert_ne!(answer["status"], "stale", "{answer}");
        assert!(
            answer["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| { w.as_str().unwrap().contains("unverified") }),
            "{answer}"
        );
        for flag in ["requireFresh", "requireCompiler"] {
            assert_strict_fails(&fixture.query(&mut harness, 0, json!({ flag: true })));
        }
        harness.shutdown();
    }

    #[test]
    fn a_edit_before_first_observation_is_detected_and_suppressed_where_the_compiler_recorded_its_input()
     {
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        fixture.manifest(&shard, V1);
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(answer["status"], "stale", "{answer}");
        assert_eq!(answer["freshness"], "stale", "{answer}");
        assert_eq!(answer["results"], json!([]));
        assert!(
            answer["warnings"].as_array().unwrap().iter().any(|w| w
                .as_str()
                .unwrap()
                .contains("Source content differs from the compiler input")),
            "{answer}"
        );
        let status = harness.status();
        assert_eq!(status["compilerInputManifests"], json!({"accepted": 1, "rejected": 0}));
        for flag in ["requireFresh", "requireCompiler"] {
            let strict = fixture.query(&mut harness, 0, json!({ flag: true }));
            assert_ne!(strict["status"], "resolved", "{strict}");
            assert_eq!(strict["results"], json!([]));
        }
        harness.shutdown();
    }

    #[test]
    fn matching_compiler_input_is_verified_and_satisfies_strict_queries() {
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        fixture.manifest(&shard, V1);
        let mut harness = fixture.start();
        let answer = fixture.query(
            &mut harness,
            0,
            json!({ "requireFresh": true, "requireCompiler": true }),
        );
        assert_eq!(answer["status"], "resolved", "{answer}");
        assert_eq!(answer["freshness"], "current", "{answer}");
        assert_eq!(answer["provenance"]["compilerInputVerified"], true);
        assert_eq!(answer["provenance"]["files"]["compilerInputVerified"], 1);
        assert_eq!(answer["results"].as_array().unwrap().len(), 1);
        harness.shutdown();
    }

    #[test]
    fn b_an_edit_after_observation_is_suppressed() {
        let fixture = Fixture::new(V1);
        fixture.shard("pay.scip", 0);
        let mut harness = fixture.start();
        let before = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(before["status"], "resolved", "{before}");
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let after = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(after["status"], "stale", "{after}");
        assert_eq!(after["results"], json!([]));
        harness.shutdown();
    }

    #[test]
    fn c_the_observation_survives_a_restart_after_an_edit() {
        let fixture = Fixture::new(V1);
        fixture.shard("pay.scip", 0);
        let mut first = fixture.start();
        assert_eq!(fixture.query(&mut first, 0, json!({}))["status"], "resolved");
        first.shutdown();
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let mut second = fixture.start();
        let answer = fixture.query(&mut second, 0, json!({}));
        assert_eq!(answer["status"], "stale", "{answer}");
        assert_eq!(answer["results"], json!([]));
        second.shutdown();
    }

    #[test]
    fn d_the_manifest_matches_what_was_compiled_not_what_the_workspace_became() {
        // The compiler read V2 (the edit landed before the action ran), and the
        // workspace holds V2: verified, even though a first observation of V2
        // would be indistinguishable from an unedited file.
        let fixture = Fixture::new(V2);
        let shard = fixture.shard("pay.scip", 2);
        fixture.manifest(&shard, V2);
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 2, json!({}));
        assert_eq!(answer["status"], "resolved", "{answer}");
        assert_eq!(answer["provenance"]["compilerInputVerified"], true, "{answer}");
        harness.shutdown();

        // The compiler read V1 while the workspace moved on to V2 mid-index:
        // the manifest, not the observation, identifies the change.
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        fixture.manifest(&shard, V1);
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(answer["status"], "stale", "{answer}");
        harness.shutdown();
    }

    #[test]
    fn e_regenerating_the_shard_restores_verified_freshness_at_the_new_coordinates() {
        let fixture = Fixture::new(V1);
        let shard = fixture.shard("pay.scip", 0);
        fixture.manifest(&shard, V1);
        std::fs::write(fixture.dir.path().join(SERVICE), V2).unwrap();
        let mut harness = fixture.start();
        assert_eq!(fixture.query(&mut harness, 0, json!({}))["status"], "stale");
        // Re-index against V2: new coordinates, new shard bytes, new manifest.
        let shard = fixture.shard("pay.scip", 2);
        fixture.manifest(&shard, V2);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let answer = fixture.query(&mut harness, 2, json!({}));
            if answer["status"] == "resolved" && answer["freshness"] == "current" {
                assert_eq!(answer["provenance"]["compilerInputVerified"], true, "{answer}");
                break;
            }
            assert!(Instant::now() < deadline, "freshness was not restored: {answer}");
            thread::sleep(Duration::from_millis(50));
        }
        harness.shutdown();
    }

    #[test]
    fn g_a_shard_without_a_manifest_is_usable_but_explicitly_unverified() {
        let fixture = Fixture::new(V1);
        fixture.shard("external.scip", 0);
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(answer["status"], "resolved", "{answer}");
        assert_eq!(answer["results"].as_array().unwrap().len(), 1);
        assert_unverified(&answer);
        assert!(
            answer["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| { w.as_str().unwrap().contains("provenance is unverified") }),
            "{answer}"
        );
        assert_strict_fails(&fixture.query(&mut harness, 0, json!({ "requireCompiler": true })));
        harness.shutdown();
    }

    #[test]
    fn h_shards_that_disagree_about_a_file_are_a_conflict_and_never_current() {
        let fixture = Fixture::new(V1);
        let first = fixture.shard("a.scip", 0);
        let second = fixture.shard("b.scip", 0);
        fixture.manifest(&first, V1);
        fixture.manifest(&second, V2);
        let mut harness = fixture.start();
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_unverified(&answer);
        assert_ne!(answer["freshness"], "current");
        assert_strict_fails(&fixture.query(
            &mut harness,
            0,
            json!({ "requireFresh": true, "requireCompiler": true }),
        ));
        harness.shutdown();
    }

    #[test]
    fn f_a_content_change_that_preserves_size_and_mtime_is_detected() {
        // One byte differs, the length and mtime do not.
        let a = "class PaymentService {\n}\n";
        let b = "class PaymentServicf {\n}\n";
        let fixture = Fixture::new(a);
        let shard = fixture.shard("pay.scip", 0);
        fixture.manifest(&shard, a);
        let mut harness = fixture.start();
        assert_eq!(fixture.query(&mut harness, 0, json!({}))["status"], "resolved");
        rewrite_preserving_metadata(&fixture.dir.path().join(SERVICE), b);
        let answer = fixture.query(&mut harness, 0, json!({}));
        assert_eq!(answer["status"], "stale", "{answer}");
        harness.shutdown();
    }
}

#[cfg(unix)]
#[test]
fn native_symbols_preserve_workspace_alias_but_reject_links_inside_the_cache() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let alias = temp.path().join("alias");
    std::fs::create_dir_all(real.join("workspace")).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let root = alias.join("workspace");
    std::fs::write(root.join("Foo.java"), "class Foo {}").unwrap();
    let uri = lsp_types::Url::from_directory_path(&root).unwrap();
    let mut harness = Harness::start_with_options(
        Some(uri.as_str()),
        default_client(),
        json!({"index":{"mode":"hybrid"}}),
    );
    let id = harness.send_request("workspace/symbol", json!({"query":"Foo"}));
    let symbols = harness.expect_ok(id);
    assert_eq!(symbols[0]["location"]["uri"], uri.join("Foo.java").unwrap().as_str());

    // Redirecting a child to the exact same database must still fail.
    let cache = root.join(".jabar/index/native");
    let moved = root.join(".jabar/index/moved");
    std::fs::rename(&cache, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &cache).unwrap();
    let id = harness.send_request("workspace/symbol", json!({"query":"Foo"}));
    let error = harness.expect_err(id);
    assert!(error.message.contains("unsafe workspace path"), "{error:?}");
    harness.shutdown();
}
