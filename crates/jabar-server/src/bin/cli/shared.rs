//! Stdio adapter for clients such as Claude Code. Only the editor owns its
//! buffers. The daemon receives a snapshot for each read, never a shared
//! didChange stream or a client's shutdown.
use std::collections::HashSet;
use std::io;
use std::path::Path;

use anyhow::{Result, bail, ensure};
use jabar_server::capabilities::{negotiate_encoding, server_capabilities, workspace_root};
use jabar_server::documents::Documents;
use jabar_server::line_index::PositionEncoding;
use jabar_server::server::SharedQuery;
use jabar_server::uri;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use lsp_types::{InitializeParams, TextDocumentItem, Url};
use serde_json::{Value, json};

use super::{WAIT, discover, exchange, options, pipe_path, workspace_uri};

pub(super) fn forward(client: &Connection, params: Value) -> Result<Value> {
    client.sender.send(Request::new(1.into(), "jabar/shared".into(), params).into())?;
    loop {
        if let Message::Response(response) = client.receiver.recv()? {
            if response.error.as_ref().is_some_and(|e| e.message == WAIT) {
                bail!(WAIT);
            }
            return Ok(serde_json::to_value(response)?);
        }
    }
}

#[derive(Default)]
struct Buffers {
    documents: Documents,
    stale: HashSet<Url>,
}

impl Buffers {
    fn update(
        &mut self,
        note: Notification,
        encoding: PositionEncoding,
        root: &Path,
    ) -> Result<()> {
        match note.method.as_str() {
            "textDocument/didOpen" => {
                let doc =
                    serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(note.params)?
                        .text_document;
                if let Ok(path) = uri::vfs_path(&doc.uri) {
                    if !path.as_real().is_some_and(|p| {
                        Path::new(p.as_str())
                            .strip_prefix(root)
                            .ok()
                            .and_then(|p| paths::workspace::source(root, p.to_str()?))
                            .is_some_and(|text| text == doc.text)
                    }) {
                        self.stale.insert(doc.uri);
                    } else {
                        self.stale.remove(&doc.uri);
                    }
                    self.documents.open(path, doc.version, doc.text);
                }
            }
            "textDocument/didChange" => {
                let change: lsp_types::DidChangeTextDocumentParams =
                    serde_json::from_value(note.params)?;
                let doc = change.text_document;
                if let Ok(path) = uri::vfs_path(&doc.uri)
                    && self
                        .documents
                        .apply_changes(&path, doc.version, &change.content_changes, encoding)
                        .is_some()
                {
                    self.stale.insert(doc.uri);
                }
            }
            "textDocument/didClose" => {
                let doc =
                    serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(note.params)?
                        .text_document;
                if let Ok(path) = uri::vfs_path(&doc.uri) {
                    self.documents.close(&path);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn query(
        &self,
        request: Request,
        encoding: PositionEncoding,
        root: &Path,
        opts: &Value,
    ) -> Result<Response> {
        let open = self
            .documents
            .iter()
            .filter_map(|(path, doc)| {
                Some(TextDocumentItem {
                    uri: uri::to_uri(path).ok()?,
                    language_id: "java".into(),
                    version: doc.version,
                    text: doc.text.clone(),
                })
            })
            .collect();
        let id = request.id.clone();
        let data = serde_json::to_value(SharedQuery {
            request,
            open,
            stale: self.stale.iter().cloned().collect(),
            utf8: encoding == PositionEncoding::Utf8,
        })?;
        let mut reply: Response =
            serde_json::from_value(exchange(root, &pipe_path(root)?, &data, Some(opts))?)?;
        // The LSP response decoder represents a JSON null as None. An
        // empty successful result must still carry the JSON-RPC result key.
        if reply.error.is_none() && reply.result.is_none() {
            reply.result = Some(Value::Null);
        }
        reply.id = id;
        Ok(reply)
    }
}

pub fn run() -> Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let Some(Message::Request(init)) = Message::read(&mut input)? else {
        bail!("expected initialize")
    };
    ensure!(init.method == "initialize", "expected initialize");
    let params: InitializeParams = serde_json::from_value(init.params)?;
    let encoding = negotiate_encoding(&params.capabilities);
    let base = workspace_root(&params)
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or(std::env::current_dir()?);
    let root = discover(&base.canonicalize()?);
    let opts = match params.initialization_options {
        Some(value) if value != json!({}) => value,
        _ => options(None)?,
    };
    let result = json!({"capabilities":server_capabilities(encoding),"serverInfo":{"name":"jabar","version":env!("CARGO_PKG_VERSION")}});
    Message::Response(Response::new_ok(init.id, result)).write(&mut output)?;
    let mut buffers = Buffers::default();
    let mut shutdown = false;
    while let Some(mut message) = Message::read(&mut input)? {
        let params = match &mut message {
            Message::Request(req) => &mut req.params,
            Message::Notification(note) => &mut note.params,
            Message::Response(_) => continue,
        };
        for key in ["/textDocument/uri", "/item/uri"] {
            if let Some(value) = params.pointer_mut(key)
                && let Some(uri) = value.as_str().and_then(|s| Url::parse(s).ok())
            {
                *value = json!(workspace_uri(&root, uri));
            }
        }
        match message {
            Message::Request(req) => {
                let id = req.id.clone();
                let reply = if shutdown {
                    Response::new_err(
                        id,
                        ErrorCode::InvalidRequest as i32,
                        "server is shutting down".into(),
                    )
                } else if req.method == "shutdown" {
                    shutdown = true;
                    Response::new_ok(id, ())
                } else {
                    buffers.query(req, encoding, &root, &opts).unwrap_or_else(|err| {
                        Response::new_err(id, ErrorCode::RequestFailed as i32, format!("{err:#}"))
                    })
                };
                Message::Response(reply).write(&mut output)?;
            }
            Message::Notification(note) if note.method == "exit" => break,
            Message::Notification(note) if !shutdown => {
                if let Err(err) = buffers.update(note, encoding, &root) {
                    eprintln!("invalid notification: {err}");
                }
            }
            _ => {}
        }
    }
    Ok(())
}
