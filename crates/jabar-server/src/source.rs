//! One writer per server. Readers see only committed batches, including deletions.
use crate::config::NativeConfig;
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use ignore::{IncrementalIgnore, WalkBuilder, overrides::OverrideBuilder};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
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
    wake: Arc<Sender<SourceChange>>,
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

fn walk(
    selection: &WalkBuilder,
    explicit: bool,
    scope: Option<PathBuf>,
) -> impl Iterator<Item = Result<PathBuf, ignore::Error>> + use<> {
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
        .filter_map(|entry| match entry {
            Ok(e) if e.file_type().is_some_and(|t| t.is_file()) && is_java(e.path()) => {
                Some(Ok(e.into_path()))
            }
            Err(e) => Some(Err(e)),
            _ => None,
        })
}

#[derive(Default)]
struct Changes {
    paths: BTreeMap<PathBuf, PathChange>,
    audit: bool,
}

impl Changes {
    fn add(&mut self, change: SourceChange) {
        let (path, kind) = match change {
            SourceChange::Path(path, kind) => (path, kind),
            SourceChange::Audit => {
                self.audit = true;
                return;
            }
            SourceChange::WatchLost => return,
        };
        let entry = self.paths.entry(path).or_insert(kind);
        *entry = (*entry).max(kind);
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
) -> Option<PathUpdate> {
    let relative = path.strip_prefix(root).ok()?;
    if !paths::workspace::relative(relative)
        || relative.parent().is_some_and(|dir| {
            dir.components().any(|part| excluded_dir(part.as_os_str(), explicit))
        })
    {
        return None;
    }
    let file_type = paths::workspace::checked_path(root, relative)
        .and_then(|path| path.symlink_metadata())
        .ok()
        .map(|meta| meta.file_type());
    if file_type.is_some_and(|t| t.is_dir()) || kind == PathChange::Tree && file_type.is_none() {
        let selected = file_type.is_some_and(|t| t.is_dir())
            && !relative.file_name().is_some_and(|name| excluded_dir(name, explicit))
            && !matcher.matched(relative, true).is_ignore();
        return Some(PathUpdate::Tree { selected });
    }
    is_java(path).then(|| {
        if file_type.is_some_and(|t| t.is_file()) && !matcher.matched(relative, false).is_ignore() {
            PathUpdate::ReadFile
        } else {
            PathUpdate::RemoveFile
        }
    })
}

struct Input {
    requests: Receiver<SourceChange>,
    notify: Weak<Sender<SourceChange>>,
    lost: Arc<AtomicBool>,
    explicit: bool,
}

impl Input {
    fn attach(&self, root: &Path) -> Option<SourceWatcher> {
        let notify = self.notify.clone();
        let lost = self.lost.clone();
        let explicit = self.explicit;
        SourceWatcher::start(
            root,
            move |path| !path.components().any(|part| excluded_dir(part.as_os_str(), explicit)),
            move |change| {
                if let Some(sender) = notify.upgrade() {
                    if matches!(change, SourceChange::WatchLost) {
                        lost.store(true, Ordering::Release);
                    }
                    if sender.len() >= EVENT_CAPACITY - CLIENT_RESERVE
                        || sender.try_send(change).is_err()
                    {
                        lost.store(true, Ordering::Release);
                    }
                }
            },
        )
        .map_err(|error| tracing::warn!(%error, "native watch unavailable; using periodic source audits"))
        .ok()
    }

