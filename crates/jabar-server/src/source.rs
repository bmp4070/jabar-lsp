//! One writer per server. Readers see only committed batches, including deletions.
use crate::config::NativeConfig;
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use ignore::{IncrementalIgnore, WalkBuilder, overrides::OverrideBuilder};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use symbol_index::Definition;
use watcher::{PathChange, SourceChange, SourceWatcher};

use paths::workspace::MAX_SOURCE_BYTES;
const BATCH: usize = 32;
const EVENT_CAPACITY: usize = 4096;
const CLIENT_RESERVE: usize = 128;
const IDLE_AUDIT: Duration = Duration::from_secs(12 * 60 * 60);
const WATCH_RETRY: Duration = Duration::from_secs(10 * 60);
const RECOVERY_DELAY: Duration = Duration::from_secs(30);
const COALESCE: Duration = Duration::from_millis(25);
const DATABASE: &str = "declarations-v3.sqlite";

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub discovered: usize,
    pub indexed: usize,
    pub reused: usize,
    pub skipped: usize,
    pub revision: i64,
    pub scanning: bool,
    pub watching: bool,
    /// A full discovery pass has committed for this source selection.
    pub initial_scan_complete: bool,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct SourceIndex {
    root: PathBuf,
    progress: Arc<Mutex<Progress>>,
    queue: Arc<Queue>,
    #[cfg(feature = "native-semantic")]
    pub semantic: crate::semantic::Snapshot,
}

fn is_java(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "java")
}

fn excluded_dir(name: &std::ffi::OsStr, explicit: bool) -> bool {
    let name = name.to_string_lossy();
    matches!(name.as_ref(), ".git" | ".jabar" | "node_modules")
        || (!explicit
            && (matches!(name.as_ref(), "build" | "target") || name.starts_with("bazel-")))
}

fn selection(root: &Path, config: &NativeConfig) -> Result<WalkBuilder> {
    let mut rules = OverrideBuilder::new(root);
    for pattern in &config.include {
        rules.add(pattern)?;
    }
    for pattern in &config.exclude {
        rules.add(&format!("!{pattern}"))?;
    }
    let mut walk = WalkBuilder::new(root);
    walk.hidden(false).require_git(false).follow_links(false).overrides(rules.build()?);
    Ok(walk)
}

fn walk(selection: &WalkBuilder, explicit: bool, scope: Option<PathBuf>) -> ignore::Walk {
    selection
        .clone()
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            (!is_dir || entry.depth() == 0 || !excluded_dir(entry.file_name(), explicit))
                && scope.as_ref().is_none_or(|scope| {
                    entry.path().starts_with(scope) || is_dir && scope.starts_with(entry.path())
                })
        })
        .build()
}

fn java_file(entry: &ignore::DirEntry) -> bool {
    entry.file_type().is_some_and(|t| t.is_file()) && is_java(entry.path())
}

#[derive(Default)]
struct Changes {
    priority: BTreeSet<PathBuf>,
    paths: BTreeMap<PathBuf, PathChange>,
    audit: AuditReason,
    watch_lost: bool,
}

// The channel only wakes the writer. Coalesce before consuming queue capacity,
// and release a priority path before reading it so a concurrent save can requeue it.
struct Queue {
    wake: Sender<()>,
    changes: Mutex<Changes>,
}

impl Queue {
    fn send(&self, change: SourceChange) -> Result<()> {
        let mut pending = self.changes.lock().unwrap();
        match change {
            SourceChange::Path(path, PathChange::Priority) => {
                if pending.priority.contains(&path) {
                    return Ok(());
                }
                if pending.paths.get(&path) == Some(&PathChange::File) {
                    pending.paths.remove(&path);
                }
                anyhow::ensure!(pending.len() < EVENT_CAPACITY, "source worker is busy");
                pending.priority.insert(path);
            }
            SourceChange::Path(path, PathChange::File) if pending.priority.contains(&path) => {
                return Ok(());
            }
            SourceChange::Path(path, kind) => {
                if pending.len() >= EVENT_CAPACITY - CLIENT_RESERVE
                    && !pending.paths.contains_key(&path)
                {
                    pending.audit = AuditReason::Recovery;
                } else {
                    let entry = pending.paths.entry(path).or_insert(kind);
                    *entry = (*entry).max(kind);
                }
            }
            SourceChange::Audit => pending.audit = AuditReason::Requested,
            SourceChange::Recovery => pending.audit = AuditReason::Recovery,
            SourceChange::WatchLost => {
                pending.watch_lost = true;
                pending.audit = AuditReason::Recovery;
            }
        }
        match self.wake.try_send(()) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(())) => Ok(()),
            Err(_) => anyhow::bail!("source worker stopped"),
        }
    }
}

impl Changes {
    fn len(&self) -> usize {
        self.paths.len() + self.priority.len()
    }
}

enum PathUpdate {
    ReadFile,
    RemoveFile,
    Tree { selected: bool },
}

