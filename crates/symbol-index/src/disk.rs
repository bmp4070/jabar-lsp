//! Immutable partitioned SQLite navigation index.
mod navigation;
mod segments;
use crate::{Occurrence, PositionEncoding, Range, SymbolIndex};
pub use navigation::Query;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
pub use segments::{Segments, after_prune, verified_pieces};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const APPLICATION_ID: i64 = 0x4a_42_52_44;
// 7: occurrences carry their SCIP roles, so equal-range selection is semantic
// rather than a function of interning order.
const FORMAT_VERSION: i64 = 7;
pub const PIECES: usize = 16;
const _: () = assert!(PIECES > 0 && PIECES <= u16::BITS as usize);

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
            Self::Io(e) => write!(f, "{e}"),
            Self::Sqlite(e) => write!(f, "{e}"),
            Self::Codec(e) => write!(f, "invalid index payload: {e}"),
            Self::InvalidFormat => write!(f, "unsupported definition index format"),
            Self::Cancelled => write!(f, "definition index construction was cancelled"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionSite {
    pub path: String,
    pub range: Range,
    pub encoding: PositionEncoding,
}
/// [`crate::SymbolResolution`] detached from the view it was computed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedResolution {
    pub selected: Option<String>,
    pub candidates: Vec<String>,
    pub reason: crate::ResolutionReason,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceMetadata {
    #[serde(default)]
    stamp: Option<segments::Stamp>,
    pub input_checksum: [u8; 32],
    pub checksum: [u8; 32],
    pub bytes: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceBuildStats {
    pub reused_pieces: usize,
    pub skipped_fingerprints: usize,
    pub new_piece_bytes: u64,
    pub copied_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct PackedFile {
    symbols: Vec<String>,
    occurrences: Vec<Occurrence>,
}

pub fn bucket(key: &str) -> usize {
    usize::from(Sha256::digest(key.as_bytes())[0]) % PIECES
}
pub fn piece_path(root: &Path, part: usize) -> std::path::PathBuf {
    root.join(format!("part-{part:02}.sqlite"))
}
fn file_hash(path: &Path, current: &impl Fn() -> bool) -> Result<(u64, [u8; 32]), Error> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    let mut h = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        if !current() {
            return Err(Error::Cancelled);
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok((size, h.finalize().into()))
}
fn hash_record(hash: &mut Sha256, tag: u8, key: &str, value: &[u8]) {
    hash.update([tag]);
    hash.update((key.len() as u64).to_be_bytes());
    hash.update(key.as_bytes());
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value);
}
fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    let bytes = rmp_serde::to_vec(value).map_err(|e| Error::Codec(e.to_string()))?;
    // 0xc1 is reserved by MessagePack, so raw small rows need no envelope.
    if bytes.len() >= 256 {
        let mut compressed = vec![0xc1];
        compressed.extend(lz4_flex::compress_prepend_size(&bytes));
        if compressed.len() < bytes.len() {
            return Ok(compressed);
        }
    }
    Ok(bytes)
}
fn packed_file(
    index: &SymbolIndex,
    occurrences: &[Occurrence],
    current: &impl Fn() -> bool,
) -> Result<Vec<u8>, Error> {
    let mut ids = rustc_hash::FxHashMap::<u32, u32>::default();
    let mut symbols = Vec::new();
    let mut packed = Vec::with_capacity(occurrences.len());
    for (i, o) in occurrences.iter().enumerate() {
        if i.is_multiple_of(10_000) && !current() {
            return Err(Error::Cancelled);
        }
        let local = if let Some(&id) = ids.get(&o.symbol) {
            id
        } else {
            let name = index.symbol_names.get(o.symbol as usize).ok_or(Error::InvalidFormat)?;
            let id = u32::try_from(symbols.len()).map_err(|_| Error::InvalidFormat)?;
            ids.insert(o.symbol, id);
            symbols.push(name.clone());
            id
        };
        packed.push(Occurrence { range: o.range, symbol: local, roles: o.roles });
    }
    encode(&PackedFile { symbols, occurrences: packed })
}
fn create_piece(
    path: &Path,
    source: Option<&SymbolIndex>,
    files: &[(String, Vec<u8>)],
    defs: &[(String, Vec<u8>)],
    extra: &[navigation::Row<'_>],
    count: usize,
    current: &impl Fn() -> bool,
) -> Result<(), Error> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    // Keep the large payloads out of the navigation key B-tree. A
    // multi-megabyte posting list in an interior node stalls bulk inserts.
    db.execute_batch(
        "PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;
         PRAGMA cache_size=-65536;
         CREATE TABLE files(path TEXT PRIMARY KEY,payload BLOB NOT NULL) WITHOUT ROWID;
         CREATE TABLE definitions(id INTEGER PRIMARY KEY,symbol TEXT UNIQUE,payload BLOB NOT NULL,ordinal INTEGER);
         CREATE TABLE navigation(kind INTEGER,key TEXT,payload BLOB NOT NULL,ordinal INTEGER,PRIMARY KEY(kind,key));"
    )?;
    let tx = db.transaction()?;
    {
        let mut insert = tx.prepare_cached("INSERT INTO files VALUES(?1,?2)")?;
        for (i, (path, bytes)) in files.iter().enumerate() {
            if i.is_multiple_of(1000) && !current() {
                return Err(Error::Cancelled);
            }
            insert.execute(params![path, bytes])?;
        }
    }
    {
        let mut insert = tx.prepare_cached("INSERT INTO definitions VALUES(?1,?2,?3,?4)")?;
        for (i, (symbol, bytes)) in defs.iter().enumerate() {
            if i.is_multiple_of(10000) && !current() {
                return Err(Error::Cancelled);
            }
            insert.execute(params![
                i as i64 + 1,
                symbol,
                bytes,
                source.and_then(|s| s.symbol_ids.get(symbol))
            ])?;
        }
    }
    if !current() {
        return Err(Error::Cancelled);
    }
    {
        let mut insert = tx.prepare("INSERT INTO navigation VALUES(?1,?2,?3,?4)")?;
        for (i, navigation::Row(kind, key, bytes)) in extra.iter().enumerate() {
            if i.is_multiple_of(1000) && !current() {
                return Err(Error::Cancelled);
            }
            insert.execute(params![
                kind,
                key,
                bytes,
                source.and_then(|s| s.symbol_ids.get(*key))
            ])?;
        }
    }
    tx.execute_batch("CREATE TABLE stats(n INTEGER NOT NULL)")?;
    tx.execute("INSERT INTO stats VALUES(?1)", [count as i64])?;
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", FORMAT_VERSION)?;
    tx.commit()?;
    db.close().map_err(|(_, e)| Error::Sqlite(e))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

/// Conservative bucket union for shards added, removed, or changed.
///
/// The caller must validate that both footprint lists cover the complete shard
/// sets and that symbol intern order is identical before using this mask to
/// skip data. Otherwise, equal-range tie ordering can change in other buckets.
pub fn affected_shard_buckets(old: &[crate::ShardFootprint], new: &[crate::ShardFootprint]) -> u16 {
    use std::collections::HashMap;
    let old_by_path: HashMap<_, _> = old.iter().map(|item| (&item.shard.path, item)).collect();
    let new_by_path: HashMap<_, _> = new.iter().map(|item| (&item.shard.path, item)).collect();
    let mut affected = 0u16;
    for item in old {
        match new_by_path.get(&item.shard.path) {
            Some(next) if next.shard == item.shard => {}
            Some(next) => affected |= item.bucket_mask | next.bucket_mask,
            None => affected |= item.bucket_mask,
        }
    }
    for item in new {
        if !old_by_path.contains_key(&item.shard.path) {
            affected |= item.bucket_mask;
        }
    }
    affected
}

/// Identifies the exact intern order used to break equal-range ties.
pub fn symbol_order_checksum(
    index: &SymbolIndex,
    current: impl Fn() -> bool,
) -> Result<[u8; 32], Error> {
    let mut hash = Sha256::new();
    hash.update(b"jabar-symbol-order-v1");
    for (i, symbol) in index.symbol_names.iter().enumerate() {
        if i.is_multiple_of(10_000) && !current() {
            return Err(Error::Cancelled);
        }
        hash.update((symbol.len() as u64).to_be_bytes());
        hash.update(symbol.as_bytes());
    }
    Ok(hash.finalize().into())
}

fn reuse_piece(
    source: &Path,
    dest: &Path,
    metadata: &PieceMetadata,
    current: &impl Fn() -> bool,
) -> Result<Option<u64>, Error> {
    match file_hash(source, current) {
        Ok((bytes, checksum)) if bytes == metadata.bytes && checksum == metadata.checksum => {
            if fs::hard_link(source, dest).is_ok() {
                Ok(Some(0))
            } else {
                let bytes = fs::copy(source, dest)?;
                File::open(dest)?.sync_all()?;
                Ok(Some(bytes))
            }
        }
        Err(Error::Cancelled) => Err(Error::Cancelled),
        _ => Ok(None),
    }
}

pub struct DiskDefinitionIndex {
    // One lock per immutable piece. Hold it only to fetch bytes, never
    // while decoding, scanning catalogs or checking the workspace.
    db: Vec<Mutex<Connection>>,
    names: Vec<navigation::Catalog>,
    segments: Option<Segments>,
    paths: Vec<OnceLock<Vec<String>>>,
    count: usize,
}
impl DiskDefinitionIndex {
    /// Builds a new immutable generation. Reuses matching, checksum-verified
    /// pieces from a previous generation via hard links, falling back to copy.
    pub fn create_with_reuse(
        path: &Path,
        index: &SymbolIndex,
        previous: Option<(&Path, &[PieceMetadata])>,
        current: impl Fn() -> bool,
    ) -> Result<Vec<PieceMetadata>, Error> {
        Self::create_with_reuse_affected(path, index, previous, None, current)
            .map(|(pieces, _)| pieces)
    }

    /// `affected` is a conservative bucket mask proved from complete shard
    /// footprints and identical symbol ordering. `None` fingerprints all data.
    pub fn create_with_reuse_affected(
        path: &Path,
        index: &SymbolIndex,
        previous: Option<(&Path, &[PieceMetadata])>,
        affected: Option<u16>,
        current: impl Fn() -> bool,
    ) -> Result<(Vec<PieceMetadata>, PieceBuildStats), Error> {
        if !current() {
            return Err(Error::Cancelled);
        }
        fs::create_dir(path)?;
        let mut pre_reused = vec![None; PIECES];
        let mut reused_pieces = 0usize;
        let mut copied_bytes = 0u64;
        if let (Some(mask), Some((base, metadata))) = (affected, previous) {
            for (part, slot) in pre_reused.iter_mut().enumerate() {
                if mask & (1u16 << part) != 0 {
                    continue;
                }
                let Some(piece) = metadata.get(part) else {
                    continue;
                };
                if let Some(copied) =
                    reuse_piece(&piece_path(base, part), &piece_path(path, part), piece, &current)?
                {
                    copied_bytes += copied;
                    reused_pieces += 1;
                    *slot = Some(piece.clone());
                }
            }
        }
        let mut files: Vec<Vec<&String>> = (0..PIECES).map(|_| Vec::new()).collect();
        let mut defs: Vec<Vec<&String>> = (0..PIECES).map(|_| Vec::new()).collect();
        for (i, path) in index.occurrences.keys().enumerate() {
            if i.is_multiple_of(10_000) && !current() {
                return Err(Error::Cancelled);
            }
            let part = bucket(path);
            if pre_reused[part].is_none() {
                files[part].push(path);
            }
        }
        for (i, symbol) in index.by_symbol.keys().enumerate() {
            if i.is_multiple_of(10_000) && !current() {
                return Err(Error::Cancelled);
            }
            let part = bucket(symbol);
            if pre_reused[part].is_none() {
                defs[part].push(symbol);
            }
        }
        let mut keys: [Vec<_>; PIECES] = Default::default();
        for (i, (kind, key)) in navigation::keys(index).enumerate() {
            if i.is_multiple_of(10000) && !current() {
                return Err(Error::Cancelled);
            }
            let part = bucket(key);
            if pre_reused[part].is_none() {
                keys[part].push((kind, key));
            }
        }
        let mut result = Vec::with_capacity(PIECES);
        let mut new_piece_bytes = 0u64;
        let skipped_fingerprints = reused_pieces;
        for part in 0..PIECES {
            if !current() {
                return Err(Error::Cancelled);
            }
            if let Some(piece) = pre_reused[part].take() {
                result.push(piece);
                continue;
            }
            files[part].sort_unstable();
            defs[part].sort_unstable();
            let mut hash = Sha256::new();
            hash.update(b"jabar-definition-piece-v5");
            let mut file_rows = Vec::with_capacity(files[part].len());
            for (i, path) in files[part].iter().enumerate() {
                if i.is_multiple_of(1000) && !current() {
                    return Err(Error::Cancelled);
                }
                let bytes = packed_file(index, &index.occurrences[*path], &current)?;
                hash_record(&mut hash, b'f', path, &bytes);
                file_rows.push(((*path).clone(), bytes));
            }
            let mut def_rows = Vec::with_capacity(defs[part].len());
            for (i, symbol) in defs[part].iter().enumerate() {
                if i.is_multiple_of(10000) && !current() {
                    return Err(Error::Cancelled);
                }
                let bytes = encode(&index.definition_sites(symbol))?;
                hash_record(&mut hash, b'd', symbol, &bytes);
                def_rows.push(((*symbol).clone(), bytes));
            }
            let extra = navigation::rows(index, &defs[part], &mut keys[part], false, &current)?;
            for navigation::Row(kind, key, bytes) in &extra {
                hash_record(&mut hash, *kind, key, bytes);
            }
            let input_checksum: [u8; 32] = hash.finalize().into();
            let dest = piece_path(path, part);
            let old = previous
                .and_then(|(p, meta)| meta.get(part).map(|m| (p, m)))
                .filter(|(_, m)| m.input_checksum == input_checksum);
            let reused = if let Some((base, meta)) = old {
                let source = piece_path(base, part);
                if let Some(copied) = reuse_piece(&source, &dest, meta, &current)? {
                    copied_bytes += copied;
                    Some(meta.clone())
                } else {
                    None
                }
            } else {
                None
            };
            let metadata = match reused {
                Some(m) => {
                    reused_pieces += 1;
                    m
                }
                None => {
                    create_piece(
                        &dest,
                        None,
                        &file_rows,
                        &def_rows,
                        &extra,
                        defs[part]
                            .iter()
                            .map(|s| 1 + index.other_definition_sites.get(*s).map_or(0, Vec::len))
                            .sum(),
                        &current,
                    )?;
                    let (bytes, checksum) = file_hash(&dest, &current)?;
                    new_piece_bytes += bytes;
                    PieceMetadata { input_checksum, checksum, bytes, stamp: None }
                }
            };
            result.push(metadata);
        }
        File::open(path)?.sync_all()?;
        tracing::info!(
            reused_pieces,
            skipped_fingerprints,
            rebuilt_pieces = PIECES - reused_pieces,
            new_piece_bytes,
            copied_bytes,
            "definition cache pieces prepared"
        );
        Ok((
            result,
            PieceBuildStats { reused_pieces, skipped_fingerprints, new_piece_bytes, copied_bytes },
        ))
    }
    pub fn create_new(
        path: &Path,
        index: &SymbolIndex,
        current: impl Fn() -> bool,
    ) -> Result<(), Error> {
        Self::create_with_reuse(path, index, None, current).map(|_| ())
    }
    pub fn definition_count(&self) -> usize {
        self.count
    }
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::open_parts(path, None)
    }
    fn open_parts(path: &Path, segments: Option<Segments>) -> Result<Self, Error> {
        let n = segments.as_ref().map_or(PIECES, |s| s.ends.len());
        if !path.is_dir() {
            return Err(Error::InvalidFormat);
        }
        let mut count = 0;
        let mut db = Vec::with_capacity(n);
        for part in 0..n {
            if !piece_path(path, part).is_file() {
                return Err(Error::InvalidFormat);
            }
            let connection = Connection::open_with_flags(
                piece_path(path, part),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let app: i64 = connection.pragma_query_value(None, "application_id", |r| r.get(0))?;
            let version: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if app != APPLICATION_ID || version != FORMAT_VERSION {
                return Err(Error::InvalidFormat);
            }
            count +=
                connection.query_row("SELECT n FROM stats", [], |r| r.get::<_, u32>(0))? as usize;
            db.push(Mutex::new(connection));
        }
        if let Some(s) = &segments {
            count = count
                .checked_sub(s.duplicates.iter().map(Vec::len).sum())
                .ok_or(Error::InvalidFormat)?;
        }
        Ok(Self {
            db,
            names: (0..n).map(|_| Default::default()).collect(),
            paths: (0..n).map(|_| Default::default()).collect(),
            count,
            segments,
        })
    }
    pub fn symbol_at(&self, path: &str, line: u32, col: u32) -> Result<Option<String>, Error> {
        Ok(self.file_view(path)?.symbol_at(path, line, col).map(str::to_owned))
    }
    /// The same deterministic resolution as [`SymbolIndex::resolve_at`], owned.
    pub fn resolve_at(&self, path: &str, line: u32, col: u32) -> Result<OwnedResolution, Error> {
        let view = self.file_view(path)?;
        let resolved = view.resolve_at(path, line, col);
        Ok(OwnedResolution {
            selected: resolved.selected.map(str::to_owned),
            candidates: resolved.candidates.into_iter().map(str::to_owned).collect(),
            reason: resolved.reason,
        })
    }
    pub fn definition_sites(&self, symbol: &str) -> Result<Vec<DefinitionSite>, Error> {
        Ok(self
            .definitions(symbol)?
            .into_iter()
            .map(|d| DefinitionSite { path: d.path, range: d.range, encoding: d.encoding })
            .collect())
    }
    pub fn verify_integrity(&self) -> Result<(), Error> {
        for db in &self.db {
            let db = db.lock().map_err(|_| Error::InvalidFormat)?;
            let mut stmt = db.prepare("PRAGMA integrity_check")?;
            let mut rows = stmt.query([])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                if row.get::<_, String>(0)? != "ok" {
                    return Err(Error::InvalidFormat);
                }
                count += 1;
            }
            if count != 1 {
                return Err(Error::InvalidFormat);
            }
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
    fn concurrent_navigation_preserves_unicode_multiline_ranges_and_shadowing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pieces");
        let long = format!("java {}#", "東京".repeat(200));
        let mut index = sample();
        let mut doc = Document::new();
        doc.relative_path = "src/東京.java".into();
        let mut occ = Occurrence::new();
        occ.symbol = long.clone();
        occ.range = vec![2, 4, 4, 1];
        let mut shard = Index::new();
        doc.occurrences.push(occ);
        shard.documents.push(doc);
        assert!(index.add_shard(&shard.write_to_bytes().unwrap(), "multiline"));
        let mut def = index.definition("narrow").unwrap().clone();
        def.name = "Ä東京".into();
        def.symbol = long.clone();
        def.implements = vec!["narrow".into()];
        def.path = "src/東京.java".into();
        index.insert(def);
        DiskDefinitionIndex::create_new(&path, &index, || true).unwrap();
        let db = DiskDefinitionIndex::open(&path).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut view = db.file_view("src/東京.java").unwrap();
                    assert_eq!(view.symbol_at("src/東京.java", 3, 42), Some(long.as_str()));
                    assert_eq!(view.symbol_at("src/東京.java", 4, 1), None);
                    db.load_symbol(&mut view, &long, Query::References).unwrap();
                    assert_eq!(view.references(&long).next().unwrap().path, "src/東京.java");
                    let mut impls = SymbolIndex::default();
                    db.load_symbol(&mut impls, "narrow", Query::Implementations).unwrap();
                    assert_eq!(impls.implementors("narrow")[0].symbol, long);
                    for query in ["ä東", "東京", "narrow", "a", ""] {
                        let hidden = "src/A.java";
                        let (subset, total) = db.search(query, 1, &[hidden.to_owned()]).unwrap();
                        let (expected, n) = index.search_limited(query, 1, |d| d.path != hidden);
                        assert_eq!(total, n);
                        assert_eq!(
                            subset.search_limited(query, 1, |_| true).0.first().map(|d| &d.path),
                            expected.first().map(|d| &d.path)
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn incoming_and_outgoing_calls_resolve_the_same_sites_as_memory() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pieces");
        let mut index = sample();
        let mut owner = index.definition("narrow").unwrap().clone();
        owner.symbol = "caller".into();
        owner.kind = crate::SymbolKind::Method;
        owner.path = "src/Use.java".into();
        owner.enclosing = Some(Range { start_line: 0, start_col: 0, end_line: 4, end_col: 0 });
        index.insert(owner.clone());
        DiskDefinitionIndex::create_new(&path, &index, || true).unwrap();
        let disk = DiskDefinitionIndex::open(&path).unwrap();
        let target = index.definition("narrow").unwrap();
        let (incoming, total) = disk
            .incoming_page("narrow", &target.path, target.range, 0..1, |_| true)
            .unwrap()
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(incoming[0].definition.symbol, "caller");
        let outgoing = disk.outgoing_view("caller", &owner.path, owner.range).unwrap();
        assert_eq!(
            outgoing.references_within_callable_site(&owner),
            index.references_within_callable_site(&owner)
        );
        assert_eq!(outgoing.definition("narrow").unwrap().path, target.path);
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
    fn reuses_unchanged_pieces_across_id_changes_and_keeps_old_readers() {
        let root = tempfile::tempdir().unwrap();
        let old_path = root.path().join("old");
        let same_path = root.path().join("same");
        let new_path = root.path().join("new");
        let original = sample();
        let old_pieces =
            DiskDefinitionIndex::create_with_reuse(&old_path, &original, None, || true).unwrap();
        let old_reader = DiskDefinitionIndex::open(&old_path).unwrap();

        // A full rebuild may assign different numeric IDs to the same symbols.
        let mut reordered = sample();
        let n = reordered.symbol_names.len() as u32;
        reordered.symbol_names.reverse();
        for id in reordered.symbol_ids.values_mut() {
            *id = n - 1 - *id;
        }
        for occurrences in reordered.occurrences.values_mut() {
            for occurrence in occurrences {
                occurrence.symbol = n - 1 - occurrence.symbol;
            }
        }
        let same = DiskDefinitionIndex::create_with_reuse(
            &same_path,
            &reordered,
            Some((&old_path, &old_pieces)),
            || true,
        )
        .unwrap();
        assert_eq!(same, old_pieces);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for part in 0..PIECES {
                assert_eq!(
                    fs::metadata(piece_path(&old_path, part)).unwrap().ino(),
                    fs::metadata(piece_path(&same_path, part)).unwrap().ino()
                );
            }
        }

        let mut changed = sample();
        let mut def = changed.definition("narrow").unwrap().clone();
        def.symbol = "new symbol".into();
        def.path = "src/New.java".into();
        changed.insert(def);
        let updated = DiskDefinitionIndex::create_with_reuse(
            &new_path,
            &changed,
            Some((&old_path, &old_pieces)),
            || true,
        )
        .unwrap();
        assert_eq!(
            updated
                .iter()
                .zip(&old_pieces)
                .enumerate()
                .filter_map(|(part, (a, b))| (a.input_checksum != b.input_checksum).then_some(part))
                .collect::<std::collections::BTreeSet<_>>(),
            ["new symbol", "src/New.java"].into_iter().map(bucket).collect()
        );
        let new_reader = DiskDefinitionIndex::open(&new_path).unwrap();
        assert!(old_reader.definition_sites("new symbol").unwrap().is_empty());
        assert_eq!(new_reader.definition_sites("new symbol").unwrap().len(), 1);
        assert_eq!(new_reader.symbol_at("src/Use.java", 1, 3).unwrap().as_deref(), Some("narrow"));
        assert_eq!(old_reader.definition_sites("narrow").unwrap().len(), 2);
    }

    #[test]
    fn removing_shard_contributions_preserves_other_definition_sites() {
        let root = tempfile::tempdir().unwrap();
        let old_path = root.path().join("old");
        let new_path = root.path().join("new");
        let old_index = sample();
        let old_meta =
            DiskDefinitionIndex::create_with_reuse(&old_path, &old_index, None, || true).unwrap();
        let old_reader = DiskDefinitionIndex::open(&old_path).unwrap();
        let mut occ = Occurrence::new();
        occ.symbol = "narrow".into();
        occ.range = vec![0, 0, 6];
        occ.symbol_roles = SymbolRole::Definition as i32;
        let mut doc = Document::new();
        doc.relative_path = "src/B.java".into();
        doc.occurrences.push(occ);
        let mut shard = Index::new();
        shard.documents.push(doc);
        let mut new_index = SymbolIndex::default();
        assert!(new_index.add_shard(&shard.write_to_bytes().unwrap(), "remaining"));
        let new_meta = DiskDefinitionIndex::create_with_reuse(
            &new_path,
            &new_index,
            Some((&old_path, &old_meta)),
            || true,
        )
        .unwrap();
        assert!(old_meta.iter().zip(&new_meta).any(|(a, b)| a.input_checksum == b.input_checksum));
        let reader = DiskDefinitionIndex::open(&new_path).unwrap();
        assert_eq!(reader.symbol_at("src/Use.java", 1, 3).unwrap(), None);
        let sites = reader.definition_sites("narrow").unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].path, "src/B.java");
        assert_eq!(old_reader.definition_sites("narrow").unwrap().len(), 2);
    }

    #[test]
    fn corrupt_old_piece_is_rebuilt_before_reuse() {
        let root = tempfile::tempdir().unwrap();
        let old_path = root.path().join("old");
        let new_path = root.path().join("new");
        let index = sample();
        let old = DiskDefinitionIndex::create_with_reuse(&old_path, &index, None, || true).unwrap();
        fs::write(piece_path(&old_path, 0), b"corrupt").unwrap();
        let new = DiskDefinitionIndex::create_with_reuse(
            &new_path,
            &index,
            Some((&old_path, &old)),
            || true,
        )
        .unwrap();
        assert_eq!(new[0].input_checksum, old[0].input_checksum);
        assert_ne!(new[0].bytes, 7);
        DiskDefinitionIndex::open(&new_path).unwrap().verify_integrity().unwrap();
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
