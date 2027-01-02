//! Server state and the main loop.
//!
//! One thread owns protocol state. Index reconciliation and cache writes run on
//! workers and send completed results back to that thread.
//!
//! What the loop guarantees now is the part that is painful to retrofit: every
//! request gets exactly one response, unknown methods are refused rather than
//! ignored, and a handler that panics does not take the session down.

mod daemon;
pub use daemon::{Daemon, DaemonRoute};
mod extended;
mod symbols;
use std::hash::{BuildHasher as _, Hash as _, Hasher as _, RandomState};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use build_model::{AspectConfig, AspectRunner, BazelCli};
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::Notification as _;
use lsp_types::request::Request as _;
use paths::{AbsPath, AbsPathBuf};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use telemetry::Telemetry;
use vfs::{Vfs, VfsPath};

use crate::capabilities::{negotiate_encoding, server_capabilities, workspace_root};
use crate::config::{Config, Mode};
use crate::documents::Documents;
use crate::freshness::Observations;
use crate::handlers;
pub use crate::index_cache::cached_navigation_options;
use crate::index_cache::{self, CacheKey};
use crate::line_index::PositionEncoding;
use crate::source::SourceIndex;
use crate::uri;
use overlay::Overlay;
use symbol_index::{ShardMetadata, SymbolIndex};
use watcher::{Change, FileWatcher};

/// Custom request: what the server currently believes about itself.
///
/// Not part of LSP. It exists because "is the language server working" is
/// otherwise unanswerable from outside, and for an agent client a server that is
/// quietly answering nothing looks exactly like a codebase with nothing in it.
pub const STATUS_REQUEST: &str = "jabar/status";

/// Custom request: like `textDocument/references`, but reports the true total.
///
/// LSP's own `references` returns a bare array, so a client receiving 200 of
/// 1,683 cannot tell it was truncated — on Gerrit, asking for references to
/// `Project` withholds 1,483 silently. An agent reads that as "this class has
/// 200 references" and acts on it.
///
/// The standard method stays conformant for clients that only speak LSP; this
/// one carries the count so a client that knows to ask gets the truth.
pub const REFERENCES_REQUEST: &str = "jabar/references";

/// Custom request: load SCIP shards from a directory into the global index.
///
/// Temporary. jabar will run the aspect itself once M4 lands; until then this
/// is how an index gets in.
pub const LOAD_INDEX_REQUEST: &str = "jabar/loadIndex";

fn is_index_query(method: &str) -> bool {
    matches!(
        method,
        "workspace/symbol"
            | "textDocument/documentSymbol"
            | "textDocument/definition"
            | "textDocument/references"
            | "jabar/references"
            | "jabar/query"
            | "jabar/coverage"
            | "jabar/explain"
            | "jabar/reindex"
            | "jabar/symbols"
            | "jabar/incomingCalls"
            | "jabar/outgoingCalls"
            | "jabar/implementations"
            | "textDocument/hover"
            | "textDocument/implementation"
            | "textDocument/prepareCallHierarchy"
            | "callHierarchy/incomingCalls"
            | "callHierarchy/outgoingCalls"
    )
}

pub const DAEMON_WAIT: &str = "jabar: waiting for initial index";

/// The shared stdio bridge owns its buffers. Each lookup is independent so
/// clients cannot see one another's edits, even after a daemon restart.
#[derive(Serialize, Deserialize)]
pub struct SharedQuery {
    pub request: Request,
    pub open: Vec<lsp_types::TextDocumentItem>,
    pub stale: Vec<lsp_types::Url>,
    pub utf8: bool,
}

