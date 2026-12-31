//! One writer per server. Readers see only committed batches, including deletions.
use crate::config::NativeConfig;
use anyhow::{Context, Result};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use symbol_index::Definition;

use paths::workspace::MAX_SOURCE_BYTES;
const BATCH: usize = 32;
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
    /// A full discovery pass has committed for this source selection.
    pub initial_scan_complete: bool,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct SourceIndex {
    root: PathBuf,
    progress: Arc<Mutex<Progress>>,
    wake: crossbeam_channel::Sender<Option<PathBuf>>,
    #[cfg(feature = "native-semantic")]
    pub semantic: crate::semantic::Snapshot,
}

fn walk(
    root: &Path,
    config: &NativeConfig,
) -> Result<impl Iterator<Item = Result<PathBuf, ignore::Error>> + use<>> {
    let mut rules = OverrideBuilder::new(root);
    for pattern in &config.include {
        rules.add(pattern)?;
    }
    for pattern in &config.exclude {
        rules.add(&format!("!{pattern}"))?;
    }
    let mut walk = WalkBuilder::new(root);
    let explicit = !config.include.is_empty();
    walk.hidden(false)
        .require_git(false)
        .follow_links(false)
        .overrides(rules.build()?)
        .filter_entry(move |entry| {
            if !entry.file_type().is_some_and(|t| t.is_dir()) {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            entry.depth() == 0
                || (!matches!(name.as_ref(), ".git" | ".jabar" | "node_modules")
                    && (explicit
                        || (!matches!(name.as_ref(), "build" | "target")
                            && !name.starts_with("bazel-"))))
        });
    Ok(walk.build().filter_map(|entry| match entry {
        Ok(e)
            if e.file_type().is_some_and(|t| t.is_file())
                && e.path().extension().is_some_and(|ext| ext == "java") =>
        {
            Some(Ok(e.into_path()))
        }
        Err(e) => Some(Err(e)),
        _ => None,
    }))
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
    fn publish(&mut self, batch: &[PathBuf], verify: bool) -> Result<()> {
        // Even an all-error first batch must publish scanning, skipped
        // and the current database revision before readers see the index.
        let tx = self.db.transaction()?;
        for path in batch {
            if let Some(relative) = path.strip_prefix(&self.root)?.to_str() {
                update_file(
                    &tx,
                    &mut self.parser,
                    &self.root,
                    relative,
                    verify,
                    &mut self.progress,
                )?;
            } else {
                self.progress.skipped += 1
            }
        }
        self.progress.revision = tx.query_row("SELECT revision FROM state", [], |r| r.get(0))?;
        tx.commit()?;
        self.report();
        Ok(())
    }

    fn report(&self) {
        *self.shared.lock().unwrap() = self.progress.clone();
    }

    fn scan(
        &mut self,
        files: impl Iterator<Item = Result<PathBuf, ignore::Error>>,
        verify: bool,
        wake: &crossbeam_channel::Receiver<Option<PathBuf>>,
    ) -> Result<()> {
        let mut batch = Vec::with_capacity(BATCH);
        for entry in files {
            match wake.try_recv() {
                Ok(Some(path)) => self.publish(&[path], true)?,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
                _ => {}
            }
            match entry {
                Ok(path) => {
                    self.progress.discovered += 1;
                    batch.push(path)
                }
                Err(_) => self.progress.skipped += 1,
            }
            if batch.len() == BATCH {
                self.publish(&batch, verify)?;
                batch.clear();
            }
        }
        self.publish(&batch, verify)?;
        self.finish()
    }

    fn finish(&mut self) -> Result<()> {
        let tx = self.db.transaction()?;
        if tx.execute("DELETE FROM files WHERE path NOT IN (SELECT path FROM seen)", [])? != 0 {
            tx.execute("UPDATE state SET revision=revision+1", [])?;
        }
        self.progress.revision = tx.query_row("SELECT revision FROM state", [], |r| r.get(0))?;
        tx.execute("DELETE FROM seen", [])?;
        tx.execute("INSERT OR REPLACE INTO discovery VALUES (1, ?)", [&self.selection])?;
        tx.commit()?;
        self.progress.initial_scan_complete = true;
        #[cfg(feature = "native-semantic")]
        if let Some(engine) = &mut self.engine {
            engine.update(&self.root, &self.db, self.progress.revision)?
        }
        Ok(())
    }

    fn run(
        mut self,
        config: NativeConfig,
        initial: impl Iterator<Item = Result<PathBuf, ignore::Error>>,
        wake: crossbeam_channel::Receiver<Option<PathBuf>>,
    ) {
        let mut full_scan = std::time::Instant::now();
        let mut result = self.scan(initial, true, &wake);
        loop {
            self.progress.scanning = false;
            self.progress.error = result.err().map(|err| err.to_string());
            self.report();
            let priority = match wake.recv_timeout(Duration::from_secs(2)) {
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                Ok(path) => path,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
            };
            self.progress = Progress {
                scanning: true,
                revision: self.progress.revision,
                initial_scan_complete: self.progress.initial_scan_complete,
                ..Default::default()
            };
            self.report();
            let verify = full_scan.elapsed() >= Duration::from_secs(30);
            if verify {
                full_scan = std::time::Instant::now();
            }
            result = (|| {
                self.db.execute("DELETE FROM seen", [])?;
                if let Some(path) = priority {
                    self.publish(&[path], true)?
                }
                let entries = walk(&self.root, &config)?;
                self.scan(entries, verify, &wake)
            })();
        }
    }
}

impl SourceIndex {
    pub fn start(root: &Path, config: &NativeConfig) -> Result<Option<Self>> {
        // Only the workspace root may be an alias (e.g. /var on macOS).
        // Pin it for the writer and readers, retaining the client's URI in
        // the server and checking every cache-relative component separately.
        let canonical = root.canonicalize()?;
        let root = canonical.as_path();
        let mut files = walk(root, config)?.peekable();
        if files.peek().is_none() {
            return Ok(None);
        }
        let db = cache(root)?;
        db.execute_batch("CREATE TEMP TABLE seen(path TEXT PRIMARY KEY) WITHOUT ROWID;")?;
        let (wake, rx) = crossbeam_channel::bounded(1);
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
        writer.progress.discovered = first.len();
        writer.publish(&first, true)?;
        let config = config.clone();
        std::thread::spawn(move || writer.run(config, files, rx));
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
    pub fn reconcile(&self) {
        let _ = self.wake.try_send(None);
    }
    pub fn prioritize(&self, path: &str) -> Result<()> {
        let relative = Path::new(path);
        anyhow::ensure!(
            relative.components().all(|c| matches!(c, std::path::Component::Normal(_)))
                && relative.extension().is_some_and(|e| e == "java"),
            "expected a workspace-relative Java path"
        );
        let file = paths::workspace::checked_path(&self.root, relative)?;
        self.wake.try_send(Some(file)).context("source worker is busy")
    }
    pub fn matches_disk(&self, db: &Connection, root: &Path, path: &str) -> bool {
        let Ok(expected) = db.query_row("SELECT hash FROM files WHERE path=?", [path], |row| {
            row.get::<_, Vec<u8>>(0)
        }) else {
            return false;
        };
        let matches = crate::freshness::digest(root, path).as_ref() == Some(&expected);
        if !matches {
            self.reconcile()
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

fn update_file(
    tx: &rusqlite::Transaction<'_>,
    parser: &mut overlay::Overlay,
    root: &Path,
    relative: &str,
    verify: bool,
    progress: &mut Progress,
) -> Result<()> {
    let path = root.join(relative);
    if tx.execute("INSERT OR IGNORE INTO seen VALUES(?)", [relative])? == 0 {
        return Ok(());
    }
    let Ok(meta) = path.symlink_metadata() else {
        progress.skipped += 1;
        return Ok(());
    };
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        progress.skipped += 1;
        return Ok(());
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_nanos()).ok());
    if !verify
        && modified.is_some()
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE path=?1 AND modified=?2 AND size=?3)",
            params![relative, modified, meta.len() as i64],
            |r| r.get::<_, bool>(0),
        )?
    {
        progress.indexed += 1;
        progress.reused += 1;
        return Ok(());
    }
    let Some(text) = paths::workspace::source(root, relative) else {
        progress.skipped += 1;
        return Ok(());
    };

    let hash = Sha256::digest(text.as_bytes());
    let old: Option<Vec<u8>> =
        tx.query_row("SELECT hash FROM files WHERE path=?", [relative], |r| r.get(0)).optional()?;
    if old.as_deref() == Some(hash.as_slice()) {
        progress.reused += 1;
        tx.execute(
            "UPDATE files SET modified=?1 WHERE path=?2 AND modified IS NOT ?1",
            params![modified, relative],
        )?;
    } else {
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
    }
    progress.indexed += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        writer.publish(&[], true).unwrap();
        let reported = writer.shared.lock().unwrap();
        assert!(reported.scanning);
        assert!(!reported.initial_scan_complete);
        assert_eq!(reported.skipped, BATCH);
        assert_eq!(reported.revision, 7);
    }
}