fn classify_path(
    root: &Path,
    explicit: bool,
    matcher: &mut IncrementalIgnore,
    path: &Path,
    kind: PathChange,
) -> Result<Option<PathUpdate>> {
    let relative = path.strip_prefix(root)?;
    if !paths::workspace::relative(relative)
        || relative.parent().is_some_and(|dir| {
            dir.components().any(|part| excluded_dir(part.as_os_str(), explicit))
        })
    {
        return Ok(None);
    }
    let file_type = match paths::workspace::checked_path(root, relative)
        .and_then(|path| path.symlink_metadata())
    {
        // APFS can still open the old spelling after a case-only rename.
        // realpath returns the spelling stored on disk, even for parent dirs.
        #[cfg(target_os = "macos")]
        Ok(_) if path.canonicalize()? != path => None,
        Ok(meta) => Some(meta.file_type()),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidInput
            ) =>
        {
            None
        }
        Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
    };
    let is_dir = file_type.is_some_and(|t| t.is_dir());
    let (matched, error) = matcher.matched_with_errors(relative, is_dir);
    if let Some(error) = error {
        return Err(error.into());
    }
    if kind == PathChange::Tree && (is_dir || file_type.is_none()) {
        let selected = is_dir
            && !relative.file_name().is_some_and(|name| excluded_dir(name, explicit))
            && !matched.is_ignore();
        return Ok(Some(PathUpdate::Tree { selected }));
    }
    Ok(is_java(path).then(|| {
        if file_type.is_some_and(|t| t.is_file()) && !matched.is_ignore() {
            PathUpdate::ReadFile
        } else {
            PathUpdate::RemoveFile
        }
    }))
}

struct Input {
    requests: Receiver<()>,
    notify: Weak<Queue>,
    explicit: bool,
}

impl Input {
    fn new(explicit: bool) -> (Arc<Queue>, Self) {
        let (wake, requests) = crossbeam_channel::bounded(1);
        let queue = Arc::new(Queue { wake, changes: Default::default() });
        let input = Self { requests, notify: Arc::downgrade(&queue), explicit };
        (queue, input)
    }

    fn attach(&self, root: &Path) -> Option<SourceWatcher> {
        let notify = self.notify.clone();
        let explicit = self.explicit;
        SourceWatcher::start(
            root,
            move |path| !path.components().any(|part| excluded_dir(part.as_os_str(), explicit)),
            move |change| {
                if let Some(queue) = notify.upgrade() {
                    let _ = queue.send(change);
                }
            },
        )
        .map_err(|error| tracing::warn!(%error, "native watch unavailable; using periodic source audits"))
        .ok()
    }

    fn ready(&self) -> Option<Changes> {
        let queue = self.notify.upgrade()?;
        let _ = self.requests.try_recv();
        let changes = std::mem::take(&mut *queue.changes.lock().unwrap());
        Some(changes)
    }