/// Performs the `initialize` handshake and runs until the client disconnects.
pub fn run_server(connection: Connection) -> anyhow::Result<()> {
    let (id, params) = connection.initialize_start().context("initialize handshake failed")?;
    let init_timer = crate::bench::start();
    let params: lsp_types::InitializeParams =
        serde_json::from_value(params).context("client sent malformed InitializeParams")?;

    let encoding = negotiate_encoding(&params.capabilities);
    // Only send progress to a client that asked for it; an unsolicited
    // `$/progress` is noise at best and a protocol error at worst.
    let supports_progress =
        params.capabilities.window.as_ref().and_then(|w| w.work_done_progress).unwrap_or(false);
    let root = workspace_root(&params)
        .as_ref()
        .and_then(|url| uri::vfs_path(url).ok())
        .and_then(|path| path.as_real().cloned());

    if let Some(client) = &params.client_info {
        tracing::info!(name = %client.name, version = ?client.version, "client connected");
    }
    tracing::info!(?encoding, root = ?root.as_ref().map(|r| r.as_str()), "initializing");

    let config = Config::from_initialization_options(params.initialization_options.as_ref());
    tracing::debug!(?config, "configuration");

    let result = lsp_types::InitializeResult {
        capabilities: server_capabilities(encoding),
        server_info: Some(lsp_types::ServerInfo {
            name: "jabar".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
    };
    connection
        .initialize_finish(id, serde_json::to_value(result)?)
        .context("initialize handshake failed")?;
    crate::bench::finish(
        "initialize.total",
        init_timer,
        crate::bench::Fields { outcome: Some("ok"), ..Default::default() },
    );

    let mut server = Server::new(connection.sender.clone(), encoding, root);
    server.supports_progress = supports_progress;
    server.apply_config(config);
    server.schedule_startup();
    server.run(connection.receiver, crossbeam_channel::never())
}

/// Runs the SCIP aspect, so a workspace with no index gets one.
///
/// Everything it needs beyond the workspace is discovered or configured;
/// missing pieces are reported rather than guessed, because a wrong `JAVA_HOME`
/// produces a confusing compiler error rather than an obvious one.
fn build_index(root: &AbsPath, config: &Config) -> Result<(), String> {
    let scip_java =
        config.resolve_scip_java().ok_or("`scip-java` is not on PATH; set `index.scipJava`")?;
    let java_home =
        crate::config::java_home().ok_or("JAVA_HOME is not set, and scip-java requires it")?;

    let runner = AspectRunner::new(
        root,
        config.bazel.as_deref().unwrap_or("bazel"),
        config.output_base.as_deref(),
    );
    let aspect = AspectConfig { targets: config.index.targets.clone(), scip_java, java_home };

    let started = std::time::Instant::now();
    let bench = crate::bench::start();
    let outcome = runner.run(&aspect).map_err(|err| err.to_string());
    crate::bench::finish(
        "index.build",
        bench,
        crate::bench::Fields {
            outcome: Some(if outcome.is_ok() { "ok" } else { "error" }),
            ..Default::default()
        },
    );
    outcome?;
    tracing::info!(elapsed = ?started.elapsed(), "indexed");
    Ok(())
}

/// Looks for SCIP shards under a workspace, returning the index it built.
///
/// The conventional home is `bazel-bin`, the convenience symlink Bazel writes at
/// the workspace root; shards land one per target beneath it.
///
/// A validated built-index snapshot is tried first. On a miss, reading every
/// shard is the only honest way to know the directory is usable; the resulting
/// index is handed to the server and cached asynchronously rather than rebuilt.
struct Discovered {
    dir: paths::Utf8PathBuf,
    index: SymbolIndex,
    shards: Vec<ShardMetadata>,
    provenance: Option<CacheKey>,
    cache: Option<CacheState>,
    cache_hit: bool,
    verified: bool,
}

#[derive(Clone)]
struct CacheState {
    root: PathBuf,
    dir: PathBuf,
    key: CacheKey,
    shards: Vec<ShardMetadata>,
}

enum CompilerGeneration {
    Memory(Box<SymbolIndex>, Vec<ShardMetadata>, Option<CacheKey>),
    Sqlite(Box<index_cache::DefinitionHit>),
}

struct RefreshResult {
    observations: Option<Observations>,
    revision: u64,
    result: std::io::Result<RefreshWork>,
}

enum RefreshWork {
    Sqlite(Box<index_cache::DefinitionHit>),
    Unchanged {
        provenance: Option<CacheKey>,
    },
    Loaded {
        index: Box<SymbolIndex>,
        shards: Vec<ShardMetadata>,
        dir: PathBuf,
        provenance: Option<CacheKey>,
    },
    Empty {
        shards: Vec<ShardMetadata>,
        provenance: Option<CacheKey>,
    },
}

struct ExplicitLoadResult {
    request_id: RequestId,
    revision: u64,
    result: Result<ExplicitGeneration, RequestError>,
}

struct StartupResult {
    coverage: Option<build_model::BuildCoverage>,
    observations: Observations,
    revision: u64,
    outcome: StartupOutcome,
}

struct DefinitionWriteResult {
    ticket: u64,
    hit: Option<index_cache::DefinitionHit>,
}

fn startup_watch_dir(discovered: &Discovered) -> Option<&str> {
    // Cache-managed Bazel generations use bounded periodic reconciliation.
    // Recursively watching bazel-bin would walk millions of unrelated outputs.
    discovered.cache.is_none().then_some(discovered.dir.as_str())
}

enum StartupOutcome {
    Sqlite { hit: Box<index_cache::DefinitionHit>, watcher: Result<FileWatcher, String> },
    Loaded { discovered: Box<Discovered>, watcher: Result<FileWatcher, String> },
    Native(Box<SourceIndex>),
    NoIndex,
    Failed(String),
}

struct PendingExplicitLoad {
    request_id: RequestId,
    started: Instant,
}

struct ExplicitGeneration {
    observations: Observations,
    path: paths::Utf8PathBuf,
    index: Box<SymbolIndex>,
    shards: Vec<ShardMetadata>,
    provenance: Option<CacheKey>,
    watcher: Result<FileWatcher, String>,
}

struct CacheWriteJob {
    cache: CacheState,
    index: Arc<SymbolIndex>,
    epoch: Arc<AtomicU64>,
    ticket: u64,
    queued: Option<Instant>,
}

impl CacheWriteJob {
    fn run(self) {
        self.finish_queue("started");
        let timer = crate::bench::start();
        let stored = index_cache::store(
            &self.cache.root,
            &self.cache.dir,
            &self.cache.key,
            &self.cache.shards,
            &self.index,
            || self.epoch.load(Ordering::SeqCst) == self.ticket,
        );
        crate::bench::finish(
            "cache.write",
            timer,
            crate::bench::Fields {
                generation: Some(self.ticket),
                shards: Some(self.cache.shards.len()),
                definitions: Some(self.index.definition_count()),
                outcome: Some(if stored.is_ok() {
                    "ok"
                } else if !self.is_current() {
                    "superseded"
                } else {
                    "error"
                }),
                ..Default::default()
            },
        );
        match stored {
            Ok(()) => tracing::info!("built index cache published"),
            Err(err) if !self.is_current() => {
                tracing::debug!(%err, "superseded index cache write stopped")
            }
            Err(err) => tracing::warn!(%err, "could not publish index cache"),
        }
    }

    fn is_current(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) == self.ticket
    }

    fn finish_queue(&self, outcome: &'static str) {
        crate::bench::finish(
            "cache.queue",
            self.queued,
            crate::bench::Fields {
                generation: Some(self.ticket),
                shards: Some(self.cache.shards.len()),
                definitions: Some(self.index.definition_count()),
                outcome: Some(outcome),
                ..Default::default()
            },
        );
    }

    fn supersede(self, outcome: &'static str) -> Arc<SymbolIndex> {
        self.finish_queue(outcome);
        self.index
    }
}

struct RetiredIndex {
    index: Arc<SymbolIndex>,
    queued: Option<Instant>,
}

/// Sends `value`, replacing the one queued value when the consumer is busy.
fn send_latest<T>(
    sender: &Sender<T>,
    receiver: &Receiver<T>,
    mut value: T,
    mut supersede: impl FnMut(T),
) -> Result<(), T> {
    loop {
        match sender.try_send(value) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(returned)) => return Err(returned),
            Err(TrySendError::Full(returned)) => {
                value = returned;
                match receiver.try_recv() {
                    Ok(old) => supersede(old),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => return Err(value),
                }
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum RefreshIntent {
    /// The current generation is complete; only normal cache reconciliation is needed.
    Idle,
    /// Validation failed or watcher events may have been lost. Retry safely.
    Retry,
    /// Git confirmed that sources moved. Wait for evidence of a new index build.
    AwaitingBuild,
}

fn provenance_is_current(provenance: Option<&CacheKey>, root: Option<&Path>, dir: &Path) -> bool {
    match (provenance, root) {
        (Some(key), Some(root)) => key.still_current(root, dir),
        _ => true,
    }
}

fn load_validated_generation(
    dir: &Path,
    provenance: Option<&CacheKey>,
    root: Option<&Path>,
) -> std::io::Result<symbol_index::ValidatedIndex> {
    if !provenance_is_current(provenance, root, dir) {
        return Err(std::io::Error::other("workspace moved before index reload"));
    }
    let loaded = SymbolIndex::load_validated(dir)?;
    if !provenance_is_current(provenance, root, dir) {
        return Err(std::io::Error::other("workspace moved during index reload"));
    }
    Ok(loaded)
}

fn load_validated_generation_from(
    dir: &Path,
    shards: Vec<ShardMetadata>,
    provenance: Option<&CacheKey>,
    root: Option<&Path>,
) -> std::io::Result<symbol_index::ValidatedIndex> {
    if !provenance_is_current(provenance, root, dir) {
        return Err(std::io::Error::other("workspace moved before index reload"));
    }
    let loaded = SymbolIndex::load_validated_shards(dir, shards)?;
    if !provenance_is_current(provenance, root, dir) {
        return Err(std::io::Error::other("workspace moved during index reload"));
    }
    Ok(loaded)
}

fn discover_index(root: &AbsPath, config: &Config) -> Option<Discovered> {
    discover_at(root, config, bazel_index_dir(root, config))
}

fn discover_at(
    root: &AbsPath,
    config: &Config,
    dir: Option<paths::Utf8PathBuf>,
) -> Option<Discovered> {
    if let Some(dir) = dir {
        let path = Path::new(dir.as_str());
        let key_timer = crate::bench::start();
        let key = CacheKey::new(Path::new(root.as_str()), path, config).ok();
        crate::bench::finish(
            "cache.key",
            key_timer,
            crate::bench::Fields {
                outcome: Some(if key.is_some() { "ok" } else { "error" }),
                ..Default::default()
            },
        );
        if let Some(key) = &key {
            let read_timer = crate::bench::start();
            let loaded = index_cache::load(Path::new(root.as_str()), key);
            crate::bench::finish(
                "cache.read",
                read_timer,
                crate::bench::Fields {
                    cache_hit: Some(matches!(&loaded, Ok(Some(hit)) if !hit.index.is_empty())),
                    definitions: match &loaded {
                        Ok(Some(hit)) => Some(hit.index.definition_count()),
                        _ => None,
                    },
                    references: match &loaded {
                        Ok(Some(hit)) => Some(hit.index.reference_count()),
                        _ => None,
                    },
                    reference_paths: match &loaded {
                        Ok(Some(hit)) => Some(hit.index.reference_path_count()),
                        _ => None,
                    },
                    occurrences: match &loaded {
                        Ok(Some(hit)) => Some(hit.index.occurrence_count()),
                        _ => None,
                    },
                    bytes: match &loaded {
                        Ok(Some(hit)) => Some(hit.bytes),
                        _ => None,
                    },
                    outcome: Some(match &loaded {
                        Ok(Some(_)) => "hit",
                        Ok(None) => "miss",
                        Err(_) => "error",
                    }),
                    ..Default::default()
                },
            );
            match loaded {
                Ok(Some(hit)) if !hit.index.is_empty() => {
                    return Some(Discovered {
                        dir: dir.clone(),
                        index: hit.index,
                        shards: hit.shards.clone(),
                        provenance: Some(key.clone()),
                        cache: Some(CacheState {
                            root: PathBuf::from(root.as_str()),
                            dir: path.to_path_buf(),
                            key: key.clone(),
                            shards: hit.shards,
                        }),
                        cache_hit: true,
                        verified: false,
                    });
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(%err, "index cache unreadable; loading shards"),
            }
        }
        let decode_timer = crate::bench::start();
        let generation =
            load_validated_generation(path, key.as_ref(), Some(Path::new(root.as_str())));
        crate::bench::finish(
            "shards.decode",
            decode_timer,
            match &generation {
                Ok(loaded) => crate::bench::Fields {
                    cache_hit: Some(false),
                    shards: Some(loaded.shards.len()),
                    definitions: Some(loaded.index.definition_count()),
                    references: Some(loaded.index.reference_count()),
                    reference_paths: Some(loaded.index.reference_path_count()),
                    occurrences: Some(loaded.index.occurrence_count()),
                    outcome: Some(if loaded.index.is_empty() { "empty" } else { "ok" }),
                    ..Default::default()
                },
                Err(_) => crate::bench::Fields { outcome: Some("error"), ..Default::default() },
            },
        );
        match generation {
            Ok(loaded) => {
                let index = loaded.index;
                if !index.is_empty() {
                    let cache = key.clone().map(|key| CacheState {
                        root: PathBuf::from(root.as_str()),
                        dir: path.to_path_buf(),
                        key,
                        shards: loaded.shards.clone(),
                    });
                    return Some(Discovered {
                        dir,
                        index,
                        shards: loaded.shards,
                        provenance: key,
                        cache,
                        cache_hit: false,
                        verified: true,
                    });
                }
            }
            Err(err) => tracing::debug!(%dir, %err, "could not load a complete shard generation"),
        }
    }
    let dir = root.join(".jabar/index");
    if dir.as_utf8_path().is_dir() {
        let path = Path::new(dir.as_str());
        let provenance = CacheKey::new(Path::new(root.as_str()), path, config).ok();
        match load_validated_generation(path, provenance.as_ref(), Some(Path::new(root.as_str()))) {
            Ok(loaded) if !loaded.index.is_empty() => {
                return Some(Discovered {
                    dir: dir.into_utf8_path_buf(),
                    index: loaded.index,
                    shards: loaded.shards,
                    provenance,
                    cache: None,
                    cache_hit: false,
                    verified: true,
                });
            }
            Ok(_) => tracing::debug!(%dir, "no shards here"),
            Err(err) => tracing::debug!(%dir, %err, "could not read"),
        }
    }
    None
}

/// Resolves and pins the Bazel output tree used by this configuration.
///
/// With an explicit output base, the workspace convenience symlink is shared
/// mutable state: any other Bazel invocation can repoint it. Querying the exact
/// configured invocation avoids loading another server's outputs. The default
/// path is canonicalized for the same reason, so later symlink changes cannot
/// redirect refreshes or the watcher after startup.
fn bazel_index_dir(root: &AbsPath, config: &Config) -> Option<paths::Utf8PathBuf> {
    let candidate = if config.output_base.is_some() {
        let bazel = BazelCli::new(root.to_path_buf())
            .with_program(config.bazel.clone().unwrap_or_else(|| "bazel".to_owned()))
            .with_output_base(config.output_base.clone());
        match bazel.bazel_bin() {
            Ok(path) => path,
            Err(err) => {
                tracing::debug!(%err, "could not resolve the configured bazel-bin");
                return None;
            }
        }
    } else {
        root.join("bazel-bin")
    };

    match std::fs::canonicalize(candidate.as_str()).and_then(|path| {
        paths::Utf8PathBuf::from_path_buf(path).map_err(|path| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, path.display().to_string())
        })
    }) {
        Ok(dir) if dir.is_dir() => Some(dir),
        Ok(_) => None,
        Err(err) => {
            tracing::debug!(path = %candidate, %err, "bazel output directory is unavailable");
            None
        }
    }
}

#[derive(Clone, Default)]
enum Startup {
    #[default]
    Unavailable,
    Loading,
    Ready,
    NoIndex,
    Failed(String),
    Superseded,
    Cancelled,
}

impl Startup {
    fn loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    fn status(&self) -> (&'static str, Option<String>) {
        let state = match self {
            Self::Unavailable => "unavailable",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::NoIndex => "no-index",
            Self::Failed(error) => return ("failed", Some(error.clone())),
            Self::Superseded => "superseded",
            Self::Cancelled => "cancelled",
        };
        (state, None)
    }
}

/// A query pins the published backends and readiness at admission. Cloning
/// shares the indexes. Writers and their channels stay on the owner thread.
#[derive(Clone, Default)]
struct Workspace {
    workspace_root: Option<AbsPathBuf>,
    /// What the client asked for at startup.
    config: Config,
    index: Option<Arc<SymbolIndex>>,
    /// Fresh per publication, so cursors expire across reloads and sessions.
    reference_cursor_keys: RandomState,
    /// Manifest for the complete generation backing `index`, independent of
    /// whether that generation is eligible for the persistent cache.
    index_shards: Option<Arc<Vec<ShardMetadata>>>,
    shards_verified: bool,
    refresh_running: bool,
    explicit_load_running: bool,
    startup: Startup,
    source: Option<SourceIndex>,
    observations: Arc<Observations>,
    coverage: Option<Arc<build_model::BuildCoverage>>,
    external_stale: Arc<Mutex<FxHashSet<String>>>,
    sqlite: Option<Arc<index_cache::DefinitionHit>>,
    telemetry: Arc<Telemetry>,
}

impl Workspace {
    fn index_loading(&self) -> bool {
        self.startup.loading() || self.refresh_running || self.explicit_load_running
    }

    fn has_compiler(&self) -> bool {
        self.index.is_some() || self.sqlite.is_some()
    }

    fn has_index(&self) -> bool {
        self.has_compiler() || self.source.is_some()
    }

    fn waits_for_startup(&self, request: &Request) -> bool {
        if !self.startup.loading() || self.has_compiler() || !is_index_query(&request.method) {
            return false;
        }
        // Keep compiler-only requests parked until their backend is known.
        if request.params["requireCompiler"] == true || request.params["requireSemantic"] == true {
            return true;
        }
        match request.method.as_str() {
            "textDocument/documentSymbol" => !self.direct_outline(),
            "workspace/symbol" | "jabar/symbols" => self.source.is_none(),
            "jabar/query" | "jabar/explain" => match request.params["operation"].as_str() {
                Some("outline") => !self.direct_outline(),
                Some("symbol") => self.source.is_none(),
                _ => true,
            },
            _ => true,
        }
    }

    fn direct_outline(&self) -> bool {
        self.startup.loading()
            && matches!(self.config.index.mode, Mode::Hybrid | Mode::Auto)
            && !self.has_compiler()
    }

    fn index_not_ready(&self) -> RequestError {
        let message = if self.index_loading() {
            "IndexNotReady: symbol index is loading; retry after jabar/status reports indexLoaded"
        } else {
            "IndexNotReady: no symbol index is loaded; run the SCIP aspect and call `jabar/loadIndex`"
        };
        RequestError::new(ErrorCode::RequestFailed, message.to_owned())
    }
}

struct Session {
    encoding: PositionEncoding,
    documents: Documents,
    /// Files whose current source has not been incorporated into `index`.
    ///
    /// This survives save and close. Disk and editor agreement only means the
    /// save completed; it does not mean the SCIP aspect rebuilt the file.
    stale_documents: FxHashSet<VfsPath>,
}

impl Session {
    fn new(encoding: PositionEncoding) -> Self {
        Self { encoding, documents: Documents::default(), stale_documents: FxHashSet::default() }
    }
}

struct QueryContext<'a> {
    provenance: crate::freshness::RequestScope<'a>,
    state: &'a Workspace,
    session: &'a Session,
    overlay: &'a mut Overlay,
    epoch: u64,
    revision: u64,
}

pub struct Server {
    state: Workspace,
    session: Session,
    sender: Sender<Message>,
    vfs: Vfs,
    /// Parses open files the index cannot see yet.
    ///
    /// Holds a parser, so it is kept rather than made per query.
    overlay: Overlay,
    /// Whether the client asked to be shown progress.
    pub supports_progress: bool,
    /// Watches the shards and git state; `None` until an index is loaded, since
    /// there is nothing to watch before that.
    watcher: Option<FileWatcher>,
    /// Where the shards were loaded from, so a change can reload them.
    index_dir: Option<paths::Utf8PathBuf>,
    /// Workspace and output-tree identity captured for the loaded generation.
    provenance: Option<CacheKey>,
    /// A branch movement requires the next generation worker to capture a new
    /// HEAD and output-tree identity before it can install anything.
    provenance_stale: bool,
    cache: Option<CacheState>,
    cache_hit: bool,
    cache_epoch: Arc<AtomicU64>,
    cache_write_tx: Sender<CacheWriteJob>,
    cache_write_rx: Receiver<CacheWriteJob>,
    retire_tx: Sender<RetiredIndex>,
    refresh_tx: Sender<RefreshResult>,
    refresh_rx: Receiver<RefreshResult>,
    refresh_revision: u64,
    refresh_again: bool,
    refresh_intent: RefreshIntent,
    refresh_progress: Option<String>,
    explicit_load: Option<PendingExplicitLoad>,
    explicit_load_tx: Sender<ExplicitLoadResult>,
    explicit_load_rx: Receiver<ExplicitLoadResult>,
    explicit_load_progress: Option<String>,
    startup_tx: Sender<StartupResult>,
    startup_rx: Receiver<StartupResult>,
    native_rx: Receiver<SourceIndex>,
    definition_write_scheduled: bool,
    definition_write_tx: Sender<DefinitionWriteResult>,
    definition_write_rx: Receiver<DefinitionWriteResult>,
    /// Index-dependent requests received while the initial index is loading.
    pending_startup_requests: Vec<Request>,
    shutdown_requested: bool,
}

impl Server {
    /// Starts one background startup generation after `initialize` has replied.
    fn schedule_startup(&mut self) {
        self.start_index(None);
    }

    fn start_index(&mut self, target: Option<String>) {
        let Some(root) = self.state.workspace_root.clone() else {
            return;
        };
        let mut config = self.state.config.clone();
        let retry = self.state.source.is_some();
        if retry {
            config.index.auto = false;
        }
        let scope = target
            .clone()
            .map(|target| vec![target])
            .unwrap_or_else(|| config.index.targets.clone());
        self.schedule_startup_work(scope, move || {
            if let Some(target) = target {
                let mut build = config.clone();
                build.index.targets = vec![target];
                build_index(&root, &build)?;
                config.index.auto = false;
            }
            let source = || {
                if retry {
                    return Ok(StartupOutcome::NoIndex);
                }
                SourceIndex::start(Path::new(root.as_str()), &config.index.native, true)
                    .map(|index| {
                        index.map_or(StartupOutcome::NoIndex, |i| {
                            StartupOutcome::Native(Box::new(i))
                        })
                    })
                    .map_err(|e| e.to_string())
            };
            if config.index.mode == Mode::Native {
                return source();
            }
            let output = bazel_index_dir(&root, &config);
            if let Some(dir) = &output {
                let workspace = Path::new(root.as_str());
                let dir = Path::new(dir.as_str());
                if let Ok(key) = CacheKey::new(workspace, dir, &config) {
                    match index_cache::startup_segments(workspace, dir, &key) {
                        Ok(Some(hit)) => {
                            let watcher =
                                FileWatcher::spawn(None, Some(&root)).map_err(|e| e.to_string());
                            if hit.key.still_current(workspace, dir) {
                                return Ok(StartupOutcome::Sqlite { hit: Box::new(hit), watcher });
                            }
                        }
                        Err(err) => tracing::warn!(%err,"SQLite unavailable, restoring snapshot"),
                        Ok(None) => {}
                    }
                }
            }
            let mut discovered = discover_at(&root, &config, output);
            if discovered.is_none() && config.index.auto {
                if let Err(err) = build_index(&root, &config) {
                    if config.index.mode == Mode::Scip {
                        return Err(err);
                    }
                    tracing::warn!(%err,"compiler indexing failed; using source declarations");
                }
                discovered = discover_index(&root, &config);
            }
            let Some(discovered) = discovered else {
                return Ok(StartupOutcome::NoIndex);
            };
            let watch_dir = startup_watch_dir(&discovered);
            let watch_path = watch_dir.map(paths::Utf8Path::new).and_then(paths::AbsPath::try_new);
            let watcher_timer = crate::bench::start();
            let watcher = FileWatcher::spawn(watch_path, Some(&root)).map_err(|e| e.to_string());
            crate::bench::finish(
                "watcher.start",
                watcher_timer,
                crate::bench::Fields {
                    outcome: Some(if watcher.is_ok() { "ok" } else { "error" }),
                    ..Default::default()
                },
            );
            if !provenance_is_current(
                discovered.provenance.as_ref(),
                Some(Path::new(root.as_str())),
                Path::new(discovered.dir.as_str()),
            ) {
                return Err("workspace moved during startup loading".to_owned());
            }
            Ok(StartupOutcome::Loaded { discovered: Box::new(discovered), watcher })
        });
    }

    fn schedule_startup_work(
        &mut self,
        scope: Vec<String>,
        work: impl FnOnce() -> Result<StartupOutcome, String> + Send + 'static,
    ) {
        if self.state.index_loading() {
            return;
        }
        self.refresh_revision = self.refresh_revision.wrapping_add(1);
        let revision = self.refresh_revision;
        let tx = self.startup_tx.clone();
        self.state.startup = Startup::Loading;
        let timer = crate::bench::start();
        let root = self.state.workspace_root.clone();
        let config = self.state.config.clone();
        // Publish the first native batch independently of compiler discovery,
        // cache construction, Bazel builds and observation hashing.
        let native = if self.state.source.is_none()
            && matches!(config.index.mode, Mode::Hybrid | Mode::Auto)
            && let Some(root) = root.clone()
        {
            let (send, receive) = crossbeam_channel::bounded(1);
            self.native_rx = receive;
            let options = config.index.native.clone();
            // Hybrid explicitly requests native discovery even before the first
            // Java file exists. Auto starts it only when discovery finds Java.
            let allow_empty = config.index.mode == Mode::Hybrid;
            Some(std::thread::spawn(move || {
                match SourceIndex::start(Path::new(root.as_str()), &options, allow_empty) {
                    Ok(Some(index)) => {
                        let _ = send.send(index);
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(%e, "native index unavailable"),
                }
            }))
        } else {
            None
        };
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err("startup index worker panicked".to_owned()))
                .unwrap_or_else(StartupOutcome::Failed);
            let fields = match &outcome {
                StartupOutcome::Loaded { discovered, .. } => crate::bench::Fields {
                    generation: Some(revision),
                    cache_hit: Some(discovered.cache_hit),
                    shards: Some(discovered.index.shard_count()),
                    definitions: Some(discovered.index.definition_count()),
                    references: Some(discovered.index.reference_count()),
                    reference_paths: Some(discovered.index.reference_path_count()),
                    occurrences: Some(discovered.index.occurrence_count()),
                    outcome: Some("ok"),
                    ..Default::default()
                },
                StartupOutcome::Sqlite { hit, .. } => crate::bench::Fields {
                    generation: Some(revision),
                    cache_hit: Some(!hit.reconciled),
                    shards: Some(hit.shards.len()),
                    definitions: Some(hit.index.definition_count()),
                    outcome: Some("sqlite"),
                    ..Default::default()
                },
                StartupOutcome::Native(_) => {
                    crate::bench::Fields { outcome: Some("native"), ..Default::default() }
                }
                StartupOutcome::NoIndex => crate::bench::Fields {
                    generation: Some(revision),
                    outcome: Some("no-index"),
                    ..Default::default()
                },
                StartupOutcome::Failed(_) => crate::bench::Fields {
                    generation: Some(revision),
                    outcome: Some("error"),
                    ..Default::default()
                },
            };
            crate::bench::finish("startup.load", timer, fields);
            let mut observations = Observations::default();
            let mut coverage = None;

            if let Some(root) = root {
                let root = Path::new(root.as_str());
                if config.index.mode != Mode::Native {
                    coverage = paths::workspace::read(
                        root,
                        ".jabar/index/coverage-v1.json",
                        16 * 1024 * 1024,
                    )
                    .ok()
                    .and_then(|bytes| {
                        serde_json::from_slice::<build_model::BuildCoverage>(&bytes).ok()
                    })
                    .filter(|report| report.schema_version == 1 && report.target_patterns == scope);
                }
                let snapshot = match &outcome {
                    StartupOutcome::Sqlite { hit, .. } => {
                        hit.index.document_paths().map_err(anyhow::Error::from).and_then(|paths| {
                            Observations::load(root, &hit.dir, &hit.shards, paths.into_iter())
                        })
                    }
                    StartupOutcome::Loaded { discovered, .. } => Observations::load(
                        root,
                        Path::new(discovered.dir.as_str()),
                        &discovered.shards,
                        discovered.index.document_paths().map(str::to_owned),
                    ),
                    _ => Ok(Observations::default()),
                };
                match snapshot {
                    Ok(value) => observations = value,
                    Err(e) => tracing::warn!(%e,"source observation unavailable"),
                }
            }
            if let Some(native) = native {
                let _ = native.join();
            }
            let _ = tx.send(StartupResult { revision, outcome, observations, coverage });
        });
    }

    fn on_startup_result(&mut self, result: StartupResult) {
        if !self.state.startup.loading() || result.revision != self.refresh_revision {
            if self.state.startup.loading() {
                self.state.startup = Startup::Superseded;
            }
            self.native_rx = crossbeam_channel::never();
            self.retire_startup_outcome(result.outcome);
            self.finish_startup_requests();
            return;
        }
        self.state.coverage = result.coverage.map(Arc::new);
        if let Ok(index) = self.native_rx.try_recv() {
            self.state.source = Some(index);
        }
        self.native_rx = crossbeam_channel::never();
        match result.outcome {
            StartupOutcome::Loaded { discovered, watcher } => {
                tracing::info!(
                    dir = %discovered.dir,
                    cached = discovered.cache_hit,
                    shards = discovered.index.shard_count(),
                    definitions = discovered.index.definition_count(),
                    "found an index at startup"
                );
                // The worker loaded a generation whose inputs predate any LSP
                // edits received while it was running. Adoption normally
                // recomputes freshness for a newly built generation, but this
                // startup generation cannot make those concurrent edits current.
                let stale_during_startup = self.session.stale_documents.clone();
                self.adopt_discovered(*discovered, watcher, result.observations);
                self.session.stale_documents.extend(stale_during_startup);
                self.state.startup = Startup::Ready;
            }
            StartupOutcome::Sqlite { hit, watcher } => {
                self.index_dir = Some(
                    paths::Utf8PathBuf::from_path_buf(hit.dir.clone())
                        .expect("UTF-8 Bazel directory"),
                );
                self.cache = Some(CacheState {
                    root: PathBuf::from(
                        self.state.workspace_root.as_ref().expect("startup workspace").as_str(),
                    ),
                    dir: hit.dir.clone(),
                    key: hit.key.clone(),
                    shards: hit.shards.clone(),
                });
                self.cache_hit = !hit.reconciled;
                let verified = hit.reconciled;
                let stale_during_startup = self.session.stale_documents.clone();
                self.publish_generation(
                    CompilerGeneration::Sqlite(hit),
                    result.observations,
                    verified,
                );
                self.session.stale_documents.extend(stale_during_startup);
                self.install_watcher(watcher);
                self.state.startup = Startup::Ready;
                if !verified {
                    self.schedule_index_refresh(false, false);
                }
            }
            StartupOutcome::Native(index) => {
                if self.state.source.is_none() {
                    self.state.source = Some(*index);
                }
                self.state.startup = Startup::Ready;
            }
            StartupOutcome::NoIndex if self.state.source.is_some() => {
                self.state.startup = Startup::Ready
            }
            StartupOutcome::NoIndex => {
                self.state.startup = Startup::NoIndex;
                tracing::info!("no index found; run the SCIP aspect or call `jabar/loadIndex`");
            }
            StartupOutcome::Failed(error) => {
                tracing::warn!(%error, "startup index load failed");
                self.state.startup = Startup::Failed(error);
            }
        }
        self.schedule_queued_refresh();
        self.finish_startup_requests();
    }

    fn retire_startup_outcome(&self, outcome: StartupOutcome) {
        if let StartupOutcome::Loaded { discovered, .. } = outcome {
            self.retire_index(Arc::new(discovered.index));
        }
    }

    fn cancel_startup(&mut self) {
        self.native_rx = crossbeam_channel::never();
        if self.state.startup.loading() {
            self.state.startup = Startup::Cancelled;
            self.refresh_revision = self.refresh_revision.wrapping_add(1);
        }
    }

    pub fn new(
        sender: Sender<Message>,
        encoding: PositionEncoding,
        workspace_root: Option<AbsPathBuf>,
    ) -> Server {
        let (cache_write_tx, cache_write_rx) = crossbeam_channel::bounded(1);
        let (refresh_tx, refresh_rx) = crossbeam_channel::unbounded();
        let (explicit_load_tx, explicit_load_rx) = crossbeam_channel::unbounded();
        let (startup_tx, startup_rx) = crossbeam_channel::bounded(1);
        let (definition_write_tx, definition_write_rx) = crossbeam_channel::unbounded();
        let (retire_tx, retire_rx): (Sender<RetiredIndex>, Receiver<RetiredIndex>) =
            crossbeam_channel::unbounded();
        let server = Server {
            state: Workspace {
                workspace_root,
                observations: Arc::new(Observations::pending()),
                ..Default::default()
            },
            session: Session::new(encoding),
            sender,
            vfs: Vfs::default(),
            provenance: None,
            provenance_stale: false,
            cache: None,
            cache_hit: false,
            cache_epoch: Arc::new(AtomicU64::new(0)),
            cache_write_tx,
            cache_write_rx,
            retire_tx,
            refresh_tx,
            refresh_rx,
            refresh_revision: 0,
            refresh_again: false,
            refresh_intent: RefreshIntent::Idle,
            refresh_progress: None,
            explicit_load: None,
            explicit_load_tx,
            explicit_load_rx,
            explicit_load_progress: None,
            startup_tx,
            startup_rx,
            native_rx: crossbeam_channel::never(),
            definition_write_scheduled: false,
            definition_write_tx,
            definition_write_rx,
            pending_startup_requests: Vec::new(),
            overlay: Overlay::new(),
            supports_progress: false,
            watcher: None,
            index_dir: None,
            shutdown_requested: false,
        };
        std::thread::spawn(move || {
            while let Ok(retired) = retire_rx.recv() {
                let definitions = retired.index.definition_count();
                let outcome =
                    if Arc::strong_count(&retired.index) == 1 { "reclaimed" } else { "released" };
                drop(retired.index);
                crate::bench::finish(
                    "index.reclaim",
                    retired.queued,
                    crate::bench::Fields {
                        definitions: Some(definitions),
                        outcome: Some(outcome),
                        ..Default::default()
                    },
                );
            }
        });
        let cache_worker_rx = server.cache_write_rx.clone();
        std::thread::spawn(move || {
            while let Ok(job) = cache_worker_rx.recv() {
                CacheWriteJob::run(job);
            }
        });
        server
    }

    /// Runs until the client exits or disconnects.
    ///
    /// The shutdown sequence is handled here rather than through
    /// [`Connection::handle_shutdown`], which treats anything but `exit` after a
    /// `shutdown` as a protocol error and ends the session. The spec is milder:
    /// the server keeps running and refuses further *requests* with
    /// `InvalidRequest` until `exit` arrives. A client that has a request in
    /// flight when the user quits should get an error, not a dead socket.
    fn run(
        mut self,
        messages: Receiver<Message>,
        daemon: Receiver<daemon::Event>,
    ) -> anyhow::Result<()> {
        let refresh_tick = crossbeam_channel::tick(Duration::from_secs(300));
        let discovery_tick = crossbeam_channel::tick(Duration::from_secs(5));
        // The heartbeat measures event-loop scheduling lateness for the
        // benchmark protocol. Armed only under `JABAR_BENCH_LOG`, so a
        // production session never wakes the loop every 20ms.
        let heartbeat = if crate::bench::enabled() {
            crossbeam_channel::tick(Duration::from_millis(20))
        } else {
            crossbeam_channel::never()
        };
        let mut last_beat = std::time::Instant::now();
        loop {
            // The watcher channel is swapped in as the index is loaded, so it is
            // re-read each turn rather than captured once. `never()` parks the
            // arm until there is something to watch.
            let watch_rx = match &self.watcher {
                Some(watcher) => watcher.receiver().clone(),
                None => crossbeam_channel::never(),
            };
            let message = crossbeam_channel::select! {
                recv(messages) -> message => match message {
                    Ok(message) => message,
                    // The client hung up. Common when an editor is killed, and
                    // not worth failing over.
                    Err(_) => {
                        tracing::info!("client disconnected");
                        return Ok(());
                    }
                },
                recv(daemon) -> event => {
                    let Ok(event) = event else { return Ok(()) };
                    if event.handle(&mut self).is_break() {
                        return Ok(());
                    }
                    continue;
                },
                recv(watch_rx) -> change => {
                    if let Ok(change) = change {
                        self.on_file_change(change);
                    }
                    continue;
                },
                recv(self.refresh_rx) -> result => {
                    if let Ok(result) = result {
                        self.on_refresh_result(result);
                    }
                    continue;
                },
                recv(self.explicit_load_rx) -> result => {
                    if let Ok(result) = result {
                        self.on_explicit_load_result(result);
                    }
                    continue;
                },
                recv(self.native_rx) -> result => {
                    self.native_rx = crossbeam_channel::never();
                    if let Ok(index) = result && self.state.startup.loading() {
                        self.state.source = Some(index);
                        self.finish_startup_requests();
                    }
                    continue;
                },
                recv(self.startup_rx) -> result => {
                    if let Ok(result) = result {
                        self.on_startup_result(result);
                    }
                    continue;
                },
                recv(self.definition_write_rx) -> result => {
                    if let Ok(result) = result {
                        self.on_definition_write(result);
                    }
                    continue;
                },
                recv(discovery_tick) -> _ => {
                    self.discover_new_shards();
                    continue;
                },
                recv(refresh_tick) -> _ => {
                    self.on_refresh_tick();
                    continue;
                },
                recv(heartbeat) -> _ => {
                    // Gap beyond the 20ms interval since the previous serviced
                    // beat is the loop's stall. crossbeam coalesces missed ticks,
                    // so a long stall surfaces as one large gap; the analysis in
                    // the runbook expands it across the missed deadlines.
                    let now = std::time::Instant::now();
                    let gap = now.saturating_duration_since(last_beat);
                    last_beat = now;
                    let lateness = gap.saturating_sub(Duration::from_millis(20));
                    crate::bench::mark(
                        "event_loop.heartbeat",
                        crate::bench::Fields {
                            lateness_ns: Some(lateness.as_nanos()),
                            ..Default::default()
                        },
                    );
                    continue;
                },
            };
            match message {
                Message::Request(request) => {
                    if request.method == lsp_types::request::Shutdown::METHOD {
                        tracing::info!("client requested shutdown");
                        self.cancel_explicit_load("server is shutting down");
                        self.cancel_startup();
                        self.state.sqlite = None;
                        self.shutdown_requested = true;
                        self.finish_startup_requests();
                        self.send(Response::new_ok(request.id, ()).into());
                        continue;
                    }
                    self.on_request(request);
                }
                Message::Notification(notification) => {
                    if notification.method == lsp_types::notification::Exit::METHOD {
                        // Exiting without a prior `shutdown` is a client bug,
                        // and one worth reporting: it usually means the client
                        // crashed rather than closed down.
                        anyhow::ensure!(
                            self.shutdown_requested,
                            "client sent `exit` without `shutdown`"
                        );
                        tracing::info!("client exited");
                        return Ok(());
                    }
                    self.on_notification(notification);
                }
                // Nothing sends client-bound requests yet, so any response is
                // one we never asked for.
                Message::Response(response) => {
                    tracing::warn!(id = ?response.id, "unsolicited response");
                }
            }
        }
    }

    fn discover_new_shards(&mut self) {
        if self.state.config.index.mode == Mode::Native
            || self.state.has_compiler()
            || self.refresh_intent == RefreshIntent::AwaitingBuild
            || self.state.source.is_none()
        {
            return;
        }
        let Some(root) = &self.state.workspace_root else { return };
        let manual = root.join(".jabar/index");
        let has_shards = manual.as_utf8_path().read_dir().is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry.is_ok_and(|e| e.path().extension().is_some_and(|ext| ext == "scip"))
            })
        });
        if has_shards || root.join("bazel-bin").as_utf8_path().exists() {
            self.schedule_startup();
        }
    }

    fn on_refresh_tick(&mut self) {
        // A branch switch makes existing shards suspect until a build changes
        // them. A timer is not evidence of a build and must not resurrect the
        // old branch's index.
        if self.refresh_intent == RefreshIntent::AwaitingBuild {
            return;
        }
        if self.cache.is_some() || self.refresh_intent == RefreshIntent::Retry {
            self.schedule_index_refresh(false, !self.state.has_index());
        }
    }

    /// Reacts to something changing on disk without loading shards on the loop.
    fn on_file_change(&mut self, change: Change) {
        match change {
            Change::Index => {
                tracing::info!("shards changed on disk; scheduling an index reload");
                let force =
                    self.refresh_intent == RefreshIntent::AwaitingBuild || !self.state.has_index();
                self.refresh_intent = RefreshIntent::Retry;
                self.schedule_index_refresh(true, force);
            }
            Change::Workspace => {
                self.state.sqlite = None;
                // A branch switch invalidates the index without necessarily
                // rewriting any shard: the shards on disk now describe the old
                // tree. Nothing can be reloaded that would be right, so the
                // honest move is to drop the index and say so.
                tracing::info!("the workspace moved; dropping the index as stale");
                self.retire_current_index();
                self.cancel_explicit_load("workspace moved while the index was loading");
                self.cache_hit = false;
                self.state.shards_verified = false;
                self.refresh_intent = RefreshIntent::AwaitingBuild;
                self.provenance_stale = true;
                self.refresh_again = false;
                self.refresh_revision = self.refresh_revision.wrapping_add(1);
                self.cache_epoch.fetch_add(1, Ordering::SeqCst);
                self.notify_index_stale();
            }
            Change::WatcherError => {
                tracing::warn!("watcher may have dropped events; validating the current index");
                if self.refresh_intent == RefreshIntent::AwaitingBuild {
                    return;
                }
                self.state.shards_verified = false;
                self.refresh_intent = RefreshIntent::Retry;
                self.schedule_index_refresh(true, !self.state.has_index());
            }
        }
    }

    fn schedule_index_refresh(&mut self, changed: bool, force: bool) {
        let Some(dir) = self.index_dir.as_ref().map(|dir| PathBuf::from(dir.as_str())) else {
            return;
        };
        let previous = self.state.index_shards.clone();
        let provenance = self.provenance.clone();
        let provenance_stale = self.provenance_stale;
        let root = self.state.workspace_root.as_ref().map(|root| PathBuf::from(root.as_str()));
        let config = self.state.config.clone();
        let managed = self.cache.is_some();
        let epoch = self.cache_epoch.clone();
        let ticket = epoch.load(Ordering::SeqCst);
        self.schedule_refresh(changed, move || {
            let provenance = if provenance_stale {
                root.as_deref().map(|root| CacheKey::new(root, &dir, &config)).transpose()?
            } else {
                provenance
            };
            if !provenance_is_current(provenance.as_ref(), root.as_deref(), &dir) {
                return Err(std::io::Error::other("workspace moved before index reload"));
            }
            let scan_timer = crate::bench::start();
            let scanned = SymbolIndex::scan_shards(&dir);
            crate::bench::finish(
                "reconcile.scan",
                scan_timer,
                crate::bench::Fields {
                    shards: scanned.as_ref().ok().map(Vec::len),
                    outcome: Some(if scanned.is_ok() { "ok" } else { "error" }),
                    ..Default::default()
                },
            );
            let shards = scanned?;
            if !force && previous.as_deref() == Some(&shards) {
                if !provenance_is_current(provenance.as_ref(), root.as_deref(), &dir) {
                    return Err(std::io::Error::other("workspace moved during index validation"));
                }
                return Ok(RefreshWork::Unchanged { provenance });
            }
            if managed
                && !shards.is_empty()
                && let (Some(root), Some(key)) = (root.as_deref(), provenance.as_ref())
            {
                let hit = index_cache::refresh_segments(root, &dir, key, &shards, || {
                    epoch.load(Ordering::SeqCst) == ticket
                })?;
                return Ok(RefreshWork::Sqlite(Box::new(hit)));
            }
            let build_timer = crate::bench::start();
            let loaded =
                load_validated_generation_from(&dir, shards, provenance.as_ref(), root.as_deref());
            crate::bench::finish(
                "reload.build",
                build_timer,
                match &loaded {
                    Ok(loaded) => crate::bench::Fields {
                        shards: Some(loaded.shards.len()),
                        definitions: Some(loaded.index.definition_count()),
                        references: Some(loaded.index.reference_count()),
                        occurrences: Some(loaded.index.occurrence_count()),
                        outcome: Some(if loaded.index.is_empty() { "empty" } else { "ok" }),
                        ..Default::default()
                    },
                    Err(_) => crate::bench::Fields { outcome: Some("error"), ..Default::default() },
                },
            );
            let loaded = loaded?;
            if loaded.shards.is_empty() {
                return Ok(RefreshWork::Empty { shards: loaded.shards, provenance });
            }
            let index = loaded.index;
            if index.is_empty() {
                return Err(std::io::Error::other("no usable SCIP shards after reload"));
            }
            Ok(RefreshWork::Loaded {
                index: Box::new(index),
                shards: loaded.shards,
                dir: dir.clone(),
                provenance,
            })
        });
    }

    fn schedule_refresh(
        &mut self,
        changed: bool,
        work: impl FnOnce() -> std::io::Result<RefreshWork> + Send + 'static,
    ) {
        if self.state.explicit_load_running || self.state.startup.loading() {
            if changed {
                self.refresh_again = true;
            }
            return;
        }
        if self.state.refresh_running {
            if changed {
                self.refresh_revision = self.refresh_revision.wrapping_add(1);
                self.refresh_again = true;
            }
            return;
        }
        self.refresh_revision = self.refresh_revision.wrapping_add(1);
        self.state.refresh_running = true;
        self.refresh_progress = self.begin_progress("jabar", "reloading the symbol index");
        let tx = self.refresh_tx.clone();
        let root = self.state.workspace_root.clone();
        let revision = self.refresh_revision;
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err(std::io::Error::other("refresh worker panicked")));
            let observations = root.and_then(|root| {
                let root = Path::new(root.as_str());
                match &result {
                    Ok(RefreshWork::Sqlite(hit)) => {
                        hit.index.document_paths().ok().and_then(|paths| {
                            Observations::load(root, &hit.dir, &hit.shards, paths.into_iter()).ok()
                        })
                    }
                    Ok(RefreshWork::Loaded { index, shards, dir, .. }) => Observations::load(
                        root,
                        dir,
                        shards,
                        index.document_paths().map(str::to_owned),
                    )
                    .ok(),
                    Ok(RefreshWork::Empty { .. }) => Some(Observations::default()),
                    _ => None,
                }
            });
            let _ = tx.send(RefreshResult { revision, result, observations });
        });
    }

    fn on_refresh_result(&mut self, result: RefreshResult) {
        self.state.refresh_running = false;
        let progress = self.refresh_progress.take();
        self.end_progress(progress);
        if result.revision == self.refresh_revision {
            match result.result {
                Ok(RefreshWork::Unchanged { provenance }) if self.state.has_index() => {
                    self.update_provenance(provenance);
                    self.state.shards_verified = true;
                    self.refresh_intent = RefreshIntent::Idle;
                    self.schedule_definition_cache_write();
                }
                Ok(RefreshWork::Unchanged { provenance }) => {
                    self.update_provenance(provenance);
                    self.state.shards_verified = false;
                    self.refresh_intent = RefreshIntent::Retry;
                }
                Ok(RefreshWork::Empty { shards, provenance }) => {
                    tracing::info!("all indexed shards were removed; clearing the index");
                    self.retire_current_index();
                    self.state.observations = Default::default();
                    self.state.external_stale = Default::default();
                    self.state.index_shards = Some(Arc::new(shards.clone()));
                    self.update_provenance(provenance);
                    if let Some(cache) = &mut self.cache {
                        cache.shards = shards;
                        index_cache::invalidate(&cache.root);
                    }
                    self.cache_hit = false;
                    self.state.shards_verified = true;
                    self.refresh_intent = RefreshIntent::Idle;
                    self.cache_epoch.fetch_add(1, Ordering::SeqCst);
                    self.notify_index_stale();
                }
                Ok(RefreshWork::Sqlite(hit)) => {
                    self.cache_hit = false;
                    self.publish_generation(
                        CompilerGeneration::Sqlite(hit),
                        result.observations.unwrap_or_default(),
                        true,
                    );
                }
                Ok(RefreshWork::Loaded { index, shards, provenance, .. }) => {
                    let swap_timer = crate::bench::start();
                    let definitions = index.definition_count();
                    let shard_count = index.shard_count();
                    tracing::info!(shards = shard_count, definitions, "index reloaded");
                    self.cache_hit = false;
                    self.publish_generation(
                        CompilerGeneration::Memory(index, shards, provenance),
                        result.observations.unwrap_or_default(),
                        true,
                    );
                    if self.cache.is_some() {
                        self.write_cache_async();
                        self.schedule_definition_cache_write();
                    }
                    crate::bench::finish(
                        "reload.swap",
                        swap_timer,
                        crate::bench::Fields {
                            shards: Some(shard_count),
                            definitions: Some(definitions),
                            outcome: Some("ok"),
                            ..Default::default()
                        },
                    );
                }
                Err(err) => {
                    self.state.shards_verified = false;
                    if self.refresh_intent != RefreshIntent::AwaitingBuild {
                        self.refresh_intent = RefreshIntent::Retry;
                    }
                    tracing::warn!(%err, "could not reconcile shards; keeping the old index");
                }
            }
        } else {
            self.retire_refresh_result(result.result);
        }
        self.schedule_queued_refresh();
    }

    /// Tells the client that something slow has started, if it can show that.
    ///
    /// Returns the token to pass to [`Server::end_progress`], or `None` when
    /// the client does not support progress — in which case ending is a no-op.
    fn begin_progress(&self, title: &str, message: &str) -> Option<String> {
        if !self.supports_progress {
            return None;
        }
        let token = format!("jabar-{}", std::process::id());
        // `create` first: a `$/progress` for a token the client has not been
        // told about is discarded by most clients.
        let create = lsp_types::WorkDoneProgressCreateParams {
            token: lsp_types::NumberOrString::String(token.clone()),
        };
        if let Ok(params) = serde_json::to_value(create) {
            self.send(
                lsp_server::Request::new(
                    lsp_server::RequestId::from(format!("{token}-create")),
                    lsp_types::request::WorkDoneProgressCreate::METHOD.to_owned(),
                    params,
                )
                .into(),
            );
        }
        self.send_progress(
            &token,
            lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                title: title.to_owned(),
                cancellable: Some(false),
                message: Some(message.to_owned()),
                percentage: None,
            }),
        );
        Some(token)
    }

    fn end_progress(&self, token: Option<String>) {
        let Some(token) = token else { return };
        self.send_progress(
            &token,
            lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd { message: None }),
        );
    }

    fn send_progress(&self, token: &str, value: lsp_types::WorkDoneProgress) {
        let params = lsp_types::ProgressParams {
            token: lsp_types::NumberOrString::String(token.to_owned()),
            value: lsp_types::ProgressParamsValue::WorkDone(value),
        };
        match serde_json::to_value(params) {
            Ok(params) => self.send(
                lsp_server::Notification::new(
                    lsp_types::notification::Progress::METHOD.to_owned(),
                    params,
                )
                .into(),
            ),
            Err(err) => tracing::debug!(%err, "could not build a progress notification"),
        }
    }

    /// Tells the client the index is gone, so it can stop trusting past answers.
    fn notify_index_stale(&self) {
        let params = lsp_types::ShowMessageParams {
            typ: lsp_types::MessageType::WARNING,
            message: "jabar: the workspace moved and the symbol index is now stale. \
                      Re-run the SCIP aspect and call `jabar/loadIndex`."
                .to_owned(),
        };
        match serde_json::to_value(params) {
            Ok(params) => self.send(
                lsp_server::Notification::new(
                    lsp_types::notification::ShowMessage::METHOD.to_owned(),
                    params,
                )
                .into(),
            ),
            Err(err) => tracing::warn!(%err, "could not build the staleness notification"),
        }
    }

    fn recover_sqlite(&mut self) {
        self.state.sqlite = None;
        self.state.observations = Default::default();
        self.state.external_stale = Default::default();
        self.state.reference_cursor_keys = RandomState::new();
        self.definition_write_scheduled = false;
        self.state.shards_verified = false;
        self.refresh_intent = RefreshIntent::Retry;
        self.schedule_index_refresh(true, true);
    }

    fn on_request(&mut self, request: Request) {
        // Bound the queue so a noisy client cannot consume unbounded memory.
        if !self.shutdown_requested && self.state.waits_for_startup(&request) {
            if self.pending_startup_requests.len() < 128 {
                self.pending_startup_requests.push(request);
            } else {
                self.send(
                    Response::new_err(
                        request.id,
                        ErrorCode::RequestFailed as i32,
                        "too many requests waiting for the index".to_owned(),
                    )
                    .into(),
                );
            }
            return;
        }
        // An explicit load replies when its background worker finishes.
        let id = request.id.clone();
        let result = guarded(&id, || {
            if self.shutdown_requested {
                return Err(RequestError::new(
                    ErrorCode::InvalidRequest,
                    "server is shutting down".into(),
                ));
            }
            match request.method.as_str() {
                LOAD_INDEX_REQUEST => self.load_index(request.id, request.params).map(|()| None),
                STATUS_REQUEST => Ok(Some(serde_json::to_value(self.status())?)),
                "jabar/reindex" => self.reindex(request.params).map(Some),
                _ => self.query().dispatch(request).map(Some),
            }
        });
        let response = match result {
            Ok(None) => return,
            Ok(Some(value)) => Response::new_ok(id, value),
            Err(err) => {
                if err.sqlite_failed {
                    self.recover_sqlite();
                }
                err.response(id)
            }
        };
        self.send(response.into());
    }

    fn finish_startup_requests(&mut self) {
        for request in std::mem::take(&mut self.pending_startup_requests) {
            self.on_request(request);
        }
    }

    fn query(&mut self) -> QueryContext<'_> {
        QueryContext {
            provenance: self.state.observations.request(),
            state: &self.state,
            session: &self.session,
            overlay: &mut self.overlay,
            epoch: self.cache_epoch.load(Ordering::SeqCst),
            revision: self.vfs.revision().as_u64(),
        }
    }

    fn reindex(&mut self, params: serde_json::Value) -> Result<serde_json::Value, RequestError> {
        use serde_json::json;
        if self.state.workspace_root.is_none() {
            return Err(self.state.index_not_ready());
        }
        if self.state.index_loading() {
            return Err(RequestError::new(
                ErrorCode::RequestFailed,
                "another index operation is running".into(),
            ));
        }
        if let Some(target) = params["target"].as_str() {
            if self.state.config.index.mode == Mode::Native
                || !target.starts_with("//")
                || target.chars().any(char::is_whitespace)
            {
                return Err(RequestError::new(
                    ErrorCode::InvalidParams,
                    "expected a Bazel target in a compiler-enabled mode".into(),
                ));
            }
            self.start_index(Some(target.to_owned()));
            return Ok(json!({"scheduled":true,"target":target}));
        }
        if let Some(file) = params["file"].as_str() {
            if let Some(source) = &self.state.source {
                source
                    .prioritize(file)
                    .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
            } else if self.state.config.index.mode != Mode::Scip
                && paths::workspace::relative(Path::new(file))
                && file.ends_with(".java")
            {
                self.schedule_startup();
            } else {
                return Err(self.state.index_not_ready());
            }
            return Ok(json!({"scheduled":true,"file":file}));
        }
        if let Some(source) = &self.state.source {
            source
                .reconcile()
                .map_err(|err| RequestError::new(ErrorCode::RequestFailed, err.to_string()))?;
        }
        if self.index_dir.is_some() {
            self.schedule_index_refresh(true, true);
        } else if self.state.source.is_none() {
            self.schedule_startup();
        } else {
            self.discover_new_shards();
        }
        Ok(json!({"scheduled":true}))
    }

    pub fn apply_config(&mut self, config: Config) {
        self.state.config = config;
    }

    /// Takes on an index discovered at startup.
    ///
    /// Takes the index by value rather than re-reading it: discovery already
    /// paid for the read, and doing it twice was ~350ms of startup latency on
    /// Gerrit for nothing.
    pub fn adopt_index(&mut self, dir: paths::Utf8PathBuf, index: SymbolIndex) {
        self.refresh_revision = self.refresh_revision.wrapping_add(1);
        self.cache = None;
        self.cache_hit = false;
        let provenance = self.state.workspace_root.as_ref().and_then(|root| {
            CacheKey::new(Path::new(root.as_str()), Path::new(dir.as_str()), &self.state.config)
                .ok()
        });
        self.publish_generation(
            CompilerGeneration::Memory(Box::new(index), vec![], provenance),
            Observations::default(),
            false,
        );
        self.state.index_shards = None;
        self.start_watching(Some(dir.as_str()));
        self.index_dir = Some(dir);
    }

    fn adopt_discovered(
        &mut self,
        discovered: Discovered,
        watcher: Result<FileWatcher, String>,
        observations: Observations,
    ) {
        self.cache = discovered.cache;
        self.cache_hit = discovered.cache_hit;
        self.index_dir = Some(discovered.dir);
        self.publish_generation(
            CompilerGeneration::Memory(
                Box::new(discovered.index),
                discovered.shards,
                discovered.provenance,
            ),
            observations,
            discovered.verified,
        );
        self.install_watcher(watcher);
        if self.cache_hit {
            self.schedule_index_refresh(false, false);
        } else if self.cache.is_some() {
            self.write_cache_async();
            if self.state.shards_verified {
                self.schedule_definition_cache_write();
            }
        }
    }

    fn on_definition_write(&mut self, result: DefinitionWriteResult) {
        if result.ticket != self.cache_epoch.load(Ordering::SeqCst) {
            return;
        }
        if let Some(hit) = result.hit
            && self.state.index_shards.as_deref() == Some(&hit.shards)
            && self.provenance.as_ref() == Some(&hit.key)
            && self.state.index.is_some()
        {
            // The generation is unchanged, so existing reference cursors remain valid.
            self.retire_current_index();
            self.state.sqlite = Some(Arc::new(hit));
        } else {
            self.definition_write_scheduled = false;
        }
    }

    /// Publish, verify and reopen off the event loop before retiring the RAM index.
    fn schedule_definition_cache_write(&mut self) {
        if self.definition_write_scheduled || !self.state.shards_verified {
            return;
        }
        let (Some(cache), Some(index)) = (self.cache.clone(), self.state.index.clone()) else {
            return;
        };
        self.definition_write_scheduled = true;
        let epoch = self.cache_epoch.clone();
        let ticket = epoch.load(Ordering::SeqCst);
        let tx = self.definition_write_tx.clone();
        std::thread::spawn(move || {
            let result = index_cache::store_definitions(
                &cache.root,
                &cache.dir,
                &cache.key,
                &cache.shards,
                &index,
                || epoch.load(Ordering::SeqCst) == ticket,
            );
            match &result {
                Ok(()) => tracing::info!("definition cache published"),
                Err(err) => tracing::debug!(%err, "definition cache was not published"),
            }
            let hit = result.ok().and_then(|_| {
                index_cache::load_definitions(&cache.root, &cache.dir, &cache.key).ok().flatten()
            });
            let _ = tx.send(DefinitionWriteResult { ticket, hit });
        });
    }

    fn install_watcher(&mut self, watcher: Result<FileWatcher, String>) {
        self.watcher = watcher.map_err(|err| tracing::warn!(%err,"index watcher unavailable")).ok();
    }

    /// Install all generation-owned state together. A cache migration which
    /// preserves the same generation deliberately bypasses this transition.
    fn publish_generation(
        &mut self,
        generation: CompilerGeneration,
        observations: Observations,
        verified: bool,
    ) {
        self.retire_current_index();
        self.cache_epoch.fetch_add(1, Ordering::SeqCst);
        self.state.reference_cursor_keys = RandomState::new();
        self.state.observations = Arc::new(observations);
        self.state.external_stale = Default::default();
        self.state.shards_verified = verified;
        self.refresh_intent = if verified { RefreshIntent::Idle } else { RefreshIntent::Retry };
        self.definition_write_scheduled = matches!(generation, CompilerGeneration::Sqlite(_));
        let (shards, provenance) = match generation {
            CompilerGeneration::Memory(index, shards, provenance) => {
                self.state.index = Some(Arc::from(index));
                (shards, provenance)
            }
            CompilerGeneration::Sqlite(hit) => {
                let identity = (hit.shards.clone(), Some(hit.key.clone()));
                self.state.sqlite = Some(Arc::from(hit));
                identity
            }
        };
        self.update_provenance(provenance);
        if let Some(cache) = &mut self.cache {
            cache.shards = shards.clone();
        }
        self.state.index_shards = Some(Arc::new(shards));
        self.refresh_document_freshness();
    }

    fn retire_current_index(&mut self) {
        self.state.sqlite = None;
        if let Some(retired) = self.state.index.take() {
            self.retire_index(retired);
        }
    }

    fn retire_index(&self, index: Arc<SymbolIndex>) {
        let retired = RetiredIndex { index, queued: crate::bench::start() };
        if self.retire_tx.send(retired).is_err() {
            tracing::error!("index reclamation worker stopped");
        }
    }

    fn retire_refresh_result(&self, result: std::io::Result<RefreshWork>) {
        if let Ok(RefreshWork::Loaded { index, .. }) = result {
            self.retire_index(Arc::from(index));
        }
    }

    fn update_provenance(&mut self, provenance: Option<CacheKey>) {
        if let (Some(cache), Some(key)) = (&mut self.cache, &provenance) {
            cache.key = key.clone();
        }
        self.provenance = provenance;
        self.provenance_stale = false;
    }

    fn write_cache_async(&mut self) {
        let (Some(cache), Some(index)) = (self.cache.clone(), self.state.index.clone()) else {
            return;
        };
        let epoch = Arc::clone(&self.cache_epoch);
        let ticket = epoch.load(Ordering::SeqCst);
        let job = CacheWriteJob { cache, index, epoch, ticket, queued: crate::bench::start() };
        let sender = self.cache_write_tx.clone();
        let receiver = self.cache_write_rx.clone();
        let mut superseded = Vec::new();
        if let Err(disconnected) =
            send_latest(&sender, &receiver, job, |old| superseded.push(old.supersede("superseded")))
        {
            superseded.push(disconnected.supersede("error"));
            tracing::error!("index cache worker stopped");
        }
        for index in superseded {
            self.retire_index(index);
        }
    }

    /// Starts an explicit load and keeps its request open until the worker
    /// returns. At most one generation worker runs at a time.
    fn load_index(
        &mut self,
        request_id: RequestId,
        params: serde_json::Value,
    ) -> Result<(), RequestError> {
        #[derive(serde::Deserialize)]
        struct Params {
            path: String,
        }
        let params: Params = serde_json::from_value(params).map_err(|err| {
            RequestError::new(ErrorCode::InvalidParams, format!("expected {{path}}: {err}"))
        })?;
        let requested = PathBuf::from(&params.path);
        let root = self.state.workspace_root.clone();
        let config = self.state.config.clone();
        self.schedule_explicit_load(request_id, move || {
            let canonical = std::fs::canonicalize(&requested).map_err(|err| {
                RequestError::new(
                    ErrorCode::InvalidParams,
                    format!("could not resolve index directory `{}`: {err}", requested.display()),
                )
            })?;
            let path = AbsPathBuf::try_from_std(canonical).map_err(|path| {
                RequestError::new(
                    ErrorCode::InvalidParams,
                    format!("index directory is not an absolute UTF-8 path: `{}`", path.display()),
                )
            })?;
            let disk_path = Path::new(path.as_str());
            let root_path = root.as_ref().map(|root| Path::new(root.as_str()));
            let provenance =
                root_path.and_then(|root| CacheKey::new(root, disk_path, &config).ok());
            let loaded = load_validated_generation(disk_path, provenance.as_ref(), root_path)
                .map_err(|err| {
                    RequestError::new(
                        ErrorCode::InvalidParams,
                        format!("could not load a complete index from `{}`: {err}", path.as_str()),
                    )
                })?;
            let watcher_timer = crate::bench::start();
            let watcher = FileWatcher::spawn(Some(path.as_path()), root.as_deref())
                .map_err(|err| err.to_string());
            crate::bench::finish(
                "watcher.start",
                watcher_timer,
                crate::bench::Fields {
                    outcome: Some(if watcher.is_ok() { "ok" } else { "error" }),
                    ..Default::default()
                },
            );
            let observations = root
                .as_ref()
                .and_then(|root| {
                    Observations::load(
                        Path::new(root.as_str()),
                        disk_path,
                        &loaded.shards,
                        loaded.index.document_paths().map(str::to_owned),
                    )
                    .ok()
                })
                .unwrap_or_default();
            Ok(ExplicitGeneration {
                observations,
                path: path.into_utf8_path_buf(),
                index: Box::new(loaded.index),
                shards: loaded.shards,
                provenance,
                watcher,
            })
        })
    }

    fn schedule_explicit_load(
        &mut self,
        request_id: RequestId,
        work: impl FnOnce() -> Result<ExplicitGeneration, RequestError> + Send + 'static,
    ) -> Result<(), RequestError> {
        if self.state.index_loading() {
            return Err(RequestError::new(
                ErrorCode::RequestFailed,
                "another index generation is already loading; retry when it completes".to_owned(),
            ));
        }

        self.refresh_revision = self.refresh_revision.wrapping_add(1);
        let revision = self.refresh_revision;
        self.state.explicit_load_running = true;
        self.explicit_load =
            Some(PendingExplicitLoad { request_id: request_id.clone(), started: Instant::now() });
        self.explicit_load_progress =
            self.begin_progress("jabar", "loading the requested symbol index");
        let tx = self.explicit_load_tx.clone();
        let timer = crate::bench::start();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
                Err(RequestError::new(
                    ErrorCode::InternalError,
                    "index loading worker panicked".to_owned(),
                ))
            });
            let fields = match &result {
                Ok(generation) => crate::bench::Fields {
                    generation: Some(revision),
                    shards: Some(generation.index.shard_count()),
                    definitions: Some(generation.index.definition_count()),
                    references: Some(generation.index.reference_count()),
                    occurrences: Some(generation.index.occurrence_count()),
                    outcome: Some("ok"),
                    ..Default::default()
                },
                Err(_) => crate::bench::Fields {
                    generation: Some(revision),
                    outcome: Some("error"),
                    ..Default::default()
                },
            };
            crate::bench::finish("explicit_load.build", timer, fields);
            let _ = tx.send(ExplicitLoadResult { request_id, revision, result });
        });
        Ok(())
    }

    fn on_explicit_load_result(&mut self, result: ExplicitLoadResult) {
        self.state.explicit_load_running = false;
        let Some(pending) = self.explicit_load.as_ref() else {
            self.retire_explicit_result(result.result);
            self.schedule_queued_refresh();
            return;
        };
        if pending.request_id != result.request_id {
            self.retire_explicit_result(result.result);
            self.schedule_queued_refresh();
            return;
        }
        let pending = self.explicit_load.take().expect("matched pending load");
        let progress = self.explicit_load_progress.take();
        self.end_progress(progress);

        if result.revision != self.refresh_revision {
            self.retire_explicit_result(result.result);
            self.state.telemetry.record(telemetry::QueryRecord::new(
                telemetry::Op::IndexBuild,
                telemetry::Outcome::Cancelled,
                pending.started.elapsed(),
            ));
            self.send(
                Response::new_err(
                    pending.request_id,
                    ErrorCode::ContentModified as i32,
                    "workspace changed while the index was loading; retry the request".to_owned(),
                )
                .into(),
            );
            self.schedule_queued_refresh();
            return;
        }

        match result.result {
            Ok(generation) => {
                let ExplicitGeneration { path, index, shards, provenance, watcher, observations } =
                    generation;
                let shard_count = index.shard_count();
                let definitions = index.definition_count();
                self.cache = None;
                self.cache_hit = false;
                self.index_dir = Some(path.clone());
                self.publish_generation(
                    CompilerGeneration::Memory(index, shards, provenance),
                    observations,
                    true,
                );
                self.install_watcher(watcher);
                tracing::info!(shards = shard_count, definitions, path = %path, "index loaded");
                let outcome = if definitions == 0 {
                    telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch }
                } else {
                    telemetry::Outcome::answered(definitions)
                };
                self.state.telemetry.record(telemetry::QueryRecord::new(
                    telemetry::Op::IndexBuild,
                    outcome,
                    pending.started.elapsed(),
                ));
                self.send(
                    Response::new_ok(
                        pending.request_id,
                        serde_json::json!({ "shards": shard_count, "definitions": definitions }),
                    )
                    .into(),
                );
            }
            Err(err) => {
                self.state.telemetry.record(telemetry::QueryRecord::new(
                    telemetry::Op::IndexBuild,
                    telemetry::Outcome::Failed { failure: telemetry::Failure::Io },
                    pending.started.elapsed(),
                ));
                tracing::warn!(%err, "request failed");
                self.send(
                    Response::new_err(pending.request_id, err.code as i32, err.message).into(),
                );
            }
        }
        self.schedule_queued_refresh();
    }

    fn retire_explicit_result(&self, result: Result<ExplicitGeneration, RequestError>) {
        if let Ok(generation) = result {
            self.retire_index(Arc::from(generation.index));
        }
    }

    fn cancel_explicit_load(&mut self, message: &str) {
        let Some(pending) = self.explicit_load.take() else { return };
        self.refresh_revision = self.refresh_revision.wrapping_add(1);
        let progress = self.explicit_load_progress.take();
        self.end_progress(progress);
        self.state.telemetry.record(telemetry::QueryRecord::new(
            telemetry::Op::IndexBuild,
            telemetry::Outcome::Cancelled,
            pending.started.elapsed(),
        ));
        self.send(
            Response::new_err(
                pending.request_id,
                ErrorCode::RequestCanceled as i32,
                message.to_owned(),
            )
            .into(),
        );
    }

    fn schedule_queued_refresh(&mut self) {
        if self.refresh_again {
            self.refresh_again = false;
            if self.refresh_intent != RefreshIntent::AwaitingBuild {
                self.schedule_index_refresh(false, !self.state.has_index());
            }
        }
    }

    /// Re-establishes per-file correspondence after installing a generation.
    ///
    /// Closed files now match the build by construction. Open buffers remain
    /// stale when they differ from disk, since the build could not have seen
    /// those unsaved bytes.
    fn refresh_document_freshness(&mut self) {
        self.session.stale_documents = self
            .session
            .documents
            .iter()
            .filter_map(|(path, document)| {
                let abs = path.as_real()?;
                let matches_disk = self.disk_source(abs).is_some_and(|disk| disk == document.text);
                (!matches_disk).then(|| path.clone())
            })
            .collect();
    }
}