    fn ready(&self, first: Option<SourceChange>) -> Option<Changes> {
        let mut changes = Changes::default();
        if let Some(first) = first {
            changes.add(first);
        }
        // Drain each currently queued item at most once, even during a burst.
        for _ in 0..self.requests.len().max(1) {
            match self.requests.try_recv() {
                Ok(change) => changes.add(change),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => break,
            }
        }
        Some(changes)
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
    due: Instant,
    recover_after: Instant,
    reason: AuditReason,
}

impl Audit {
    fn new() -> Self {
        let now = Instant::now();
        Self { due: now, recover_after: now, reason: AuditReason::Routine }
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
        files: impl Iterator<Item = Result<PathBuf, ignore::Error>>,
        update: Update,
        mut between_batches: impl FnMut(&mut Self) -> Result<bool>,
    ) -> Result<bool> {
        let mut batch = Vec::with_capacity(BATCH);
        for entry in files {
            match entry {
                Ok(path) => batch.push(path),
                Err(_) if update == Update::Full => self.progress.skipped += 1,
                Err(_) => {}
            }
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
        let complete = self.scan(walk(options, input.explicit, None), Update::Full, |writer| {
            let Some(changes) = input.ready(None) else { return Ok(false) };
            writer.refresh(options, input.explicit, changes, audit)?;
            Ok(true)
        })?;
        if complete {
            self.finish()?;
        }
        Ok(complete)
    }

    fn refresh(
        &mut self,
        options: &WalkBuilder,
        explicit: bool,
        changes: Changes,
        audit: &mut Audit,
    ) -> Result<()> {
        if changes.audit {
            audit.request();
        }
        if changes.paths.is_empty() {
            return Ok(());
        }
        let mut matcher = options.build_matchers().remove(0);
        let mut files = Vec::new();
        let mut removed = Vec::new();
        let mut trees = BTreeMap::new();
        // Client hints are verified before any directory work.
        let mut pending: Vec<_> = changes.paths.into_iter().collect();
        pending.sort_unstable_by_key(|(_, kind)| *kind != PathChange::Priority);
        for (path, kind) in pending {
            if path == self.root {
                audit.request();
                continue;
            }
            match classify_path(&self.root, explicit, &mut matcher, &path, kind) {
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
            self.publish(first, &removed, Update::Files)?;
        }
        for batch in rest.chunks(BATCH) {
            self.publish(batch, &[], Update::Files)?;
        }
        // Larger moves may report descendant directories as well. Walking
        // the nearest changed ancestor covers them in one traversal.
        let mut previous: Option<PathBuf> = None;
        for (path, selected) in trees {
            if previous.as_ref().is_some_and(|parent| path.starts_with(parent)) {
                continue;
            }
            self.refresh_tree(options, explicit, &path, selected)?;
            previous = Some(path);
        }
        if !self.progress.scanning {
            self.semantic_update()?;
        }
        Ok(())
    }

    fn refresh_tree(
        &mut self,
        options: &WalkBuilder,
        explicit: bool,
        path: &Path,
        selected: bool,
    ) -> Result<()> {
        if selected {
            self.db.execute("DELETE FROM subtree", [])?;
            self.scan(walk(options, explicit, Some(path.to_owned())), Update::Tree, |_| Ok(true))?;
        }
        let Some(relative) = path.strip_prefix(&self.root)?.to_str() else { return Ok(()) };
        let lower = format!("{relative}{}", std::path::MAIN_SEPARATOR);
        let upper =
            format!("{relative}{}", char::from_u32(std::path::MAIN_SEPARATOR as u32 + 1).unwrap());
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
        let mut watcher = None;
        let mut audit = Audit::new();
        loop {
            let reason = audit.take();
            let result = if let Some(reason) = reason {
                if reason == AuditReason::Recovery || watcher.is_none() {
                    drop(watcher.take());
                    watcher = input.attach(&self.root);
                    self.progress.watching = watcher.is_some();
                }
                let result = self.full_scan(&options, &input, &mut audit);
                if matches!(result, Ok(false)) {
                    return;
                }
                self.progress.scanning = false;
                audit.completed(reason, watcher.is_some());
                result.map(|_| ())
            } else {
                let first = match input.requests.recv_deadline(audit.due) {
                    Ok(first) => first,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                if matches!(first, SourceChange::Path(_, PathChange::File | PathChange::Tree)) {
                    std::thread::sleep(COALESCE);
                }
                let Some(changes) = input.ready(Some(first)) else { return };
                self.refresh(&options, input.explicit, changes, &mut audit)
            };
            if let Err(ref error) = result {
                tracing::warn!(%error, "native source index update failed");
            }
            if input.lost.swap(false, Ordering::AcqRel) || result.is_err() {
                audit.recover();
            }
            if result.is_err() || reason.is_some() {
                self.progress.error = result.err().map(|err| err.to_string());
            }
            self.report();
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
        let mut files = walk(&options, explicit, None).peekable();
        if !allow_empty && files.peek().is_none() {
            return Ok(None);
        }
        let db = cache(root)?;
        db.execute_batch(
            "CREATE TEMP TABLE seen(path TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TEMP TABLE subtree(path TEXT PRIMARY KEY) WITHOUT ROWID;",
        )?;
        let (send, requests) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let wake = Arc::new(send);
        let input = Input {
            requests,
            notify: Arc::downgrade(&wake),
            lost: Arc::new(AtomicBool::new(false)),
            explicit,
        };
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
        let first: Vec<_> = files
            .by_ref()
            .take(BATCH)
            .filter_map(|entry| entry.map_err(|_| writer.progress.skipped += 1).ok())
            .collect();
        writer.scan_batch(&first, Update::Full)?;
        // Registration may traverse the workspace on some platforms. Publish
        // the first declarations before it starts, then restart discovery
        // under the watch so edits during registration cannot be missed.
        std::thread::spawn(move || writer.run(options, input));
        Ok(Some(Self {
            root: root.to_owned(),
            progress,
            wake,
            #[cfg(feature = "native-semantic")]
            semantic,
        }))
    }

    pub fn progress(&self) -> Progress {
        self.progress.lock().unwrap().clone()
    }
    pub fn reconcile(&self) -> Result<()> {
        self.wake.try_send(SourceChange::Audit).context("source worker is busy")
    }
    pub fn prioritize(&self, path: &str) -> Result<()> {
        let relative = Path::new(path);
        anyhow::ensure!(
            paths::workspace::relative(relative)
                && relative.extension().is_some_and(|e| e == "java"),
            "expected a workspace-relative Java path"
        );
        let file = paths::workspace::checked_path(&self.root, relative)?;
        self.wake
            .try_send(SourceChange::Path(file, PathChange::Priority))
            .context("source worker is busy")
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
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(FileUpdate::Unavailable { removed: remove_file(tx, relative)? });
    };
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return Ok(FileUpdate::Unavailable { removed: remove_file(tx, relative)? });
    }
    let Some(text) = paths::workspace::source(root, relative) else {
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
        std::fs::rename(destination.join("A.java"), root.join("B.java")).unwrap();
        until(|| indexed_path(&index, "SavedVersion") == Some(PathBuf::from("B.java")));
        std::fs::remove_file(root.join("B.java")).unwrap();
        until(|| {
            let progress = index.progress();
            progress.indexed == 0
                && progress.discovered == 0
                && indexed_path(&index, "SavedVersion").is_none()
        });
        assert!(!index.progress().scanning);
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
    fn error_only_first_batch_still_publishes_progress() {
        let root = tempfile::tempdir().unwrap();
        let db = cache(root.path()).unwrap();
        db.execute("UPDATE state SET revision=7", []).unwrap();
        let mut writer = Writer {
            root: root.path().to_owned(),
            db,
            selection: vec![],
            parser: overlay::Overlay::new(),
            shared: Default::default(),
            progress: Progress { scanning: true, skipped: BATCH, ..Default::default() },
            #[cfg(feature = "native-semantic")]
            engine: None,
        };
        writer.publish(&[], &[], Update::Full).unwrap();
        let reported = writer.shared.lock().unwrap();
        assert!(reported.scanning);
        assert!(!reported.initial_scan_complete);
        assert_eq!(reported.skipped, BATCH);
        assert_eq!(reported.revision, 7);
    }
}