    fn priorities(&self) -> Option<Changes> {
        let queue = self.notify.upgrade()?;
        let priority = std::mem::take(&mut queue.changes.lock().unwrap().priority);
        Some(Changes { priority, ..Default::default() })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AuditReason {
    #[default]
    Routine,
    Requested,
    Recovery,
}

struct Audit {
    watch_lost: bool,
    due: Instant,
    recover_after: Instant,
    reason: AuditReason,
}

impl Audit {
    fn new() -> Self {
        let now = Instant::now();
        Self { due: now, recover_after: now, reason: AuditReason::Routine, watch_lost: false }
    }

    fn take(&mut self) -> Option<AuditReason> {
        (Instant::now() >= self.due).then(|| std::mem::take(&mut self.reason))
    }

    fn completed(&mut self, reason: AuditReason, watching: bool) {
        let now = Instant::now();
        if reason == AuditReason::Recovery {
            self.recover_after = now + RECOVERY_DELAY;
        }
        if self.reason == AuditReason::Routine {
            self.due = now + if watching { IDLE_AUDIT } else { WATCH_RETRY };
        }
    }

    fn recover(&mut self) {
        self.due = self.due.min(self.recover_after.max(Instant::now()));
        self.reason = AuditReason::Recovery;
    }

    fn request(&mut self) {
        self.due = Instant::now();
        if self.reason == AuditReason::Routine {
            self.reason = AuditReason::Requested;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Update {
    Full,
    Tree,
    Files,
}

fn cache(root: &Path) -> Result<Connection> {
    let dir = paths::workspace::directory(root, ".jabar/index/native")?;
    let db = Connection::open(paths::workspace::checked_path(&dir, Path::new(DATABASE))?)?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch("PRAGMA journal_mode=WAL;
        PRAGMA foreign_keys=ON;
        CREATE TEMP TABLE seen(path TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TEMP TABLE subtree(path TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, hash BLOB NOT NULL, size INTEGER, modified INTEGER, revision INTEGER);
        CREATE TABLE IF NOT EXISTS declarations(path TEXT REFERENCES files ON DELETE CASCADE, name TEXT NOT NULL, line INTEGER, col INTEGER, payload BLOB);
        CREATE INDEX IF NOT EXISTS declarations_name ON declarations(name);
        CREATE VIRTUAL TABLE IF NOT EXISTS fragments USING fts5(name, content='declarations', tokenize='trigram');
        CREATE TRIGGER IF NOT EXISTS declarations_add AFTER INSERT ON declarations BEGIN
            INSERT INTO fragments(rowid,name) VALUES(new.rowid,new.name);
        END;
        CREATE TRIGGER IF NOT EXISTS declarations_remove AFTER DELETE ON declarations BEGIN
            INSERT INTO fragments(fragments,rowid,name) VALUES('delete',old.rowid,old.name);
        END;
        CREATE INDEX IF NOT EXISTS declarations_file ON declarations(path);
        CREATE TABLE IF NOT EXISTS discovery(id INTEGER PRIMARY KEY, selection BLOB);
        CREATE TABLE IF NOT EXISTS state(revision INTEGER);
        INSERT INTO state SELECT 0 WHERE NOT EXISTS(SELECT 1 FROM state);")?;
    Ok(db)
}

struct Writer {
    watcher: Option<SourceWatcher>,
    selection: Vec<u8>,
    root: PathBuf,
    db: Connection,
    parser: overlay::Overlay,
    progress: Progress,
    shared: Arc<Mutex<Progress>>,
    #[cfg(feature = "native-semantic")]
    engine: Option<crate::semantic::Engine>,
}

impl Writer {
    fn publish(&mut self, batch: &[PathBuf], removed: &[PathBuf], update: Update) -> Result<()> {
        let tx = self.db.transaction()?;
        let mut indexed = 0;
        let mut skipped = 0;
        let mut reused = 0;
        let mut net = 0;
        for path in removed {
            if let Some(relative) = path.strip_prefix(&self.root)?.to_str() {
                net -= remove_file(&tx, relative)? as isize;
            }
        }
        for path in batch {
            let Some(relative) = path.strip_prefix(&self.root)?.to_str() else {
                skipped += 1;
                continue;
            };
            if self.progress.scanning {
                tx.execute("INSERT OR IGNORE INTO seen VALUES(?)", [relative])?;
            }
            if update == Update::Tree {
                tx.execute("INSERT OR IGNORE INTO subtree VALUES(?)", [relative])?;
            }
            match update_file(&tx, &mut self.parser, &self.root, relative)? {
                FileUpdate::Added => {
                    indexed += 1;
                    net += 1;
                }
                FileUpdate::Changed => indexed += 1,
                FileUpdate::Reused => {
                    indexed += 1;
                    reused += 1;
                }
                FileUpdate::Unavailable { removed } => {
                    skipped += 1;
                    net -= removed as isize;
                }
            }
        }
        let revision = tx.query_row("SELECT revision FROM state", [], |r| r.get(0))?;
        tx.commit()?;
        self.progress.revision = revision;
        if update == Update::Full {
            self.progress.indexed += indexed;
            self.progress.skipped += skipped;
            self.progress.reused += reused;
        } else {
            self.update_counts(net);
        }
        self.report();
        Ok(())
    }

    fn update_counts(&mut self, net: isize) {
        if !self.progress.scanning {
            self.progress.discovered = self.progress.discovered.saturating_add_signed(net);
            self.progress.indexed = self.progress.indexed.saturating_add_signed(net);
        }
    }

    fn report(&self) {
        *self.shared.lock().unwrap() = self.progress.clone();
    }

    fn scan(
        &mut self,
        files: impl Iterator<Item = Result<ignore::DirEntry, ignore::Error>>,
        update: Update,
        mut between_batches: impl FnMut(&mut Self) -> Result<bool>,
    ) -> Result<bool> {
        let mut batch = Vec::with_capacity(BATCH);
        for entry in files {
            let entry = entry.inspect_err(|_| self.progress.skipped += 1)?;
            if let Some(error) = entry.error() {
                self.progress.skipped += 1;
                return Err(error.clone().into());
            }
            #[cfg(target_os = "linux")]
            if entry.file_type().is_some_and(|t| t.is_dir())
                && let Some(watcher) = &mut self.watcher
                && let Err(error) = watcher.watch_directory(entry.path())
            {
                tracing::warn!(%error, "native watch unavailable; using periodic source audits");
                self.watcher = None;
                self.progress.watching = false;
            }
            if !java_file(&entry) {
                continue;
            }
            batch.push(entry.into_path());
            if batch.len() == BATCH {
                self.scan_batch(&batch, update)?;
                batch.clear();
                if !between_batches(self)? {
                    return Ok(false);
                }
            }
        }
        self.scan_batch(&batch, update)?;
        Ok(true)
    }

    fn scan_batch(&mut self, batch: &[PathBuf], update: Update) -> Result<()> {
        if update == Update::Full {
            self.progress.discovered += batch.len();
        }
        self.publish(batch, &[], update)
    }

    fn finish(&mut self) -> Result<()> {
        let tx = self.db.transaction()?;
        if tx.execute("DELETE FROM files WHERE path NOT IN (SELECT path FROM seen)", [])? != 0 {
            tx.execute("UPDATE state SET revision=revision+1", [])?;
        }
        self.progress.revision = tx.query_row("SELECT revision FROM state", [], |r| r.get(0))?;
        tx.execute("INSERT OR REPLACE INTO discovery VALUES (1, ?)", [&self.selection])?;
        let indexed =
            tx.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))? as usize;
        tx.commit()?;
        self.progress.indexed = indexed;
        self.progress.discovered = self.progress.discovered.max(indexed);
        self.progress.initial_scan_complete = true;
        self.semantic_update()
    }

    fn semantic_update(&mut self) -> Result<()> {
        #[cfg(feature = "native-semantic")]
        if self.progress.initial_scan_complete
            && let Some(engine) = &mut self.engine
        {
            engine.update(&self.root, &self.db, self.progress.revision)?
        }
        Ok(())
    }

    fn full_scan(
        &mut self,
        options: &WalkBuilder,
        input: &Input,
        audit: &mut Audit,
    ) -> Result<bool> {
        let already_scanning = self.progress.scanning;
        self.progress.scanning = true;
        self.progress.discovered = 0;
        self.progress.indexed = 0;
        self.progress.reused = 0;
        self.progress.skipped = 0;
        if !already_scanning {
            self.report();
        }
        self.db.execute("DELETE FROM seen", [])?;
        #[cfg(target_os = "linux")]
        if let Some(watcher) = &mut self.watcher {
            watcher.begin_discovery();
        }
        let complete = self.scan(walk(options, input.explicit, None), Update::Full, |writer| {
            let Some(changes) = input.ready() else { return Ok(false) };
            writer.refresh(options, input, changes, audit)?;
            Ok(true)
        })?;
        if complete {
            #[cfg(target_os = "linux")]
            if let Some(watcher) = &mut self.watcher {
                watcher.finish_discovery();
            }
            self.finish()?;
        }
        Ok(complete)
    }

    fn refresh(
        &mut self,
        options: &WalkBuilder,
        input: &Input,
        mut changes: Changes,
        audit: &mut Audit,
    ) -> Result<()> {
        audit.watch_lost |= changes.watch_lost;
        if changes.paths.remove(&self.root).is_some() || changes.audit == AuditReason::Requested {
            audit.request();
        } else if changes.audit == AuditReason::Recovery {
            audit.recover();
        }
        if changes.len() == 0 {
            return Ok(());
        }
        let trees = self.refresh_files(options, input.explicit, changes, Update::Files)?;
        #[cfg(target_os = "linux")]
        if let Some(watcher) = &mut self.watcher {
            // Release old names before registering any rename destinations.
            for path in trees.keys() {
                watcher.forget_tree(path);
            }
        }
        // Larger moves may report descendant directories as well. Walking
        // the nearest changed ancestor covers them in one traversal.
        let mut previous: Option<PathBuf> = None;
        for (path, selected) in trees {
            if previous.as_ref().is_some_and(|parent| path.starts_with(parent)) {
                continue;
            }
            self.refresh_tree(options, input, &path, selected)?;
            previous = Some(path);
        }
        if !self.progress.scanning {
            self.semantic_update()?;
        }
        Ok(())
    }

    fn refresh_files(
        &mut self,
        options: &WalkBuilder,
        explicit: bool,
        changes: Changes,
        update: Update,
    ) -> Result<BTreeMap<PathBuf, bool>> {
        let mut matcher = options.build_matchers().remove(0);
        let mut files = Vec::new();
        let mut removed = Vec::new();
        let mut trees = BTreeMap::new();
        // Client hints are verified before any directory work.
        let priority = changes.priority.into_iter().map(|path| (path, PathChange::Priority));
        for (path, kind) in priority.chain(changes.paths) {
            match classify_path(&self.root, explicit, &mut matcher, &path, kind)? {
                Some(PathUpdate::ReadFile) => files.push(path),
                Some(PathUpdate::RemoveFile) => removed.push(path),
                Some(PathUpdate::Tree { selected }) => {
                    if is_java(&path) {
                        removed.push(path.clone());
                    }
                    trees.insert(path, selected);
                }
                None => {}
            }
        }
        let (first, rest) = files.split_at(files.len().min(BATCH));
        if !first.is_empty() || !removed.is_empty() {
            self.publish(first, &removed, update)?;
        }
        for batch in rest.chunks(BATCH) {
            self.publish(batch, &[], update)?;
        }
        Ok(trees)
    }

    fn refresh_tree(
        &mut self,
        options: &WalkBuilder,
        input: &Input,
        path: &Path,
        selected: bool,
    ) -> Result<()> {
        if selected {
            self.db.execute("DELETE FROM subtree", [])?;
            let complete = self.scan(
                walk(options, input.explicit, Some(path.to_owned())),
                Update::Tree,
                |writer| {
                    let Some(changes) = input.priorities() else { return Ok(false) };
                    if !changes.priority.is_empty() {
                        // Mark files saved after the walker listed their directory
                        // as seen so cleanup cannot erase the new declarations.
                        writer.refresh_files(options, input.explicit, changes, Update::Tree)?;
                    }
                    Ok(true)
                },
            )?;
            if !complete {
                return Ok(());
            }
        }
        let Some(relative) = path.strip_prefix(&self.root)?.to_str() else { return Ok(()) };
        let lower = format!("{relative}{}", std::path::MAIN_SEPARATOR);
        let upper =
            format!("{relative}{}", char::from_u32(std::path::MAIN_SEPARATOR as u32 + 1).unwrap());
        // Short-lived CLI request directories can be present or already
        // removed. Avoid a write lock for paths with no indexed descendants.
        if !self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE path >= ?1 AND path < ?2)",
            params![lower, upper],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        // The separator makes this range contain descendants and excludes
        // sibling names with the same prefix.
        let removed = tx.execute(
            "DELETE FROM files WHERE path >= ?1 AND path < ?2
             AND (NOT ?3 OR path NOT IN (SELECT path FROM subtree))",
            params![lower, upper, selected],
        )?;
        if removed != 0 {
            tx.execute("UPDATE state SET revision=revision+1", [])?;
            let revision = tx.query_row("SELECT revision FROM state", [], |r| r.get(0))?;
            tx.commit()?;
            self.progress.revision = revision;
            self.update_counts(-(removed as isize));
            self.report();
        }
        Ok(())
    }

    fn run(mut self, options: WalkBuilder, input: Input) {
        let mut audit = Audit::new();
        loop {
            let reason = audit.take();
            let result = if let Some(reason) = reason {
                if std::mem::take(&mut audit.watch_lost) || self.watcher.is_none() {
                    drop(self.watcher.take());
                    self.watcher = input.attach(&self.root);
                    self.progress.watching = self.watcher.is_some();
                }
                let result = self.full_scan(&options, &input, &mut audit);
                if matches!(result, Ok(false)) {
                    return;
                }
                self.progress.scanning = false;
                audit.completed(reason, self.watcher.is_some());
                result.map(|_| ())
            } else {
                match input.requests.recv_deadline(audit.due) {
                    Ok(()) => (),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                if input.notify.upgrade().is_some_and(|queue| {
                    let pending = queue.changes.lock().unwrap();
                    pending.audit == AuditReason::Routine && pending.priority.is_empty()
                }) {
                    std::thread::sleep(COALESCE);
                }
                let Some(changes) = input.ready() else { return };
                self.refresh(&options, &input, changes, &mut audit)
            };
            if let Err(error) = result {
                self.degrade(error);
                audit.recover();
            } else if reason.is_some() {
                self.progress.error = None;
            }
            self.report();
        }
    }

    fn degrade(&mut self, error: anyhow::Error) {
        tracing::warn!(%error, "native source index update failed");
        self.progress.initial_scan_complete = false;
        self.progress.error = Some(format!("{error:#}"));
        if let Err(err) = self.db.execute("DELETE FROM discovery", []) {
            tracing::warn!(%err, "failed to invalidate native discovery marker");
        }
    }
}

impl SourceIndex {
    pub fn start(root: &Path, config: &NativeConfig, allow_empty: bool) -> Result<Option<Self>> {
        // Only the workspace root may be an alias (e.g. /var on macOS).
        // Pin it for the writer and readers, retaining the client's URI in
        // the server and checking every cache-relative component separately.
        let canonical = root.canonicalize()?;
        let root = canonical.as_path();
        let options = selection(root, config)?;
        let explicit = !config.include.is_empty();
        let mut files = walk(&options, explicit, None)
            .filter_map(|entry| match entry {
                Ok(entry) if java_file(&entry) => Some(Ok(entry.into_path())),
                Ok(entry) => entry.error().cloned().map(Err),
                Err(err) => Some(Err(err)),
            })
            .peekable();
        if !allow_empty && files.peek().is_none() {
            return Ok(None);
        }
        let db = cache(root)?;
        let (queue, input) = Input::new(explicit);
        let progress = Arc::new(Mutex::new(Progress::default()));
        #[cfg(feature = "native-semantic")]
        let semantic = crate::semantic::Snapshot::default();
        let selection = serde_json::to_vec(&(&config.include, &config.exclude))?;
        // An interrupted scan under other include/exclude rules invalidates the
        // previous completion marker, even if the next launch switches back.
        db.execute("DELETE FROM discovery WHERE selection != ?", [&selection])?;
        let initial_scan_complete = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM discovery WHERE id=1 AND selection=?)",
            [&selection],
            |row| row.get(0),
        )?;
        let mut writer = Writer {
            watcher: None,
            selection,
            root: root.to_owned(),
            db,
            parser: overlay::Overlay::new(),
            progress: Progress { scanning: true, initial_scan_complete, ..Default::default() },
            shared: progress.clone(),
            #[cfg(feature = "native-semantic")]
            engine: if config.semantic_engine.as_deref() == Some("ristretto") {
                Some(crate::semantic::Engine::new(semantic.clone())?)
            } else {
                None
            },
        };
        let first = files.by_ref().take(BATCH).collect::<Result<Vec<_>, _>>();
        if let Err(error) =
            first.map_err(Into::into).and_then(|batch| writer.scan_batch(&batch, Update::Full))
        {
            writer.degrade(error);
            writer.report();
        }
        // Registration may traverse the workspace on some platforms. Publish
        // the first declarations before it starts, then restart discovery
        // under the watch so edits during registration cannot be missed.
        std::thread::spawn(move || writer.run(options, input));
        Ok(Some(Self {
            root: root.to_owned(),
            progress,
            queue,
            #[cfg(feature = "native-semantic")]
            semantic,
        }))
    }

    pub fn progress(&self) -> Progress {
        self.progress.lock().unwrap().clone()
    }
    pub fn reconcile(&self) -> Result<()> {
        self.queue.send(SourceChange::Audit)
    }
    pub fn prioritize(&self, path: &str) -> Result<()> {
        let relative = Path::new(path);
        anyhow::ensure!(
            paths::workspace::relative(relative)
                && relative.extension().is_some_and(|e| e == "java"),
            "expected a workspace-relative Java path"
        );
        let file = paths::workspace::checked_path(&self.root, relative)?;
        self.queue.send(SourceChange::Path(file, PathChange::Priority))
    }
    pub fn request_refresh(&self, path: &str) {
        if let Err(error) = self.prioritize(path) {
            tracing::warn!(%error, %path, "failed to queue native source refresh");
        }
    }
    pub fn matches_disk(&self, db: &Connection, root: &Path, path: &str) -> bool {
        let Ok(expected) = db.query_row("SELECT hash FROM files WHERE path=?", [path], |row| {
            row.get::<_, Vec<u8>>(0)
        }) else {
            return false;
        };
        let matches = crate::freshness::digest(root, path).as_ref() == Some(&expected);
        if !matches {
            self.request_refresh(path);
        }
        matches
    }
    pub fn search(
        &self,
        needle: &str,
        limit: usize,
        mut include: impl FnMut(&Connection, &str) -> bool,
    ) -> Result<(Vec<Definition>, usize)> {
        if needle.is_empty() {
            return Ok((vec![], 0));
        }
        let query = needle.to_lowercase();
        // Stream lightweight keys, keeping only the best requested prefix.
        // Sorting the full payload column spills large matches to temporary
        // storage and stalls unrelated readers competing for disk bandwidth.
        let sql = if query.chars().count() >= 3 {
            "SELECT d.rowid,d.name,d.path,d.line,d.col FROM fragments
             JOIN declarations d ON d.rowid=fragments.rowid
             WHERE fragments MATCH ?2 AND instr(d.name,?1)>0"
        } else {
            "SELECT rowid,name,path,line,col FROM declarations WHERE instr(name,?1)>0 AND ?2 IS NOT NULL"
        };
        // Each search owns a read transaction. Nested file checks use the
        // same WAL snapshot and cannot block other clients on a shared reader.
        let path = paths::workspace::checked_path(
            &self.root,
            &Path::new(".jabar/index/native").join(DATABASE),
        )?;
        let mut reader = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let db = reader.transaction()?;
        let mut stmt = db.prepare(sql)?;
        let phrase = format!("\"{}\"", query.replace('"', "\"\""));
        let mut rows = stmt.query(params![query, phrase])?;
        type Key = (u8, String, String, i64, i64, i64);
        let mut best = std::collections::BinaryHeap::<Key>::new();
        let mut total = 0;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(2)?.as_str()?;
            if !include(&db, path) {
                continue;
            }
            total += 1;
            if limit == 0 {
                continue;
            }
            let name = row.get_ref(1)?.as_str()?;
            let rank = if name == query {
                0
            } else if name.starts_with(&query) {
                1
            } else {
                2
            };
            let (line, col, id) = (row.get(3)?, row.get(4)?, row.get(0)?);
            if best.len() == limit {
                let worst = best.peek().unwrap();
                if (rank, name, path, line, col, id)
                    >= (worst.0, worst.1.as_str(), worst.2.as_str(), worst.3, worst.4, worst.5)
                {
                    continue;
                }
                best.pop();
            }
            best.push((rank, name.to_owned(), path.to_owned(), line, col, id));
        }
        let mut payload = db.prepare("SELECT payload FROM declarations WHERE rowid=?")?;
        let mut defs = Vec::with_capacity(best.len());
        for (_, _, _, _, _, id) in best.into_sorted_vec() {
            let bytes: Vec<u8> = payload.query_row([id], |row| row.get(0))?;
            defs.push(serde_json::from_slice(&bytes)?);
        }
        Ok((defs, total))
    }
}

enum FileUpdate {
    Added,
    Changed,
    Reused,
    Unavailable { removed: bool },
}

fn update_file(
    tx: &rusqlite::Transaction<'_>,
    parser: &mut overlay::Overlay,
    root: &Path,
    relative: &str,
) -> Result<FileUpdate> {
    let path = root.join(relative);
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(FileUpdate::Unavailable { removed: remove_file(tx, relative)? });
        }
        Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
    };
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return Ok(FileUpdate::Unavailable { removed: remove_file(tx, relative)? });
    }
    let bytes = paths::workspace::read(root, relative, MAX_SOURCE_BYTES)
        .with_context(|| format!("reading {}", path.display()))?;
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(FileUpdate::Unavailable { removed: remove_file(tx, relative)? });
    };

    let hash = Sha256::digest(text.as_bytes());
    let old: Option<Vec<u8>> =
        tx.query_row("SELECT hash FROM files WHERE path=?", [relative], |r| r.get(0)).optional()?;
    if old.as_deref() == Some(hash.as_slice()) {
        return Ok(FileUpdate::Reused);
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_nanos()).ok());
    tx.execute("DELETE FROM files WHERE path=?", [relative])?;
    tx.execute("UPDATE state SET revision=revision+1", [])?;
    tx.execute(
        "INSERT INTO files VALUES (?1,?2,?3,?4,(SELECT revision FROM state))",
        params![relative, hash.as_slice(), meta.len() as i64, modified],
    )?;
    let mut stmt = tx.prepare_cached("INSERT INTO declarations VALUES (?1,?2,?3,?4,?5)")?;
    for def in parser.parse(relative, &text) {
        stmt.execute(params![
            relative,
            def.name.to_lowercase(),
            def.range.start_line,
            def.range.start_col,
            serde_json::to_vec(&def)?
        ])?;
    }
    Ok(if old.is_some() { FileUpdate::Changed } else { FileUpdate::Added })
}

