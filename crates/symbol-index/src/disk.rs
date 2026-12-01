//! SQLite-backed definition lookup for a single, already-built index generation.
//!
//! This module deliberately does not publish caches or decide freshness. A
//! caller must build into a new private staging path, validate provenance and
//! integrity, and publish it atomically before serving it.

use std::fs::OpenOptions;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::{Occurrence, PositionEncoding, Range, SymbolIndex, covers, span_len};

const APPLICATION_ID: i64 = 0x4a_42_52_44; // JBRD
const FORMAT_VERSION: i64 = 2;

/// An error opening, constructing or querying a definition index.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Codec(String),
    InvalidFormat,
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Sqlite(err) => write!(f, "{err}"),
            Self::Codec(err) => write!(f, "invalid index payload: {err}"),
            Self::InvalidFormat => write!(f, "unsupported definition index format"),
            Self::Cancelled => write!(f, "definition index construction was cancelled"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

/// The information needed to turn a definition into an LSP location.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DefinitionSite {
    pub path: String,
    pub range: Range,
    pub encoding: PositionEncoding,
}

/// A read-only definition index. Independent handles can be opened by separate
/// processes; each query observes the SQLite connection's current snapshot.
pub struct DiskDefinitionIndex {
    db: Connection,
}

impl DiskDefinitionIndex {
    /// Builds at a path that must not already exist. On failure the caller owns
    /// the unfinished file and any SQLite journal in its staging directory.
    /// The callback allows generation cancellation during large writes.
    pub fn create_new(
        path: &Path,
        index: &SymbolIndex,
        is_current: impl Fn() -> bool,
    ) -> Result<(), Error> {
        if !is_current() {
            return Err(Error::Cancelled);
        }
        OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE files(path TEXT PRIMARY KEY, occurrences BLOB NOT NULL) WITHOUT ROWID;
            CREATE TABLE symbols(id INTEGER PRIMARY KEY, symbol TEXT NOT NULL UNIQUE);
            CREATE TABLE definitions(symbol_id INTEGER NOT NULL, seq INTEGER NOT NULL, payload BLOB NOT NULL,
              PRIMARY KEY(symbol_id,seq)) WITHOUT ROWID;")?;
        let tx = db.transaction()?;
        {
            let mut insert = tx.prepare_cached("INSERT INTO symbols(id,symbol) VALUES(?1,?2)")?;
            for (id, symbol) in index.symbol_names.iter().enumerate() {
                if id.is_multiple_of(10_000) && !is_current() {
                    return Err(Error::Cancelled);
                }
                insert.execute(params![id as i64, symbol])?;
            }
        }
        {
            let mut files =
                tx.prepare_cached("INSERT INTO files(path,occurrences) VALUES(?1,?2)")?;
            for (i, (path, occurrences)) in index.occurrences.iter().enumerate() {
                if i.is_multiple_of(1000) && !is_current() {
                    return Err(Error::Cancelled);
                }
                let bytes =
                    rmp_serde::to_vec(occurrences).map_err(|e| Error::Codec(e.to_string()))?;
                files.execute(params![path, bytes])?;
            }
        }
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO definitions(symbol_id,seq,payload) VALUES(?1,?2,?3)",
            )?;
            let mut add_symbol =
                tx.prepare_cached("INSERT INTO symbols(id,symbol) VALUES(?1,?2)")?;
            let mut extras = rustc_hash::FxHashMap::default();
            for (seq, def) in index.definitions.iter().enumerate() {
                if seq.is_multiple_of(10_000) && !is_current() {
                    return Err(Error::Cancelled);
                }
                let id = if let Some(id) = index.symbol_ids.get(&def.symbol) {
                    *id as i64
                } else if let Some(id) = extras.get(&def.symbol) {
                    *id
                } else {
                    let id = (index.symbol_names.len() + extras.len()) as i64;
                    add_symbol.execute(params![id, def.symbol])?;
                    extras.insert(def.symbol.clone(), id);
                    id
                };
                let site = DefinitionSite {
                    path: def.path.clone(),
                    range: def.range,
                    encoding: def.encoding,
                };
                let payload = rmp_serde::to_vec(&site).map_err(|e| Error::Codec(e.to_string()))?;
                insert.execute(params![id, seq as i64, payload])?;
            }
        }
        if !is_current() {
            return Err(Error::Cancelled);
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", FORMAT_VERSION)?;
        tx.commit()?;
        db.close().map_err(|(_, err)| Error::Sqlite(err))?;
        Ok(())
    }

    /// Opens a generation read-only and checks its application and schema IDs.
    /// This does not check whole-file integrity or freshness.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if app != APPLICATION_ID || version != FORMAT_VERSION {
            return Err(Error::InvalidFormat);
        }
        Ok(Self { db })
    }

    /// Returns the same narrowest half-open occurrence as `SymbolIndex`.
    pub fn symbol_at(&self, path: &str, line: u32, col: u32) -> Result<Option<String>, Error> {
        let bytes: Option<Vec<u8>> = self
            .db
            .query_row("SELECT occurrences FROM files WHERE path=?1", [path], |r| r.get(0))
            .optional()?;
        let Some(bytes) = bytes else { return Ok(None) };
        let occurrences: Vec<Occurrence> =
            rmp_serde::from_slice(&bytes).map_err(|e| Error::Codec(e.to_string()))?;
        let mut best: Option<Occurrence> = None;
        for occ in occurrences {
            if occ.range.start_line > line {
                break;
            }
            if covers(&occ.range, line, col)
                && best.as_ref().is_none_or(|prev| span_len(&occ.range) < span_len(&prev.range))
            {
                best = Some(occ);
            }
        }
        match best {
            None => Ok(None),
            Some(occ) => Ok(Some(self.db.query_row(
                "SELECT symbol FROM symbols WHERE id=?1",
                [occ.symbol],
                |r| r.get(0),
            )?)),
        }
    }

    /// Returns distinct declaration sites in the original index's order.
    pub fn definition_sites(&self, symbol: &str) -> Result<Vec<DefinitionSite>, Error> {
        let mut stmt = self.db.prepare_cached("SELECT d.payload FROM definitions d JOIN symbols s ON s.id=d.symbol_id WHERE s.symbol=?1 ORDER BY d.seq")?;
        let mut rows = stmt.query([symbol])?;
        let mut defs = Vec::new();
        while let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            defs.push(rmp_serde::from_slice(&bytes).map_err(|e| Error::Codec(e.to_string()))?);
        }
        Ok(defs)
    }

    /// Checks SQLite's full database structure. Callers must still validate
    /// provenance, generation identity and any separate checksums.
    pub fn verify_integrity(&self) -> Result<(), Error> {
        let mut stmt = self.db.prepare("PRAGMA integrity_check")?;
        let mut rows = stmt.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let result: String = row.get(0)?;
            if result != "ok" {
                return Err(Error::Codec(result));
            }
            count += 1;
        }
        if count != 1 {
            return Err(Error::InvalidFormat);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message as _;
    use scip::types::{Document, Index, Occurrence, SymbolRole};

    fn sample() -> SymbolIndex {
        let mut index = Index::new();
        let mut source = Document::new();
        source.relative_path = "src/Use.java".into();
        let occurrence = |symbol: &str, range: Vec<i32>, definition: bool| {
            let mut occ = Occurrence::new();
            occ.symbol = symbol.into();
            occ.range = range;
            if definition {
                occ.symbol_roles = SymbolRole::Definition as i32;
            }
            occ
        };
        source.occurrences.push(occurrence("wide", vec![1, 0, 10], false));
        source.occurrences.push(occurrence("narrow", vec![1, 2, 5], false));
        index.documents.push(source);
        for path in ["src/A.java", "src/B.java", "src/A.java"] {
            let mut doc = Document::new();
            doc.relative_path = path.into();
            doc.occurrences.push(occurrence("narrow", vec![0, 0, 6], true));
            index.documents.push(doc);
        }
        let mut result = SymbolIndex::default();
        assert!(result.add_shard(&index.write_to_bytes().unwrap(), "sample"));
        result
    }

    #[test]
    fn disk_lookup_matches_in_memory_and_multiple_sites() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite");
        let index = sample();
        DiskDefinitionIndex::create_new(&path, &index, || true).unwrap();
        let disk = DiskDefinitionIndex::open(&path).unwrap();
        disk.verify_integrity().unwrap();
        for (file, line, col) in [
            ("src/Use.java", 1, 0),
            ("src/Use.java", 1, 3),
            ("src/Use.java", 1, 5),
            ("src/Use.java", 1, 10),
            ("missing", 0, 0),
        ] {
            assert_eq!(
                disk.symbol_at(file, line, col).unwrap().as_deref(),
                index.symbol_at(file, line, col)
            );
        }
        let expected = index.definition_sites("narrow");
        let actual = disk.definition_sites("narrow").unwrap();
        assert_eq!(actual.len(), 2);
        assert_eq!(
            actual.iter().map(|d| (&d.path, d.range)).collect::<Vec<_>>(),
            expected.iter().map(|d| (&d.path, d.range)).collect::<Vec<_>>()
        );
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.encoding, expected.encoding);
        }
        assert!(disk.definition_sites("missing").unwrap().is_empty());
        assert!(DiskDefinitionIndex::create_new(&path, &index, || true).is_err());
    }

    #[test]
    fn definitions_without_occurrences_keep_distinct_symbols_and_encodings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite");
        let mut index = sample();
        let mut a = index.definition("narrow").unwrap().clone();
        a.symbol = "direct-a".into();
        a.path = "src/DirectA.java".into();
        a.encoding = PositionEncoding::Utf8;
        index.insert(a.clone());
        let mut b = a.clone();
        b.symbol = "direct-b".into();
        b.path = "src/DirectB.java".into();
        b.encoding = PositionEncoding::Utf32;
        index.insert(b.clone());
        DiskDefinitionIndex::create_new(&path, &index, || true).unwrap();
        let disk = DiskDefinitionIndex::open(&path).unwrap();
        for def in [a, b] {
            let sites = disk.definition_sites(&def.symbol).unwrap();
            assert_eq!(sites.len(), 1);
            assert_eq!(
                (&sites[0].path, sites[0].range, sites[0].encoding),
                (&def.path, def.range, def.encoding)
            );
        }
    }

    #[test]
    fn rejects_wrong_format_and_cancelled_construction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wrong.sqlite");
        Connection::open(&path).unwrap();
        assert!(matches!(DiskDefinitionIndex::open(&path), Err(Error::InvalidFormat)));
        let path = temp.path().join("cancelled.sqlite");
        assert!(matches!(
            DiskDefinitionIndex::create_new(&path, &sample(), || false),
            Err(Error::Cancelled)
        ));
        assert!(!path.exists());

        let path = temp.path().join("partial.sqlite");
        let checks = std::cell::Cell::new(0);
        assert!(matches!(
            DiskDefinitionIndex::create_new(&path, &sample(), || {
                checks.set(checks.get() + 1);
                checks.get() < 3
            }),
            Err(Error::Cancelled)
        ));
        assert!(matches!(DiskDefinitionIndex::open(&path), Err(Error::InvalidFormat)));
    }
}