impl QueryContext<'_> {
    fn dispatch(&mut self, request: Request) -> Result<serde_json::Value, RequestError> {
        #[cfg(feature = "native-semantic")]
        if matches!(
            request.method.as_str(),
            "textDocument/definition"
                | "textDocument/hover"
                | "textDocument/references"
                | "jabar/references"
        ) && !self.state.has_compiler()
        {
            let operation = match request.method.as_str() {
                "textDocument/definition" => "definition",
                "textDocument/hover" => "hover",
                _ => "references",
            };
            if request.method == REFERENCES_REQUEST
                && self.state.config.index.native.semantic_engine.as_deref() == Some("ristretto")
            {
                let mut params = request.params;
                if !params.is_object() {
                    return Err(RequestError::new(
                        ErrorCode::InvalidParams,
                        "expected an object".into(),
                    ));
                }
                params["operation"] = serde_json::json!("references");
                let mut result = self.extended(params)?;
                if result["status"] == "cursor_expired" {
                    return Err(RequestError::new(
                        ErrorCode::ContentModified,
                        "reference cursor expired".into(),
                    ));
                }
                result["locations"] = result["results"].take();
                return Ok(result);
            }
            if let Some(answer) = self.native_answer(&request.params, operation)? {
                return Ok(answer.value);
            }
        }
        match request.method.as_str() {
            "jabar/query" | "jabar/explain" => self.extended(request.params),
            "jabar/symbols"
            | "jabar/incomingCalls"
            | "jabar/outgoingCalls"
            | "jabar/implementations" => {
                let mut params = request.params;
                let operation = match request.method.as_str() {
                    "jabar/symbols" => "symbol",
                    "jabar/incomingCalls" => "callers",
                    "jabar/outgoingCalls" => "callees",
                    _ => "implementation",
                };
                if !params.is_object() {
                    return Err(RequestError::new(
                        ErrorCode::InvalidParams,
                        "expected object".into(),
                    ));
                }
                params["operation"] = serde_json::json!(operation);
                self.extended(params)
            }
            "jabar/coverage" => self.coverage_report(request.params),
            lsp_types::request::WorkspaceSymbolRequest::METHOD => self
                .workspace_symbol(request.params, handlers::SEARCH_LIMIT)
                .and_then(|result| Ok(serde_json::to_value(result.symbols)?)),
            lsp_types::request::GotoDefinition::METHOD => self.goto_definition(request.params),
            lsp_types::request::References::METHOD => {
                self.find_references(request.params, false).map(|(value, _)| value)
            }
            REFERENCES_REQUEST => {
                self.find_references(request.params, true).map(|(value, _)| value)
            }
            lsp_types::request::HoverRequest::METHOD => self.hover(request.params),
            lsp_types::request::GotoImplementation::METHOD => {
                self.goto_implementation(request.params)
            }
            lsp_types::request::DocumentSymbolRequest::METHOD => {
                self.document_symbols(request.params).map(|(value, _)| value)
            }
            lsp_types::request::CallHierarchyPrepare::METHOD => {
                self.prepare_call_hierarchy(request.params)
            }
            lsp_types::request::CallHierarchyIncomingCalls::METHOD => self
                .call_hierarchy(
                    request.params,
                    CallDirection::Incoming,
                    0..handlers::CALL_HIERARCHY_LIMIT,
                )
                .map(|(value, _)| value),
            lsp_types::request::CallHierarchyOutgoingCalls::METHOD => self
                .call_hierarchy(
                    request.params,
                    CallDirection::Outgoing,
                    0..handlers::CALL_HIERARCHY_LIMIT,
                )
                .map(|(value, _)| value),
            // Refusing loudly matters: silently returning null would look to a
            // client like a successful empty answer.
            unknown => Err(RequestError::new(
                ErrorCode::MethodNotFound,
                format!("`{unknown}` is not implemented"),
            )),
        }
    }

    #[cfg(feature = "native-semantic")]
    fn native_answer(
        &self,
        params: &serde_json::Value,
        operation: &str,
    ) -> Result<Option<crate::semantic::Answer>, RequestError> {
        let Some(source) = &self.state.source else { return Ok(None) };
        if self.state.config.index.native.semantic_engine.as_deref() != Some("ristretto") {
            return Ok(None);
        }
        let doc: lsp_types::TextDocumentPositionParams = serde_json::from_value(params.clone())?;
        let Some((root, path)) = self.resolve_query(&doc.text_document.uri) else {
            return Ok(None);
        };
        let snapshot =
            source.semantic.lock().unwrap().clone().ok_or_else(|| self.state.index_not_ready())?;
        let read = file_reader(&self.session.documents, root);
        for file in snapshot.files() {
            let path = file.path().to_string_lossy();
            if read(&path).as_deref() == Some(file.text.as_str()) {
                continue;
            }
            if paths::workspace::source(Path::new(root.as_str()), &path).as_deref()
                != Some(file.text.as_str())
            {
                source.request_refresh(&path);
            }
            return Err(RequestError::new(
                ErrorCode::ContentModified,
                "Source changed, native analysis is pending".into(),
            ));
        }
        Ok(crate::semantic::query(
            &snapshot,
            Path::new(root.as_str()),
            &path,
            doc.position,
            self.session.encoding,
            operation,
            params["context"]["includeDeclaration"] == true,
        ))
    }

    fn position_view(
        &self,
        relative: &str,
        position: crate::line_index::LinePosition,
        read: &impl Fn(&str) -> Option<String>,
        query: symbol_index::disk::Query,
    ) -> Result<Arc<SymbolIndex>, RequestError> {
        if let Some(hit) = &self.state.sqlite {
            return Ok(Arc::new(handlers::disk_view(
                &hit.index,
                relative,
                position,
                self.session.encoding,
                read,
                query,
            )?));
        }
        self.state.index.clone().ok_or_else(|| self.state.index_not_ready())
    }

    fn goto_definition(
        &mut self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RequestError> {
        let params: lsp_types::GotoDefinitionParams = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
        let doc = params.text_document_position_params;

        let mut guard = self.state.telemetry.start(telemetry::Op::GoToDefinition);
        guard.at_revision(self.revision);

        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            let err = self.refuse(&mut guard, &doc.text_document.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view = self.position_view(
            &relative,
            position,
            &read,
            symbol_index::disk::Query::Declarations,
        )?;
        let index = &view;

        match handlers::goto_definition(
            index,
            &relative,
            position,
            root,
            self.session.encoding,
            &read,
        ) {
            Some(mut found) => {
                found.locations.retain(|location| self.current_location(&location.uri));
                if found.locations.is_empty() {
                    return Ok(serde_json::Value::Null);
                }
                tracing::debug!(symbol = %found.symbol, "resolved definition");
                guard.finish(telemetry::Outcome::answered(found.locations.len()));
                let response = if found.locations.len() == 1 {
                    lsp_types::GotoDefinitionResponse::Scalar(
                        found.locations.into_iter().next().unwrap(),
                    )
                } else {
                    lsp_types::GotoDefinitionResponse::Array(found.locations)
                };
                Ok(serde_json::to_value(response)?)
            }
            None => {
                // Nothing at that position, or a symbol this index does not
                // define -- a JDK or third-party type in a jar no shard covers.
                // Dirty documents were refused before lookup, so this is a
                // truthful absence in the generation being queried.
                guard.finish(telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch });
                Ok(serde_json::Value::Null)
            }
        }
    }

    fn find_references(
        &mut self,
        params: serde_json::Value,
        extended: bool,
    ) -> Result<(serde_json::Value, u64), RequestError> {
        let options = if extended {
            ReferenceOptions::deserialize(&params)
                .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?
        } else {
            ReferenceOptions::default()
        };
        let limit = options.limit.unwrap_or(handlers::REFERENCE_LIMIT);
        if !(1..=handlers::REFERENCE_LIMIT).contains(&limit) {
            return Err(RequestError::new(
                ErrorCode::InvalidParams,
                format!("limit must be between 1 and {}", handlers::REFERENCE_LIMIT),
            ));
        }
        let params: lsp_types::ReferenceParams = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
        let doc = params.text_document_position;
        let include_declaration = params.context.include_declaration;

        let mut guard = self.state.telemetry.start(telemetry::Op::FindReferences);
        guard.at_revision(self.revision);

        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            let err = self.refuse(&mut guard, &doc.text_document.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view =
            self.position_view(&relative, position, &read, symbol_index::disk::Query::References)?;
        let index = &view;

        let mut stale = FxHashSet::default();
        let mut checked = FxHashSet::default();
        let results = handlers::reference_page(
            index,
            &relative,
            position,
            handlers::ReferencePage {
                include_declaration,
                limit,
                after: options.cursor.as_ref().map(|cursor| cursor.ordinal),
            },
            root,
            self.session.encoding,
            &read,
            |path| {
                if checked.insert(path.to_owned())
                    && (self.session.stale_documents.contains(&VfsPath::Real(root.join(path)))
                        || self.provenance.stale(Path::new(root.as_str()), path))
                {
                    stale.insert(path.to_owned());
                }
                !stale.contains(path)
            },
        );
        let root = root.clone();
        drop(read);
        let suppressed = results.as_ref().map_or(0, |r| r.suppressed);
        // The immutable compiler index fixes candidate order. Only the query
        // file and candidate files can alter this page, including suppressed
        // candidates that might become visible again. Reuse the request's
        // cached disk digests so native discovery can proceed independently.
        let mut fingerprint = self.state.reference_cursor_keys.build_hasher();
        if extended
            && (options.cursor.is_some() || results.as_ref().is_some_and(|r| r.next.is_some()))
        {
            let mut paths: Vec<_> = checked.iter().map(String::as_str).collect();
            paths.push(&relative);
            paths.sort_unstable();
            paths.dedup();
            for path in paths {
                let document = VfsPath::Real(root.join(path));
                path.hash(&mut fingerprint);
                stale.contains(path).hash(&mut fingerprint);
                let disk = self.provenance.current(Path::new(root.as_str()), path);
                let overlay = self
                    .session
                    .documents
                    .get(&document)
                    .map(|doc| crate::freshness::Current::from_bytes(doc.text.as_bytes()))
                    .filter(|content| content != &disk);
                disk.hash(&mut fingerprint);
                overlay.hash(&mut fingerprint);
            }
        }
        let changed = fingerprint.finish();
        let mut external = self.state.external_stale.lock().unwrap();
        external.retain(|path| !checked.contains(path));
        external.extend(
            stale
                .into_iter()
                .filter(|p| !self.session.stale_documents.contains(&VfsPath::Real(root.join(p)))),
        );
        drop(external);
        // Bind the ordinal to the exact query and resolved symbol. Use a
        // string for the fingerprint so JSON clients never round a u64.
        let cursor_for = |symbol: &str, ordinal| {
            let tag = self.state.reference_cursor_keys.hash_one((
                &relative,
                doc.position.line,
                doc.position.character,
                include_declaration,
                self.session.encoding == PositionEncoding::Utf8,
                symbol,
                changed,
                ordinal,
            ));
            ReferenceCursor { ordinal, tag: format!("{tag:016x}") }
        };
        if let Some(cursor) = options.cursor
            && results.as_ref().is_none_or(|r| cursor_for(&r.symbol, cursor.ordinal) != cursor)
        {
            guard.mark_failed(telemetry::Failure::BadRequest);
            return Err(RequestError::new(
                ErrorCode::ContentModified,
                "reference cursor expired or query changed, restart without cursor".to_owned(),
            ));
        }
        let (symbol, locations, total, next) = match results {
            Some(results) => {
                guard.finish(results.outcome());
                (results.symbol, results.locations, results.total, results.next)
            }
            None => {
                guard.finish(telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch });
                (String::new(), Vec::new(), 0, None)
            }
        };
        if !extended {
            return Ok((serde_json::to_value(locations)?, changed));
        }
        let next_cursor = next.map(|ordinal| cursor_for(&symbol, ordinal));
        Ok((
            serde_json::json!({
                "symbol": symbol,
                "staleResultsSuppressed": suppressed,
                "status": if symbol.is_empty() {"unresolved"}else if total==0 && suppressed>0 {"stale"}else if total==0 {"no_match"}else{"resolved"},
                "returned": locations.len(),
                "total": total,
                "truncated": locations.len() < total,
                "nextCursor": next_cursor,
                "locations": locations,
            }),
            changed,
        ))
    }

    fn hover(&mut self, params: serde_json::Value) -> Result<serde_json::Value, RequestError> {
        let params: lsp_types::HoverParams = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
        let doc = params.text_document_position_params;

        let mut guard = self.state.telemetry.start(telemetry::Op::Hover);
        guard.at_revision(self.revision);

        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            let err = self.refuse(&mut guard, &doc.text_document.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view = self.position_view(
            &relative,
            position,
            &read,
            symbol_index::disk::Query::Declarations,
        )?;
        let index = &view;

        match handlers::hover_with_source(index, &relative, position, self.session.encoding, &read)
        {
            Some((hover, defined_in)) => {
                // The tooltip is the definition's signature and documentation,
                // which live in that file, not necessarily the cursor's.
                if defined_in != relative {
                    self.require_current_document(&mut guard, &defined_in, root)?;
                }
                guard.finish(telemetry::Outcome::answered(1));
                Ok(serde_json::to_value(hover)?)
            }
            None => {
                guard.finish(telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch });
                Ok(serde_json::Value::Null)
            }
        }
    }

    fn goto_implementation(
        &mut self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RequestError> {
        let params: lsp_types::request::GotoImplementationParams =
            serde_json::from_value(params)
                .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
        let doc = params.text_document_position_params;

        let mut guard = self.state.telemetry.start(telemetry::Op::GoToImplementation);
        guard.at_revision(self.revision);

        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            let err = self.refuse(&mut guard, &doc.text_document.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view = self.position_view(
            &relative,
            position,
            &read,
            symbol_index::disk::Query::Implementations,
        )?;
        let index = &view;

        match handlers::goto_implementation(
            index,
            &relative,
            position,
            root,
            self.session.encoding,
            &read,
        ) {
            Some(mut locations) if !locations.is_empty() => {
                locations.retain(|location| self.current_location(&location.uri));
                guard.finish(telemetry::Outcome::answered(locations.len()));
                Ok(serde_json::to_value(lsp_types::GotoDefinitionResponse::Array(locations))?)
            }
            // A concrete class with no subtypes genuinely has no
            // implementations, which is a truthful empty rather than a failure.
            _ => {
                guard.finish(telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch });
                Ok(serde_json::to_value(Vec::<lsp_types::Location>::new())?)
            }
        }
    }

    fn document_symbols(
        &mut self,
        params: serde_json::Value,
    ) -> Result<(serde_json::Value, bool), RequestError> {
        let params: lsp_types::DocumentSymbolParams = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;

        let mut guard = self.state.telemetry.start(telemetry::Op::DocumentSymbol);
        guard.at_revision(self.revision);

        // Resolve to owned values first: parsing needs `&mut self`, and a
        // borrow of the index would still be alive otherwise.
        let (root, relative) = {
            let Some((root, relative)) = self.resolve_outline(&params.text_document.uri) else {
                let err = self.refuse(&mut guard, &params.text_document.uri);
                return Err(err);
            };
            (root.clone(), relative)
        };

        // The client's buffer is the truth for an open file, and the index
        // describes the tree as of the last build. Parsing what the client
        // holds is both more current and the only way to see a file that was
        // never built.
        let path = VfsPath::Real(root.join(&relative));
        let live = if let Some(doc) = self.session.documents.get(&path) {
            Some(self.overlay.parse(&relative, &doc.text))
        } else if self.state.direct_outline()
            || self.session.stale_documents.contains(&path)
            || self.provenance.stale(Path::new(root.as_str()), &relative)
            || (self.state.source.is_some()
                && (!self.state.observations.contains(&relative) || !self.state.has_compiler()))
        {
            // A saved, closed file remains newer than the index. Failure to
            // read it still shadows old declarations rather than reviving them.
            Some(
                paths::workspace::source(Path::new(root.as_str()), &relative)
                    .map(|text| self.overlay.parse(&relative, &text))
                    .unwrap_or_default(),
            )
        } else {
            None
        };

        let source = live.is_some();
        let live = match (live, self.state.sqlite.as_ref()) {
            (None, Some(hit)) => Some(hit.index.outline(&relative)?),
            (live, _) => live,
        };
        let read = file_reader(&self.session.documents, &root);
        let symbols = match &live {
            Some(defs) => {
                let borrowed: Vec<&symbol_index::Definition> = defs.iter().collect();
                handlers::document_symbols_from(&borrowed, &relative, self.session.encoding, &read)
            }
            // Only a closed file may fall back to the built index. An empty or
            // temporarily unparseable open buffer is still authoritative.
            None => handlers::document_symbols(
                self.state.index.as_deref().expect("memory backend"),
                &relative,
                self.session.encoding,
                &read,
            ),
        };

        if symbols.is_empty() {
            // A file the index does not cover -- not yet built, or not Java.
            // That is not "this file declares nothing", so say which it is.
            guard.finish(telemetry::Outcome::Empty {
                reason: telemetry::EmptyReason::FileNotIndexed,
            });
        } else {
            guard.finish(telemetry::Outcome::answered(symbols.len()));
        }
        Ok((serde_json::to_value(lsp_types::DocumentSymbolResponse::Nested(symbols))?, source))
    }

    /// Refuses a positional query when its coordinates refer to newer source.
    fn current_location(&self, uri: &lsp_types::Url) -> bool {
        self.resolve_query(uri).is_some_and(|(root, path)| {
            !self.session.stale_documents.contains(&VfsPath::Real(root.join(&path)))
                && !self.provenance.stale(Path::new(root.as_str()), &path)
        })
    }

    fn require_current_document(
        &self,
        guard: &mut telemetry::InFlight<'_>,
        relative: &str,
        root: &AbsPathBuf,
    ) -> Result<(), RequestError> {
        let path = VfsPath::Real(root.join(relative));
        let provenance = self.provenance.evidence(Path::new(root.as_str()), relative).provenance;
        if !self.session.stale_documents.contains(&path) && !provenance.known_stale() {
            return Ok(());
        }

        guard.mark_stale(true);
        guard.mark_failed(telemetry::Failure::IndexUnavailable);
        // Say which kind of evidence condemned the file: a compiler mismatch is
        // proof the index describes other bytes, not merely a later edit.
        let cause = if provenance == crate::freshness::Provenance::CompilerInputMismatch {
            "Source content differs from the compiler input"
        } else {
            "changed after the symbol index was built"
        };
        Err(RequestError::new(
            ErrorCode::ContentModified,
            format!("`{relative}`: {cause}; rebuild the index before running a positional query"),
        ))
    }

    fn prepare_call_hierarchy(
        &mut self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RequestError> {
        let params: lsp_types::CallHierarchyPrepareParams = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;
        let doc = params.text_document_position_params;

        let mut guard = self.state.telemetry.start(telemetry::Op::PrepareCallHierarchy);
        guard.at_revision(self.revision);

        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            let err = self.refuse(&mut guard, &doc.text_document.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view = self.position_view(
            &relative,
            position,
            &read,
            symbol_index::disk::Query::Declarations,
        )?;
        let index = &view;

        match handlers::prepare_call_hierarchy(
            index,
            &relative,
            position,
            root,
            self.session.encoding,
            &read,
        ) {
            Some(item) => {
                guard.finish(telemetry::Outcome::answered(1));
                Ok(serde_json::to_value(vec![item])?)
            }
            None => {
                // Not on a callable, or on one the index does not define. LSP
                // wants null rather than an empty array to mean "no hierarchy
                // starts here".
                guard.finish(telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch });
                Ok(serde_json::Value::Null)
            }
        }
    }

    fn call_hierarchy(
        &mut self,
        params: serde_json::Value,
        direction: CallDirection,
        page: std::ops::Range<usize>,
    ) -> Result<(serde_json::Value, usize), RequestError> {
        // Both directions carry the same item; only the method name differs.
        #[derive(serde::Deserialize)]
        struct Params {
            item: lsp_types::CallHierarchyItem,
        }
        let params: Params = serde_json::from_value(params)
            .map_err(|err| RequestError::new(ErrorCode::InvalidParams, err.to_string()))?;

        let op = match direction {
            CallDirection::Incoming => telemetry::Op::IncomingCalls,
            CallDirection::Outgoing => telemetry::Op::OutgoingCalls,
        };
        let mut guard = self.state.telemetry.start(op);
        guard.at_revision(self.revision);

        if !self.state.has_compiler() {
            return Err(self.state.index_not_ready());
        }
        let Some((root, relative)) = self.resolve_query(&params.item.uri) else {
            let err = self.refuse(&mut guard, &params.item.uri);
            return Err(err);
        };
        self.require_current_document(&mut guard, &relative, root)?;
        // The symbol was stashed at prepare time. A client that fabricates an
        // item, or replays one from a previous session, will not have it.
        let Some(site) = handlers::call_item_site(&params.item) else {
            guard.mark_failed(telemetry::Failure::BadRequest);
            return Err(RequestError::new(
                ErrorCode::InvalidParams,
                "the call hierarchy item did not come from `prepareCallHierarchy`".to_owned(),
            ));
        };
        let invalid_site = || {
            RequestError::new(
                ErrorCode::InvalidParams,
                "the call hierarchy declaration is not in the current index".into(),
            )
        };
        if site.path != relative {
            return Err(invalid_site());
        }
        let read = file_reader(&self.session.documents, root);
        let mut include = |path: &str| {
            !self.provenance.stale(Path::new(root.as_str()), path)
                && !self.session.stale_documents.contains(&VfsPath::Real(root.join(path)))
        };
        let (value, total) = match direction {
            CallDirection::Incoming => {
                let (groups, total) = if let Some(hit) = &self.state.sqlite {
                    hit.index
                        .incoming_page(&site.symbol, &site.path, site.range, page, &mut include)?
                        .ok_or_else(invalid_site)?
                } else {
                    let index = self.state.index.as_deref().expect("active backend");
                    index
                        .definition_site(&site.symbol, &site.path, site.range)
                        .ok_or_else(invalid_site)?;
                    index.incoming_page(&site.symbol, page, &mut include)
                };
                let calls = handlers::format_callers(groups, root, self.session.encoding, &read);
                (serde_json::to_value(calls)?, total)
            }
            CallDirection::Outgoing => {
                let view = self
                    .state
                    .sqlite
                    .as_ref()
                    .map(|hit| hit.index.outgoing_view(&site.symbol, &site.path, site.range))
                    .transpose()?;
                let index = view.as_ref().or(self.state.index.as_deref()).expect("active backend");
                index
                    .definition_site(&site.symbol, &site.path, site.range)
                    .ok_or_else(invalid_site)?;
                let (calls, total) = handlers::callees_page(
                    index,
                    &site,
                    root,
                    self.session.encoding,
                    &read,
                    page,
                    &mut include,
                );
                (serde_json::to_value(calls)?, total)
            }
        };
        guard.finish(count_outcome(value.as_array().map_or(0, Vec::len)));
        Ok((value, total))
    }

    /// The workspace root and relative path for a query with an active index.
    ///
    /// `None` when there is no index, or the URI is not a real path under the
    /// workspace. The caller turns that into a refusal rather than an empty
    /// answer.
    fn resolve_query(&self, uri: &lsp_types::Url) -> Option<(&AbsPathBuf, String)> {
        if !self.state.has_index() {
            return None;
        }
        self.resolve_outline(uri)
    }

    fn resolve_outline(&self, uri: &lsp_types::Url) -> Option<(&AbsPathBuf, String)> {
        if !self.state.has_index() && !self.state.direct_outline() {
            return None;
        }
        let root = self.state.workspace_root.as_ref()?;
        let path = uri::vfs_path(uri).ok()?;
        let abs = path.as_real()?.clone();
        let relative = abs.strip_prefix(root)?.as_str().to_owned();
        paths::workspace::relative(Path::new(&relative)).then_some((root, relative))
    }

    /// Records the refusal and builds the error the client sees.
    fn refuse(&self, guard: &mut telemetry::InFlight<'_>, uri: &lsp_types::Url) -> RequestError {
        if !self.state.has_index() && !self.state.direct_outline() {
            guard.mark_failed(telemetry::Failure::IndexUnavailable);
            self.state.index_not_ready()
        } else {
            guard.mark_failed(telemetry::Failure::BadRequest);
            RequestError::new(
                ErrorCode::InvalidParams,
                format!("`{uri}` is not a file inside the workspace"),
            )
        }
    }
}

impl Server {
    /// Begins watching the shards and the workspace's git state.
    ///
    /// Failing to watch is not failing to serve: the index is loaded and every
    /// query still works, it just will not notice a rebuild. Worth a warning,
    /// not an error.
    fn start_watching(&mut self, index_dir: Option<&str>) {
        let index_dir = index_dir.map(paths::Utf8Path::new).and_then(paths::AbsPath::try_new);
        let timer = crate::bench::start();
        let spawned = FileWatcher::spawn(index_dir, self.state.workspace_root.as_deref());
        crate::bench::finish(
            "watcher.start",
            timer,
            crate::bench::Fields {
                outcome: Some(if spawned.is_ok() { "ok" } else { "error" }),
                ..Default::default()
            },
        );
        match spawned {
            Ok(watcher) => {
                tracing::debug!(?index_dir, "watching for index changes");
                self.watcher = Some(watcher);
            }
            Err(err) => tracing::warn!(%err, "not watching for changes; reloads must be manual"),
        }
    }

    fn on_notification(&mut self, notification: Notification) {
        use lsp_types::notification::{
            DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
        };

        let method = notification.method.clone();
        if method == "$/cancelRequest" {
            if let Some(id) = notification.params.get("id")
                && let Ok(id) = serde_json::from_value::<RequestId>(id.clone())
                && let Some(pos) = self.pending_startup_requests.iter().position(|r| r.id == id)
            {
                self.pending_startup_requests.remove(pos);
                self.send(
                    Response::new_err(
                        id,
                        ErrorCode::RequestCanceled as i32,
                        "request cancelled while waiting for the index".to_owned(),
                    )
                    .into(),
                );
            }
            return;
        }
        let handled = std::panic::catch_unwind(AssertUnwindSafe(|| {
            match method.as_str() {
                DidOpenTextDocument::METHOD => self
                    .extract(notification, |this, p: lsp_types::DidOpenTextDocumentParams| {
                        this.did_open(p)
                    }),
                DidChangeTextDocument::METHOD => self
                    .extract(notification, |this, p: lsp_types::DidChangeTextDocumentParams| {
                        this.did_change(p)
                    }),
                DidCloseTextDocument::METHOD => self
                    .extract(notification, |this, p: lsp_types::DidCloseTextDocumentParams| {
                        this.did_close(p)
                    }),
                DidSaveTextDocument::METHOD => self
                    .extract(notification, |this, p: lsp_types::DidSaveTextDocumentParams| {
                        this.did_save(p)
                    }),
                // Notifications get no response, so an unknown one is only worth
                // a log line -- but it is worth one, since a silently ignored
                // `didChange` looks exactly like a client that stopped typing.
                other => tracing::debug!(method = other, "ignoring notification"),
            }
        }));
        if handled.is_err() {
            tracing::error!(method, "notification handler panicked");
        }
    }

    /// Deserializes a notification's params and runs `f`, logging rather than
    /// failing when the client sends something unexpected.
    fn extract<P: serde::de::DeserializeOwned>(
        &mut self,
        notification: Notification,
        f: impl FnOnce(&mut Server, P),
    ) {
        let method = notification.method.clone();
        match serde_json::from_value::<P>(notification.params) {
            Ok(params) => f(self, params),
            Err(err) => tracing::warn!(%method, %err, "malformed notification params"),
        }
    }

    fn disk_source(&self, abs: &AbsPath) -> Option<String> {
        let root = self.state.workspace_root.as_ref()?;
        let relative = abs.strip_prefix(root)?;
        paths::workspace::source(Path::new(root.as_str()), relative.as_str())
    }

    fn did_open(&mut self, params: lsp_types::DidOpenTextDocumentParams) {
        let doc = params.text_document;
        let Some(path) = Self::resolve(&doc.uri) else { return };

        let differs_from_disk = path
            .as_real()
            .and_then(|abs| self.disk_source(abs))
            .is_none_or(|disk| disk != doc.text);
        if differs_from_disk {
            self.session.stale_documents.insert(path.clone());
        }

        if self.session.documents.open(path.clone(), doc.version, doc.text.clone()).is_some() {
            tracing::warn!(uri = %doc.uri, "didOpen for an already-open document");
        }
        self.record_vfs_contents(path, Some(doc.text.into_bytes()));
        // At info, because "did the server even see my file" is the first
        // question anyone asks, and a debug-level answer means turning the log
        // up and reproducing.
        tracing::info!(
            uri = %doc.uri,
            indexed = self.state.has_index(),
            open = self.session.documents.len(),
            "opened"
        );
    }

    fn did_change(&mut self, params: lsp_types::DidChangeTextDocumentParams) {
        let Some(path) = Self::resolve(&params.text_document.uri) else { return };

        let version = params.text_document.version;
        let Some(text) = self.session.documents.apply_changes(
            &path,
            version,
            &params.content_changes,
            self.session.encoding,
        ) else {
            tracing::warn!(uri = %params.text_document.uri, "didChange for a document that is not open");
            return;
        };
        let bytes = text.as_bytes().to_vec();
        if self.record_vfs_contents(path.clone(), Some(bytes)) {
            self.session.stale_documents.insert(path);
        }
    }

    fn did_save(&mut self, params: lsp_types::DidSaveTextDocumentParams) {
        let relative =
            self.query().resolve_query(&params.text_document.uri).map(|(_, relative)| relative);
        if let (Some(source), Some(relative)) = (&self.state.source, relative) {
            source.request_refresh(&relative);
        }
    }

    fn did_close(&mut self, params: lsp_types::DidCloseTextDocumentParams) {
        let Some(path) = Self::resolve(&params.text_document.uri) else { return };

        if self.session.documents.close(&path).is_none() {
            tracing::warn!(uri = %params.text_document.uri, "didClose for a document that was not open");
            return;
        }
        // The client's copy is gone, so disk is authoritative again. Leaving the
        // in-memory text in the VFS would keep serving edits the user discarded.
        let on_disk = path.as_real().and_then(|abs| self.disk_source(abs)).map(String::into_bytes);
        self.record_vfs_contents(path, on_disk);
        // Logged at the same level as `opened`, because without it the open
        // count appears to fall between two consecutive opens.
        tracing::info!(
            uri = %params.text_document.uri,
            open = self.session.documents.len(),
            "closed"
        );
    }

    /// Resolves a client URI, logging and skipping anything unusable.
    fn resolve(url: &lsp_types::Url) -> Option<VfsPath> {
        match uri::vfs_path(url) {
            Ok(path) => Some(path),
            Err(err) => {
                tracing::debug!(%url, %err, "ignoring document");
                None
            }
        }
    }

    /// Updates VFS identity/revision while releasing the unused change payload.
    ///
    /// No database consumes these batches yet. Retaining them kept one complete
    /// byte buffer for every file visited during the session. Freshness is
    /// tracked explicitly in `stale_documents` instead.
    fn record_vfs_contents(&mut self, path: VfsPath, contents: Option<Vec<u8>>) -> bool {
        let changed = self.vfs.set_file_contents(path, contents);
        drop(self.vfs.take_changes());
        changed
    }

    fn status(&self) -> Status {
        self.status_for(&self.session)
    }

    fn status_for(&self, session: &Session) -> Status {
        let (startup_state, startup_error) = self.state.startup.status();
        let stale_count =
            self.state.external_stale.lock().unwrap().len() + session.stale_documents.len();
        Status {
            workspace_root: self.state.workspace_root.as_ref().map(|r| r.as_str().to_owned()),
            build_graph_available: false,
            position_encoding: match session.encoding {
                PositionEncoding::Utf8 => "utf-8",
                PositionEncoding::Utf16 => "utf-16",
            },
            index_loaded: self.state.has_index(),
            mode: self.state.config.index.mode,
            build_coverage: self.state.coverage.as_deref().cloned(),
            native: self.state.source.as_ref().map(SourceIndex::progress),
            semantic_engine: if cfg!(feature = "native-semantic")
                && self.state.config.index.native.semantic_engine.as_deref() == Some("ristretto")
                && self.state.source.is_some()
            {
                Some("ristretto")
            } else {
                None
            },
            source_freshness: if stale_count == 0 {
                crate::analysis::Freshness::Unknown
            } else {
                crate::analysis::Freshness::Stale
            },
            compiler_input_manifests: {
                let (accepted, rejected) = self.state.observations.manifests();
                ManifestCounts { accepted, rejected }
            },
            index_backend: if self.state.sqlite.is_some() {
                "sqlite"
            } else if self.state.index.is_some() {
                "memory"
            } else if self.state.source.is_some() {
                "native"
            } else {
                "none"
            },
            definition_index_loaded: self.state.sqlite.is_some(),
            index_loading: self.state.index_loading(),
            startup_state,
            startup_error,
            watching: self.watcher.is_some()
                || self.state.source.as_ref().is_some_and(|source| source.progress().watching),
            compiler_watching: self.watcher.is_some(),
            index_cache_loaded: self.cache_hit,
            shards_verified: self.state.shards_verified,
            shard_refresh_mode: if self.refresh_intent == RefreshIntent::AwaitingBuild {
                "awaiting-build"
            } else if self.cache.is_some() {
                "periodic"
            } else if self.refresh_intent == RefreshIntent::Retry {
                "retry"
            } else if self.watcher.is_some() {
                "watch"
            } else {
                "none"
            },
            output_base: self.state.config.output_base.as_ref().map(|p| p.to_string()),
            index_targets: self.state.config.index.targets.clone(),
            indexed_definitions: self
                .state
                .index
                .as_ref()
                .map(|i| i.definition_count())
                .or_else(|| self.state.sqlite.as_ref().map(|h| h.index.definition_count()))
                .unwrap_or(0),
            open_documents: session.documents.len(),
            stale_documents: stale_count,
            vfs_files: self.vfs.len(),
            vfs_revision: self.vfs.revision().as_u64(),
            pending_changes: self.vfs.has_pending_changes(),
            health: self.state.telemetry.health(),
            telemetry: telemetry::otel::status(),
        }
    }

    fn send(&self, message: Message) {
        // A closed channel means the client is gone; the loop will notice.
        if self.sender.send(message).is_err() {
            tracing::debug!("client channel closed");
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        while let Ok(result) = self.refresh_rx.try_recv() {
            self.retire_refresh_result(result.result);
        }
        while let Ok(result) = self.explicit_load_rx.try_recv() {
            self.retire_explicit_result(result.result);
        }
        while let Ok(result) = self.startup_rx.try_recv() {
            self.retire_startup_outcome(result.outcome);
        }
        if let Some(index) = self.state.index.take() {
            self.retire_index(index);
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestCounts {
    pub accepted: usize,
    pub rejected: usize,
}

/// The payload of [`STATUS_REQUEST`].
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub workspace_root: Option<String>,
    pub build_graph_available: bool,
    pub position_encoding: &'static str,
    pub index_loaded: bool,
    pub mode: Mode,
    pub build_coverage: Option<build_model::BuildCoverage>,
    pub native: Option<crate::source::Progress>,
    pub semantic_engine: Option<&'static str>,
    pub source_freshness: crate::analysis::Freshness,
    /// Compiler input manifests accepted and rejected for the loaded shards.
    /// Without an accepted manifest no file can be compiler-verified.
    pub compiler_input_manifests: ManifestCounts,
    pub index_backend: &'static str,
    /// Legacy availability flag for the verified SQLite generation.
    pub definition_index_loaded: bool,
    pub index_loading: bool,
    pub startup_state: &'static str,
    pub startup_error: Option<String>,
    /// At least one watcher is registered. See native.watching and compilerWatching.
    pub watching: bool,
    pub compiler_watching: bool,
    /// True when startup loaded the persisted built-index snapshot.
    pub index_cache_loaded: bool,
    /// Whether the snapshot was compared with the current shard metadata.
    /// This says nothing about whether sources have been rebuilt.
    pub shards_verified: bool,
    pub shard_refresh_mode: &'static str,
    /// `null` when sharing the workspace's default output base.
    pub output_base: Option<String>,
    pub index_targets: Vec<String>,
    pub indexed_definitions: usize,
    pub open_documents: usize,
    pub stale_documents: usize,
    pub vfs_files: usize,
    pub vfs_revision: u64,
    /// True when an unconsumed VFS payload remains. The server currently drains
    /// these after every edit because no database consumes them yet.
    pub pending_changes: bool,
    pub health: telemetry::Health,
    /// OpenTelemetry export state. Counters and fixed codes only.
    pub telemetry: telemetry::otel::Status,
}

#[cfg(test)]
mod startup_cache_tests {
    use super::*;
    use protobuf::Message as _;
    use symbol_index::{Definition, PositionEncoding as IndexEncoding, Range, SymbolKind};

    fn test_index() -> SymbolIndex {
        let mut index = SymbolIndex::default();
        index.insert(Definition {
            symbol: "java Foo#".into(),
            name: "Foo".into(),
            kind: SymbolKind::Class,
            path: "src/Foo.java".into(),
            range: Range { start_line: 0, start_col: 0, end_line: 0, end_col: 3 },
            encoding: IndexEncoding::Utf16,
            implements: Vec::new(),
            documentation: Vec::new(),
            signature: String::new(),
            enclosing: None,
        });
        index
    }

    fn server() -> Server {
        let (connection, _client) = Connection::memory();
        Server::new(connection.sender, PositionEncoding::Utf16, None)
    }

    fn server_at(root: &Path) -> Server {
        let (connection, _client) = Connection::memory();
        let root = AbsPathBuf::try_from(root.to_str().expect("UTF-8 test path")).unwrap();
        Server::new(connection.sender, PositionEncoding::Utf16, Some(root))
    }

    #[test]
    fn direct_outline_rejects_outside_paths_even_before_source_discovery() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let uri = lsp_types::Url::from_file_path(outside.path().join("Outside.java")).unwrap();
        let mut server = server_at(root.path());
        server.state.startup = Startup::Loading;
        let error = server
            .query()
            .document_symbols(serde_json::json!({"textDocument":{"uri":uri}}))
            .unwrap_err();
        assert_eq!(error.code as i32, ErrorCode::InvalidParams as i32);
    }

    #[test]
    fn sqlite_serves_queued_definition_refuses_dirty_file_and_recovers_read_failure() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("bazel-bin");
        std::fs::create_dir(&dir).unwrap();
        let source = root.join("Foo.java");
        std::fs::write(&source, "class Foo {}\n").unwrap();
        let mut occurrence = scip::types::Occurrence::new();
        occurrence.symbol = "java Foo#".into();
        occurrence.range = vec![0, 6, 9];
        occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
        let mut doc = scip::types::Document::new();
        doc.relative_path = "Foo.java".into();
        doc.occurrences.push(occurrence);
        let mut shard = scip::types::Index::new();
        shard.documents.push(doc);
        let mut index = SymbolIndex::default();
        assert!(index.add_shard(&shard.write_to_bytes().unwrap(), "fixture"));
        let key = CacheKey::new(root, &dir, &Config::default()).unwrap();
        index_cache::store_definitions(root, &dir, &key, &[], &index, || true).unwrap();
        let hit = index_cache::load_definitions(root, &dir, &key).unwrap().unwrap();
        let (connection, client) = Connection::memory();
        let abs = AbsPathBuf::try_from(root.to_str().unwrap()).unwrap();
        let mut server = Server::new(connection.sender, PositionEncoding::Utf16, Some(abs));
        server.state.startup = Startup::Loading;
        server.refresh_revision = 7;
        let source_uri = lsp_types::Url::from_file_path(&source).unwrap();
        let params = serde_json::json!({"textDocument":{"uri":source_uri},"position":{"line":0,"character":7}});
        server.on_request(Request::new(
            RequestId::from(1),
            "textDocument/definition".into(),
            params.clone(),
        ));
        assert!(client.receiver.try_recv().is_err());
        server.on_startup_result(StartupResult {
            coverage: None,
            observations: Observations::default(),
            revision: 7,
            outcome: StartupOutcome::Sqlite { hit: Box::new(hit), watcher: Err("fixture".into()) },
        });
        let Message::Response(answer) = client.receiver.try_recv().unwrap() else { panic!() };
        assert!(answer.error.is_none());
        assert_eq!(answer.result.unwrap()["uri"], source_uri.as_str());
        assert!(server.state.index.is_none());
        assert!(server.status().definition_index_loaded);

        server
            .session
            .stale_documents
            .insert(VfsPath::Real(AbsPathBuf::try_from(source.to_str().unwrap()).unwrap()));
        server.on_request(Request::new(
            RequestId::from(2),
            "textDocument/definition".into(),
            params,
        ));
        let Message::Response(answer) = client.receiver.try_recv().unwrap() else { panic!() };
        assert_eq!(answer.error.unwrap().code, ErrorCode::ContentModified as i32);

        {
            server.session.stale_documents.clear();
            let cache = root.join(".jabar/index/definitions");
            let generation = std::fs::read_to_string(cache.join("CURRENT")).unwrap();
            let connection = rusqlite::Connection::open(symbol_index::disk::piece_path(
                &cache.join(generation.trim()).join("pieces"),
                0,
            ))
            .unwrap();
            connection.execute_batch("DROP TABLE files").unwrap();
            drop(connection);
            let params = serde_json::json!({"textDocument":{"uri":source_uri},"position":{"line":0,"character":7}});
            server.on_request(Request::new(
                RequestId::from(3),
                "textDocument/definition".into(),
                params,
            ));
            assert!(server.state.sqlite.is_none());
            let Message::Response(answer) = client.receiver.try_recv().unwrap() else { panic!() };
            assert!(answer.error.is_some());
            assert!(server.state.refresh_running);
        }
    }

    #[test]
    fn startup_queries_wait_then_receive_a_result_or_failure() {
        let temp = tempfile::tempdir().unwrap();
        let (connection, client) = Connection::memory();
        let root = AbsPathBuf::try_from(temp.path().to_str().unwrap()).unwrap();
        let mut server = Server::new(connection.sender, PositionEncoding::Utf16, Some(root));
        server.state.startup = Startup::Loading;
        server.on_request(Request::new(
            RequestId::from(1),
            "workspace/symbol".into(),
            serde_json::json!({"query":"Foo"}),
        ));
        assert!(client.receiver.try_recv().is_err());
        server.state.index = Some(Arc::new(test_index()));
        server.state.startup = Startup::NoIndex;
        server.finish_startup_requests();
        let Message::Response(response) = client.receiver.try_recv().unwrap() else { panic!() };
        assert_eq!(response.id, RequestId::from(1));
        assert!(!response.result.unwrap().as_array().unwrap().is_empty());

        server.state.index = None;
        server.state.startup = Startup::Loading;
        server.on_request(Request::new(
            RequestId::from(2),
            "workspace/symbol".into(),
            serde_json::json!({"query":"Foo"}),
        ));
        server.state.startup = Startup::NoIndex;
        server.finish_startup_requests();
        let Message::Response(response) = client.receiver.try_recv().unwrap() else { panic!() };
        assert!(response.error.unwrap().message.contains("no symbol index"));
    }

    #[test]
    fn queued_startup_request_can_be_cancelled() {
        let (connection, client) = Connection::memory();
        let mut server = Server::new(connection.sender, PositionEncoding::Utf16, None);
        server.state.startup = Startup::Loading;
        server.on_request(Request::new(
            RequestId::from(1),
            "workspace/symbol".into(),
            serde_json::json!({"query":"Foo"}),
        ));
        server.on_notification(Notification::new(
            "$/cancelRequest".into(),
            serde_json::json!({"id":1}),
        ));
        let Message::Response(response) = client.receiver.try_recv().unwrap() else { panic!() };
        assert_eq!(response.error.unwrap().code, ErrorCode::RequestCanceled as i32);
        assert!(server.pending_startup_requests.is_empty());
    }

    #[test]
    fn latest_queue_replaces_only_the_pending_value() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut superseded = Vec::new();

        send_latest(&tx, &rx, 1, |old| superseded.push(old)).unwrap();
        send_latest(&tx, &rx, 2, |old| superseded.push(old)).unwrap();

        assert_eq!(superseded, [1]);
        assert_eq!(rx.try_recv().unwrap(), 2);
    }

    #[test]
    fn explicit_load_runs_off_loop_and_bounds_generation_workers() {
        let temp = tempfile::tempdir().unwrap();
        let path = paths::Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let (release_tx, release_rx) = crossbeam_channel::bounded(0);
        let mut server = server();

        server
            .schedule_explicit_load(RequestId::from(1), move || {
                release_rx.recv().unwrap();
                Ok(ExplicitGeneration {
                    observations: Observations::default(),
                    path,
                    index: Box::new(test_index()),
                    shards: Vec::new(),
                    provenance: None,
                    watcher: Err("disabled in test".to_owned()),
                })
            })
            .unwrap();

        assert!(server.status().index_loading, "the worker is still blocked");
        let busy = server
            .schedule_explicit_load(RequestId::from(2), || {
                unreachable!("a second generation worker must not start")
            })
            .unwrap_err();
        assert!(matches!(busy.code, ErrorCode::RequestFailed));

        release_tx.send(()).unwrap();
        let result = server.explicit_load_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_explicit_load_result(result);

        assert!(!server.status().index_loading);
        assert_eq!(server.state.index.as_ref().unwrap().definition_count(), 1);
    }

    #[test]
    fn startup_worker_keeps_status_responsive_and_adopts_one_generation() {
        let temp = tempfile::tempdir().unwrap();
        let path = paths::Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let (release_tx, release_rx) = crossbeam_channel::bounded(0);
        let mut server = server();
        server.schedule_startup_work(vec![], move || {
            release_rx.recv().unwrap();
            Ok(StartupOutcome::Loaded {
                discovered: Box::new(Discovered {
                    dir: path,
                    index: test_index(),
                    shards: Vec::new(),
                    provenance: None,
                    cache: None,
                    cache_hit: false,
                    verified: true,
                }),
                watcher: Err("disabled in test".to_owned()),
            })
        });
        assert!(server.status().index_loading);
        assert_eq!(server.status().startup_state, "loading");
        assert_eq!(server.state.index_not_ready().code as i32, ErrorCode::RequestFailed as i32);
        assert!(server.state.index_not_ready().message.contains("IndexNotReady"));
        assert!(server.schedule_explicit_load(RequestId::from(7), || unreachable!()).is_err());
        release_tx.send(()).unwrap();
        let result = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_startup_result(result);
        assert_eq!(server.status().startup_state, "ready");
        assert!(!server.status().index_loading);
        assert_eq!(server.state.index.as_ref().unwrap().search("Foo").len(), 1);
    }

    #[test]
    fn startup_publication_preserves_saved_edits_seen_while_loading() {
        for close_before_publish in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("src/Foo.java");
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(&source, "class Foo {}\n").unwrap();
            let uri = lsp_types::Url::from_file_path(&source).unwrap();
            let path = uri::vfs_path(&uri).unwrap();
            let index_dir = paths::Utf8PathBuf::from_path_buf(temp.path().join("index")).unwrap();
            let (release_tx, release_rx) = crossbeam_channel::bounded(0);
            let mut server = server_at(temp.path());

            server.schedule_startup_work(vec![], move || {
                release_rx.recv().unwrap();
                Ok(StartupOutcome::Loaded {
                    discovered: Box::new(Discovered {
                        dir: index_dir,
                        index: test_index(),
                        shards: Vec::new(),
                        provenance: None,
                        cache: None,
                        cache_hit: false,
                        verified: true,
                    }),
                    watcher: Err("disabled in test".to_owned()),
                })
            });

            server.did_open(
                serde_json::from_value(serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "java",
                        "version": 1,
                        "text": "class Foo {}\n"
                    }
                }))
                .unwrap(),
            );
            server.did_change(
                serde_json::from_value(serde_json::json!({
                    "textDocument": { "uri": uri, "version": 2 },
                    "contentChanges": [{ "text": "class Foo { int added; }\n" }]
                }))
                .unwrap(),
            );
            std::fs::write(&source, "class Foo { int added; }\n").unwrap();
            server.did_save(
                serde_json::from_value(serde_json::json!({
                    "textDocument": { "uri": uri }
                }))
                .unwrap(),
            );
            if close_before_publish {
                server.did_close(
                    serde_json::from_value(serde_json::json!({
                        "textDocument": { "uri": uri }
                    }))
                    .unwrap(),
                );
            }
            assert!(server.session.stale_documents.contains(&path));

            release_tx.send(()).unwrap();
            let result = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            server.on_startup_result(result);

            assert!(
                server.session.stale_documents.contains(&path),
                "startup publication made a concurrent saved edit look indexed (closed={close_before_publish})"
            );
            let error = server
                .query()
                .goto_definition(serde_json::json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 0, "character": 0 }
                }))
                .unwrap_err();
            assert!(matches!(error.code, ErrorCode::ContentModified));
        }
    }

    #[test]
    fn cache_managed_startup_generations_do_not_watch_bazel_bin_recursively() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bazel-bin");
        std::fs::create_dir(&dir).unwrap();
        let config = Config::default();
        let key = CacheKey::new(temp.path(), &dir, &config).unwrap();
        let cache = CacheState {
            root: temp.path().to_path_buf(),
            dir: dir.clone(),
            key,
            shards: Vec::new(),
        };
        let utf8_dir = paths::Utf8PathBuf::from_path_buf(dir).unwrap();
        let discovered = |cache_hit, cache| Discovered {
            dir: utf8_dir.clone(),
            index: test_index(),
            shards: Vec::new(),
            provenance: None,
            cache,
            cache_hit,
            verified: true,
        };

        assert!(startup_watch_dir(&discovered(true, Some(cache.clone()))).is_none());
        assert!(
            startup_watch_dir(&discovered(false, Some(cache))).is_none(),
            "a cacheable miss uses periodic reconciliation too"
        );
        assert!(
            startup_watch_dir(&discovered(false, None)).is_some(),
            "the manual .jabar/index fallback still needs shard watching"
        );
    }

    #[test]
    fn failed_and_superseded_startup_results_do_not_publish() {
        let mut server = server();
        server.schedule_startup_work(vec![], || Err("aspect failed".to_owned()));
        let failed = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_startup_result(failed);
        assert_eq!(server.status().startup_state, "failed");
        assert_eq!(server.status().startup_error.as_deref(), Some("aspect failed"));

        let temp = tempfile::tempdir().unwrap();
        let path = paths::Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        server.schedule_startup_work(vec![], move || {
            Ok(StartupOutcome::Loaded {
                discovered: Box::new(Discovered {
                    dir: path,
                    index: test_index(),
                    shards: Vec::new(),
                    provenance: None,
                    cache: None,
                    cache_hit: false,
                    verified: true,
                }),
                watcher: Err("disabled in test".to_owned()),
            })
        });
        let stale = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.refresh_revision = server.refresh_revision.wrapping_add(1);
        server.on_startup_result(stale);
        assert_eq!(server.status().startup_state, "superseded");
        assert!(!server.status().index_loading);
        assert!(server.state.index.is_none());
    }

    #[test]
    fn a_startup_worker_panic_becomes_a_reported_failure() {
        let mut server = server();
        server.schedule_startup_work(vec![], || panic!("injected startup panic"));
        let result = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_startup_result(result);

        assert_eq!(server.status().startup_state, "failed");
        assert_eq!(server.status().startup_error.as_deref(), Some("startup index worker panicked"));
        assert!(!server.status().index_loading);
    }

    #[test]
    fn shutdown_cancels_startup_without_waiting_for_worker() {
        let (release_tx, release_rx) = crossbeam_channel::bounded(0);
        let mut server = server();
        server.schedule_startup_work(vec![], move || {
            release_rx.recv().unwrap();
            Ok(StartupOutcome::NoIndex)
        });
        server.cancel_startup();
        assert_eq!(server.status().startup_state, "cancelled");
        assert!(!server.status().index_loading);
        release_tx.send(()).unwrap();
        let stale = server.startup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_startup_result(stale);
        assert_eq!(server.status().startup_state, "cancelled");
    }

    fn write_class_shard(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let symbol = format!("semanticdb maven . . example/{name}#");

        let mut occurrence = scip::types::Occurrence::new();
        occurrence.range = vec![0, 6, 6 + i32::try_from(name.len()).unwrap()];
        occurrence.symbol = symbol.clone();
        occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;

        let mut information = scip::types::SymbolInformation::new();
        information.symbol = symbol;
        information.display_name = name.to_owned();
        information.kind = scip::types::symbol_information::Kind::Class.into();

        let mut document = scip::types::Document::new();
        document.language = "java".to_owned();
        document.relative_path = format!("src/{name}.java");
        document.occurrences.push(occurrence);
        document.symbols.push(information);

        let mut index = scip::types::Index::new();
        index.documents.push(document);
        std::fs::write(dir.join("target.scip"), index.write_to_bytes().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn configured_output_base_ignores_a_misleading_workspace_symlink() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let configured_base = temp.path().join("configured-base");
        let configured_bin = configured_base.join("execroot/main/bazel-out/fastbuild/bin");
        let other_bin = temp.path().join("other-base/execroot/main/bazel-out/fastbuild/bin");
        std::fs::create_dir(&root).unwrap();
        write_class_shard(&configured_bin, "ConfiguredSymbol");
        write_class_shard(&other_bin, "WrongSymbol");
        symlink(&other_bin, root.join("bazel-bin")).unwrap();

        let fake_bazel = temp.path().join("bazel");
        std::fs::write(
            &fake_bazel,
            format!(
                "#!/bin/sh\n\
                 [ \"$1\" = '--output_base={}' ] || exit 41\n\
                 [ \"$2\" = 'info' ] || exit 42\n\
                 [ \"$3\" = 'bazel-bin' ] || exit 43\n\
                 printf '%s\\n' '{}'\n",
                configured_base.display(),
                configured_bin.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_bazel).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_bazel, permissions).unwrap();

        let config = Config {
            output_base: Some(paths::Utf8PathBuf::from_path_buf(configured_base.clone()).unwrap()),
            bazel: Some(fake_bazel.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let root = AbsPath::try_new(paths::Utf8Path::from_path(&root).unwrap()).unwrap();

        let discovered = discover_index(root, &config).expect("configured index");

        assert_eq!(discovered.index.search("ConfiguredSymbol").len(), 1);
        assert!(discovered.index.search("WrongSymbol").is_empty());
        assert_eq!(
            Path::new(discovered.dir.as_str()),
            std::fs::canonicalize(configured_bin).unwrap()
        );

        std::fs::remove_file(
            configured_base.join("execroot/main/bazel-out/fastbuild/bin/target.scip"),
        )
        .unwrap();
        assert!(
            discover_index(root, &config).is_none(),
            "shards in the other base must not suppress indexing the configured base"
        );
    }

    #[test]
    fn startup_uses_built_snapshot_before_scanning_shards() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bazel-bin");
        std::fs::create_dir(&dir).unwrap();
        // No SCIP shard exists. Only a successful cache read can discover Foo.
        let index = test_index();
        let config = Config::default();
        let key = CacheKey::new(temp.path(), &dir, &config).unwrap();
        index_cache::store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let root = AbsPath::try_new(paths::Utf8Path::new(temp.path().to_str().unwrap())).unwrap();
        let discovered = discover_index(root, &config).unwrap();
        assert!(discovered.cache_hit);
        assert_eq!(discovered.index.search("Foo").len(), 1);
    }

    #[test]
    fn a_refresh_can_restore_an_index_after_invalidation() {
        let mut server = server();
        server.on_refresh_result(RefreshResult {
            observations: None,
            revision: 0,
            result: Ok(RefreshWork::Loaded {
                dir: PathBuf::new(),
                index: Box::new(test_index()),
                shards: vec![ShardMetadata { path: "foo.scip".into(), len: 1, modified_ns: 1 }],
                provenance: None,
            }),
        });
        assert_eq!(server.state.index.as_ref().unwrap().search("Foo").len(), 1);
    }

    #[test]
    fn a_confirmed_empty_shard_set_clears_stale_symbols() {
        let mut server = server();
        server.state.index = Some(Arc::new(test_index()));
        server.on_refresh_result(RefreshResult {
            observations: None,
            revision: 0,
            result: Ok(RefreshWork::Empty { shards: Vec::new(), provenance: None }),
        });
        assert!(server.state.index.is_none());
        assert!(server.state.shards_verified);
    }

    #[test]
    fn a_timer_tick_does_not_cancel_a_long_refresh() {
        let mut server = server();
        server.state.refresh_running = true;
        server.refresh_revision = 7;
        server.schedule_refresh(false, || Ok(RefreshWork::Unchanged { provenance: None }));
        assert_eq!(server.refresh_revision, 7);
        assert!(!server.refresh_again);

        server.schedule_refresh(true, || Ok(RefreshWork::Unchanged { provenance: None }));
        assert_eq!(server.refresh_revision, 8);
        assert!(server.refresh_again);
    }

    #[test]
    fn a_complete_uncached_index_is_not_reloaded_on_a_timer() {
        let temp = tempfile::tempdir().unwrap();
        let mut server = server();
        server.state.index = Some(Arc::new(test_index()));
        server.index_dir = Some(paths::Utf8PathBuf::from(temp.path().to_str().unwrap().to_owned()));
        server.state.index_shards = Some(Arc::new(Vec::new()));
        server.state.shards_verified = true;
        server.refresh_intent = RefreshIntent::Idle;

        server.on_refresh_tick();

        assert!(!server.state.refresh_running);
        assert!(server.state.index.is_some());
    }

    #[test]
    fn workspace_movement_waits_for_a_new_shard_event() {
        let temp = tempfile::tempdir().unwrap();
        let mut server = server_at(temp.path());
        server.state.index = Some(Arc::new(test_index()));
        server.index_dir = Some(paths::Utf8PathBuf::from(temp.path().to_str().unwrap().to_owned()));
        server.state.index_shards = Some(Arc::new(Vec::new()));
        server.state.shards_verified = true;

        server.on_file_change(Change::Workspace);
        assert!(server.state.index.is_none());
        assert_eq!(server.refresh_intent, RefreshIntent::AwaitingBuild);

        server.on_refresh_tick();
        assert!(!server.state.refresh_running, "a timer is not evidence of a new build");
        server.on_file_change(Change::WatcherError);
        assert!(
            !server.state.refresh_running,
            "watcher uncertainty is not evidence of a new build"
        );
        assert_eq!(server.refresh_intent, RefreshIntent::AwaitingBuild);

        server.on_file_change(Change::Index);
        assert!(server.state.refresh_running, "a shard event permits a validated reload");
        assert_eq!(server.refresh_intent, RefreshIntent::Retry);

        let result = server.refresh_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_refresh_result(result);
        assert!(!server.provenance_stale, "provenance was refreshed by the worker");
    }

    #[test]
    fn a_watcher_error_validates_and_keeps_an_unchanged_index() {
        let temp = tempfile::tempdir().unwrap();
        let mut server = server();
        server.state.index = Some(Arc::new(test_index()));
        server.index_dir = Some(paths::Utf8PathBuf::from(temp.path().to_str().unwrap().to_owned()));
        server.state.index_shards = Some(Arc::new(Vec::new()));
        server.state.shards_verified = true;

        server.on_file_change(Change::WatcherError);
        assert!(server.state.index.is_some(), "uncertainty must not discard a healthy index");
        assert!(!server.state.shards_verified);

        let result = server.refresh_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        server.on_refresh_result(result);
        assert!(server.state.index.is_some());
        assert!(server.state.shards_verified);
        assert_eq!(server.refresh_intent, RefreshIntent::Idle);
    }

    #[test]
    fn positional_queries_refuse_source_newer_than_the_index() {
        let temp = tempfile::tempdir().unwrap();
        let mut server = server_at(temp.path());
        server.state.index = Some(Arc::new(test_index()));
        let root = server.state.workspace_root.as_ref().unwrap();
        let abs = root.join("src/Foo.java");
        server.session.stale_documents.insert(VfsPath::Real(abs.clone()));
        let uri = lsp_types::Url::from_file_path(abs.as_str()).unwrap();

        let position = || {
            serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 0 }
            })
        };
        let assert_stale = |error: RequestError| {
            assert!(matches!(error.code, ErrorCode::ContentModified));
            assert!(error.message.contains("rebuild the index"));
        };

        let mut server = server.query();
        assert_stale(server.goto_definition(position()).unwrap_err());
        assert_stale(
            server
                .find_references(
                    serde_json::json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": 0, "character": 0 },
                        "context": { "includeDeclaration": true }
                    }),
                    true,
                )
                .expect_err("stale reference query must fail"),
        );
        assert_stale(server.hover(position()).unwrap_err());
        assert_stale(server.goto_implementation(position()).unwrap_err());
        assert_stale(server.prepare_call_hierarchy(position()).unwrap_err());

        let item = || {
            serde_json::json!({
                "item": {
                    "name": "Foo",
                    "kind": 12,
                    "uri": uri,
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 3 }
                    },
                    "selectionRange": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 3 }
                    },
                    "data": { "symbol": "java Foo#" }
                }
            })
        };
        assert_stale(server.call_hierarchy(item(), CallDirection::Incoming, 0..100).unwrap_err());
        assert_stale(server.call_hierarchy(item(), CallDirection::Outgoing, 0..100).unwrap_err());
    }

    #[test]
    fn freshness_survives_save_and_close_while_vfs_payloads_are_drained() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("A.java");
        std::fs::write(&file, "class A {}\n").unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        let path = uri::vfs_path(&uri).unwrap();
        let mut server = server_at(temp.path());

        server.did_open(
            serde_json::from_value(serde_json::json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "java",
                    "version": 1,
                    "text": "class A {}\n"
                }
            }))
            .unwrap(),
        );
        assert!(!server.session.stale_documents.contains(&path));
        assert!(!server.vfs.has_pending_changes());

        server.did_change(
            serde_json::from_value(serde_json::json!({
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": "class Bee {}\n" }]
            }))
            .unwrap(),
        );
        assert!(server.session.stale_documents.contains(&path));
        assert!(!server.vfs.has_pending_changes());

        std::fs::write(&file, "class Bee {}\n").unwrap();
        server.did_save(
            serde_json::from_value(serde_json::json!({
                "textDocument": { "uri": uri }
            }))
            .unwrap(),
        );
        server.did_close(
            serde_json::from_value(serde_json::json!({
                "textDocument": { "uri": uri }
            }))
            .unwrap(),
        );
        assert!(server.session.stale_documents.contains(&path), "saving is not an index rebuild");
        assert!(!server.vfs.has_pending_changes());

        // Installing a generation built from disk makes the closed file current.
        server.refresh_document_freshness();
        assert!(!server.session.stale_documents.contains(&path));
    }

    #[test]
    fn a_queued_reload_runs_after_invalidation() {
        let temp = tempfile::tempdir().unwrap();
        let mut server = server();
        server.index_dir = Some(paths::Utf8PathBuf::from(temp.path().to_str().unwrap().to_owned()));
        server.refresh_revision = 2;
        server.state.refresh_running = true;
        server.refresh_again = true;

        // Revision 1 is the first worker, made obsolete by a second shard
        // notification. Its completion must launch the queued worker even
        // though workspace invalidation already cleared the index.
        server.on_refresh_result(RefreshResult {
            observations: None,
            revision: 1,
            result: Ok(RefreshWork::Unchanged { provenance: None }),
        });
        assert!(server.state.refresh_running);
        assert!(!server.refresh_again);
        assert_eq!(server.refresh_revision, 3);
    }
}