fn remove_file(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<bool> {
    let removed = tx.execute("DELETE FROM files WHERE path=?", [path])? != 0;
    if removed {
        tx.execute("UPDATE state SET revision=revision+1", [])?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !condition() {
            assert!(Instant::now() < deadline, "native index did not reach the expected state");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn indexed_path(index: &SourceIndex, name: &str) -> Option<PathBuf> {
        let (defs, _) = index.search(name, 8, |_, _| true).unwrap();
        defs.into_iter().find(|def| def.name == name).map(|def| PathBuf::from(def.path))
    }

    fn watched(root: &Path, options: &NativeConfig) -> SourceIndex {
        let index = SourceIndex::start(root, options, true).unwrap().unwrap();
        until(|| {
            let progress = index.progress();
            progress.watching && progress.initial_scan_complete && !progress.scanning
        });
        index
    }

    #[test]
    fn watcher_indexes_creation_atomic_save_and_moves_in_an_empty_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let index = watched(root, &NativeConfig::default());
        assert_eq!(index.progress().indexed, 0);

        let dir = root.join("original");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("A.java");
        std::fs::write(&file, "class FirstVersion {}").unwrap();
        until(|| {
            let progress = index.progress();
            progress.indexed == 1
                && progress.discovered == 1
                && indexed_path(&index, "FirstVersion")
                    == Some(Path::new("original").join("A.java"))
        });
        let revision = index.progress().revision;

        let temp_file = dir.join("editor.tmp");
        std::fs::write(&temp_file, "\nclass SavedVersion {}").unwrap();
        std::fs::rename(&temp_file, &file).unwrap();
        until(|| {
            index.progress().revision > revision && indexed_path(&index, "SavedVersion").is_some()
        });
        assert!(indexed_path(&index, "FirstVersion").is_none());

        let destination = root.join("moved");
        std::fs::rename(&dir, &destination).unwrap();
        until(|| indexed_path(&index, "SavedVersion") == Some(Path::new("moved").join("A.java")));
        std::fs::write(destination.join("A.java"), "class AfterMove {}").unwrap();
        until(|| indexed_path(&index, "AfterMove") == Some(Path::new("moved").join("A.java")));
        std::fs::rename(destination.join("A.java"), root.join("B.java")).unwrap();
        until(|| indexed_path(&index, "AfterMove") == Some(PathBuf::from("B.java")));
        std::fs::remove_file(root.join("B.java")).unwrap();
        until(|| {
            let progress = index.progress();
            progress.indexed == 0
                && progress.discovered == 0
                && indexed_path(&index, "AfterMove").is_none()
        });
        assert!(!index.progress().scanning);
    }

    #[test]
    fn case_only_rename_keeps_one_declaration_with_disk_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let old = root.join("Foo.java");
        let new = root.join("foo.java");
        std::fs::write(&old, "class Foo {}").unwrap();
        let index = watched(root, &NativeConfig::default());
        std::fs::rename(&old, &new).unwrap();
        until(|| {
            let (defs, count) = index.search("Foo", 8, |_, _| true).unwrap();
            count == 1 && defs[0].path == "foo.java"
        });
    }

    #[test]
    fn watcher_and_file_hints_respect_source_selection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("src");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("Kept.java"), "class Kept {}").unwrap();
        std::fs::write(dir.join("Hidden.java"), "class Hidden {}").unwrap();
        std::fs::write(dir.join("Excluded.java"), "class Excluded {}").unwrap();
        let config =
            NativeConfig { exclude: vec!["src/Excluded.java".into()], ..Default::default() };
        let index = watched(root, &config);
        assert_eq!(index.progress().indexed, 2);

        std::fs::write(dir.join(".gitignore"), "Hidden.java\n").unwrap();
        until(|| indexed_path(&index, "Hidden").is_none() && index.progress().indexed == 1);
        std::fs::write(dir.join("Excluded.java"), "class ExcludedUpdate {}").unwrap();
        index.prioritize("src/Excluded.java").unwrap();
        std::fs::write(dir.join("Hidden.java"), "class HiddenUpdate {}").unwrap();
        index.prioritize("src/Hidden.java").unwrap();
        std::fs::write(dir.join("Kept.java"), "class KeptUpdate {}").unwrap();
        index.prioritize("src/Kept.java").unwrap();
        until(|| indexed_path(&index, "KeptUpdate").is_some());
        assert!(indexed_path(&index, "ExcludedUpdate").is_none());
        assert!(indexed_path(&index, "HiddenUpdate").is_none());
        assert_eq!(index.progress().indexed, 1);

        std::fs::remove_file(dir.join(".gitignore")).unwrap();
        until(|| indexed_path(&index, "HiddenUpdate").is_some() && index.progress().indexed == 2);
        assert!(indexed_path(&index, "ExcludedUpdate").is_none());
    }

    #[test]
    fn deduplicates_pending_requests_and_requeues_after_drain() {
        let (queue, input) = Input::new(false);
        let path = PathBuf::from("A.java");
        for _ in 0..=EVENT_CAPACITY {
            queue.send(SourceChange::Path(path.clone(), PathChange::Priority)).unwrap();
            queue.send(SourceChange::Path(path.clone(), PathChange::File)).unwrap();
        }
        let changes = input.ready().unwrap();
        assert_eq!(changes.priority.len(), 1);
        assert!(changes.paths.is_empty());
        assert!(changes.audit == AuditReason::Routine);
        queue.send(SourceChange::Path(path.clone(), PathChange::Priority)).unwrap();
        assert!(input.priorities().unwrap().priority.contains(&path));
    }

    #[test]
    fn failed_walk_retains_declarations_and_invalidates_completion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("src");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("A.java"), "class A {}").unwrap();
        let index = watched(root, &NativeConfig::default());
        let ignore = dir.join(".gitignore");
        std::fs::write(&ignore, "A.java\n{a,b").unwrap();
        until(|| index.progress().error.is_some());
        assert!(!index.progress().initial_scan_complete);
        assert_eq!(indexed_path(&index, "A"), Some(PathBuf::from("src/A.java")));
        std::fs::write(&ignore, "A.java\n").unwrap();
        index.reconcile().unwrap();
        until(|| index.progress().initial_scan_complete && index.progress().error.is_none());
        assert!(indexed_path(&index, "A").is_none());
    }

    #[test]
    fn subtree_services_priority_before_reaching_a_later_walk_error() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let root = canonical.as_path();
        let dir = root.join("src");
        std::fs::create_dir_all(dir.join("z")).unwrap();
        for i in 0..BATCH {
            std::fs::write(dir.join(format!("A{i}.java")), "class A {}").unwrap();
        }
        std::fs::write(dir.join("z/.gitignore"), "{a,b").unwrap();
        let saved = root.join("Saved.java");
        std::fs::write(&saved, "class Saved {}").unwrap();
        let (queue, input) = Input::new(false);
        queue.send(SourceChange::Path(saved, PathChange::Priority)).unwrap();
        let mut options = selection(root, &NativeConfig::default()).unwrap();
        options.sort_by_file_name(|a, b| a.cmp(b));
        let mut writer = test_writer(root);
        let error = writer.refresh_tree(&options, &input, &dir, true).unwrap_err();
        assert!(error.to_string().contains(".gitignore"), "{error:#}");
        let count: i64 = writer
            .db
            .query_row("SELECT count(*) FROM files WHERE path='Saved.java'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inotify_registers_only_selected_directories() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in ["src", "build", "node_modules", "target", ".git", "vendor"] {
            std::fs::create_dir_all(root.join(name).join("nested")).unwrap();
        }
        let config = NativeConfig { exclude: vec!["vendor/".into()], ..Default::default() };
        let index = watched(root, &config);
        let registered = |name: &str| {
            let inode = root.join(name).metadata().unwrap().ino();
            std::fs::read_dir("/proc/self/fdinfo")
                .unwrap()
                .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
                .any(|info| info.contains(&format!(" ino:{inode:x} ")))
        };
        assert!(registered("src/nested"));
        for name in ["build", "node_modules", "target", ".git", ".jabar", "vendor"] {
            assert!(!registered(name), "unexpected inotify watch on {name}");
        }
        std::fs::write(root.join(".gitignore"), "src/\n").unwrap();
        until(|| !registered("src") && !registered("src/nested"));
        std::fs::remove_file(root.join(".gitignore")).unwrap();
        until(|| registered("src/nested"));
        assert!(index.progress().watching);
    }

    #[test]
    fn the_first_recovery_is_due_immediately_and_followups_are_delayed() {
        let mut audit = Audit::new();
        audit.completed(AuditReason::Routine, true);
        audit.recover();
        assert!(matches!(audit.take(), Some(AuditReason::Recovery)));
        audit.completed(AuditReason::Recovery, true);
        audit.recover();
        assert!(audit.take().is_none());
    }

    #[test]
    fn incomplete_walk_cannot_authorize_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = test_writer(root.path());
        for update in [Update::Full, Update::Tree] {
            let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
            assert!(writer.scan([Err(error.into())].into_iter(), update, |_| Ok(true)).is_err());
        }
    }

    #[test]
    fn error_only_first_batch_still_publishes_progress() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = test_writer(root.path());
        writer.db.execute("UPDATE state SET revision=7", []).unwrap();
        writer.progress.skipped = BATCH;
        writer.publish(&[], &[], Update::Full).unwrap();
        let reported = writer.shared.lock().unwrap();
        assert!(reported.scanning);
        assert!(!reported.initial_scan_complete);
        assert_eq!(reported.skipped, BATCH);
        assert_eq!(reported.revision, 7);
    }

    fn test_writer(root: &Path) -> Writer {
        Writer {
            watcher: None,
            root: root.to_owned(),
            db: cache(root).unwrap(),
            selection: vec![],
            parser: overlay::Overlay::new(),
            shared: Default::default(),
            progress: Progress { scanning: true, ..Default::default() },
            #[cfg(feature = "native-semantic")]
            engine: None,
        }
    }
}