#[derive(Default, Deserialize)]
struct ReferenceOptions {
    limit: Option<usize>,
    cursor: Option<ReferenceCursor>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct ReferenceCursor {
    ordinal: usize,
    tag: String,
}

/// Which way a call hierarchy is being walked.
#[derive(Copy, Clone)]
enum CallDirection {
    Incoming,
    Outgoing,
}

/// A method with no callers is a true answer, not a failure — an entry point,
/// or dead code, which is often exactly what the caller wanted to learn.
fn count_outcome(count: usize) -> telemetry::Outcome {
    if count == 0 {
        telemetry::Outcome::Empty { reason: telemetry::EmptyReason::NoMatch }
    } else {
        telemetry::Outcome::answered(count)
    }
}

/// Reads a workspace-relative file, preferring the client's open copy.
///
/// The client's buffer is authoritative for an open file and differs from disk
/// from the first keystroke until a save. A free function rather than a method
/// so it borrows only the documents, leaving the rest of the server mutable.
fn file_reader<'a>(
    documents: &'a Documents,
    root: &'a AbsPathBuf,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |relative: &str| {
        if !paths::workspace::relative(Path::new(relative)) {
            return None;
        }
        let abs = root.join(relative);
        documents
            .get(&VfsPath::Real(abs.clone()))
            .map(|doc| doc.text.clone())
            .or_else(|| paths::workspace::source(Path::new(root.as_str()), relative))
    }
}

#[derive(Debug)]
struct RequestError {
    code: ErrorCode,
    message: String,
    sqlite_failed: bool,
}

impl From<symbol_index::disk::Error> for RequestError {
    fn from(err: symbol_index::disk::Error) -> Self {
        Self {
            code: ErrorCode::RequestFailed,
            message: format!("SQLite navigation read failed: {err}"),
            sqlite_failed: true,
        }
    }
}
// A handler that unwinds still owes the client a response. This applies to
// standalone requests, daemon control operations and reads on FIFO workers.
fn guarded<T>(
    id: &RequestId,
    run: impl FnOnce() -> Result<T, RequestError>,
) -> Result<T, RequestError> {
    std::panic::catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        tracing::error!(?id, "handler panicked");
        Err(RequestError::new(
            ErrorCode::InternalError,
            "internal error; the server has logged it".into(),
        ))
    })
}

impl RequestError {
    fn response(self, id: RequestId) -> Response {
        tracing::warn!(error = %self, "request failed");
        Response::new_err(id, self.code as i32, self.message)
    }

    fn new(code: ErrorCode, message: String) -> RequestError {
        RequestError { code, message, sqlite_failed: false }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl From<serde_json::Error> for RequestError {
    fn from(err: serde_json::Error) -> RequestError {
        RequestError::new(ErrorCode::InternalError, err.to_string())
    }
}
