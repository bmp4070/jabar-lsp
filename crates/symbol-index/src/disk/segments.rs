//! Immutable contiguous runs of the sorted shard list. A run owns its
//! dictionaries. No row refers to an ID from a different SQLite file.
use super::*;
use crate::{Definition, ShardMetadata};
use std::collections::{HashMap, HashSet};

const TARGET_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segments {
    pub ends: Vec<usize>,
    // Later copies of a declaration contributed by overlapping Bazel targets.
    pub(super) duplicates: Vec<Vec<(u32, u32)>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    // Needed only while pruning before publication.
    #[serde(skip)]
    links: u64,
    device: u64,
    inode: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn same_file(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode && self.mtime == other.mtime
    }
}

fn stamp(m: &fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(Stamp {
            links: m.nlink(),
            device: m.dev(),
            inode: m.ino(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

fn matches_piece(
    path: &Path,
    expected: &PieceMetadata,
    current: &impl Fn() -> bool,
) -> Result<bool, Error> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() || m.len() != expected.bytes {
        return Ok(false);
    }
    if let (Some(before), Some(after)) = (&expected.stamp, stamp(&m))
        && before.same_file(&after)
        && before.ctime == after.ctime
    {
        return Ok(true);
    }
    Ok(file_hash(path, current)? == (expected.bytes, expected.checksum))
}

/// Removing a retired generation decrements the link count and changes
/// ctime on shared inodes. Only accept that specific transition. A changed
/// inode, size or mtime must pass the normal checksum check.
pub fn after_prune(root: &Path, pieces: &mut [PieceMetadata]) -> Result<(), Error> {
    for (part, piece) in pieces.iter_mut().enumerate() {
        let meta = fs::symlink_metadata(piece_path(root, part))?;
        if let (Some(before), Some(after)) = (&piece.stamp, stamp(&meta))
            && before.same_file(&after)
            && piece.bytes == meta.len()
            && after.links < before.links
        {
            piece.stamp = Some(after);
        }
    }
    Ok(())
}

pub fn verified_pieces(root: &Path, pieces: &[PieceMetadata]) -> Result<bool, Error> {
    for (part, piece) in pieces.iter().enumerate() {
        if !matches_piece(&piece_path(root, part), piece, &|| true)? {
            return Ok(false);
        }
    }
    Ok(!pieces.is_empty())
}

impl Segments {
    pub fn valid(&self, shards: usize, pieces: usize) -> bool {
        self.ends.len() == pieces
            && self.duplicates.len() == pieces
            && self.ends.last() == Some(&shards)
            && (shards == 0 || self.ends.first() != Some(&0))
            && self.ends.windows(2).all(|w| w[0] < w[1])
    }

    pub fn open(&self, path: &Path) -> Result<DiskDefinitionIndex, Error> {
        DiskDefinitionIndex::open_parts(path, Some(self.clone()))
    }

    /// Preserve existing range boundaries on insertions and removals. Split
    /// oversized runs and merge small neighbours to bound file descriptors.
    fn ranges(
        shards: &[ShardMetadata],
        old: Option<(&Self, &[ShardMetadata])>,
        target: u64,
    ) -> Vec<usize> {
        let mut ends = Vec::new();
        let mut bytes = 0;
        let mut cut = 0;
        let mut boundaries = old
            .into_iter()
            .flat_map(|(old, prior)| {
                old.ends
                    .iter()
                    .filter_map(move |&end| prior.get(end.checked_sub(1)?).map(|s| &s.path))
            })
            .peekable();
        for (i, shard) in shards.iter().enumerate() {
            let mut boundary = false;
            while boundaries.peek().is_some_and(|p| **p < shard.path) {
                boundaries.next();
                boundary = true;
            }
            if i > cut && (bytes >= target || (boundary && bytes >= target / 2)) {
                ends.push(i);
                cut = i;
                bytes = 0;
            }
            bytes = bytes.saturating_add(shard.len);
        }
        if !shards.is_empty() {
            ends.push(shards.len());
        }
        ends
    }

    /// A small initial load already has the exact merged run in memory.
    pub fn single(
        path: &Path,
        index: &SymbolIndex,
        shards: &[ShardMetadata],
        current: impl Fn() -> bool,
    ) -> Result<(Self, Vec<PieceMetadata>, PieceBuildStats), Error> {
        fs::create_dir(path)?;
        let dest = piece_path(path, 0);
        write_index(&dest, index, &current)?;
        let (bytes, checksum) = file_hash(&dest, &current)?;
        let input_checksum = Sha256::digest(encode(&(FORMAT_VERSION, shards))?).into();
        let piece =
            PieceMetadata { input_checksum, bytes, checksum, stamp: stamp(&fs::metadata(dest)?) };
        File::open(path)?.sync_all()?;
        Ok((
            Self { ends: vec![shards.len()], duplicates: vec![vec![]] },
            vec![piece],
            PieceBuildStats { new_piece_bytes: bytes, ..Default::default() },
        ))
    }

    pub fn fits_single(shards: &[ShardMetadata]) -> bool {
        shards.iter().map(|s| s.len).sum::<u64>() <= TARGET_BYTES
    }

    pub fn build(
        path: &Path,
        dir: &Path,
        shards: &[ShardMetadata],
        previous: Option<(&Path, &Self, &[ShardMetadata], &[PieceMetadata])>,
        current: impl Fn() -> bool,
    ) -> Result<(Self, Vec<PieceMetadata>, PieceBuildStats), Error> {
        Self::build_with_target(path, dir, shards, previous, TARGET_BYTES, current)
    }

    /// [`Self::build`] with an explicit segment size. Exposed so tests can force
    /// several segments from a handful of small shards.
    #[doc(hidden)]
    pub fn build_with_target(
        path: &Path,
        dir: &Path,
        shards: &[ShardMetadata],
        previous: Option<(&Path, &Self, &[ShardMetadata], &[PieceMetadata])>,
        target: u64,
        current: impl Fn() -> bool,
    ) -> Result<(Self, Vec<PieceMetadata>, PieceBuildStats), Error> {
        if shards.is_empty() || !shards.windows(2).all(|w| w[0].path < w[1].path) {
            return Err(Error::InvalidFormat);
        }
        fs::create_dir(path)?;
        let previous = previous.filter(|(_, s, old, p)| s.valid(old.len(), p.len()));
        let ends = Self::ranges(shards, previous.map(|(_, s, old, _)| (s, old)), target);
        let mut prior = HashMap::new();
        if let Some((base, _, _, pieces)) = previous {
            for (i, p) in pieces.iter().enumerate() {
                prior.insert(p.input_checksum, (piece_path(base, i), p));
            }
        }
        let mut pieces = Vec::new();
        let mut stats = PieceBuildStats::default();
        let mut start = 0;
        for (part, &end) in ends.iter().enumerate() {
            if !current() {
                return Err(Error::Cancelled);
            }
            let group = &shards[start..end];
            start = end;
            let input_checksum: [u8; 32] = Sha256::digest(encode(&(FORMAT_VERSION, group))?).into();
            let dest = piece_path(path, part);
            let (bytes, checksum) = if let Some((source, p)) = prior.get(&input_checksum)
                && matches_piece(source, p, &current).unwrap_or(false)
            {
                if fs::hard_link(source, &dest).is_err() {
                    stats.copied_bytes += fs::copy(source, &dest)?;
                    File::open(&dest)?.sync_all()?;
                    if file_hash(&dest, &current)? != (p.bytes, p.checksum) {
                        return Err(Error::InvalidFormat);
                    }
                }
                stats.reused_pieces += 1;
                (p.bytes, p.checksum)
            } else {
                write_run(&dest, dir, group, &current)?;
                let result = file_hash(&dest, &current)?;
                stats.new_piece_bytes += result.0;
                result
            };
            pieces.push(PieceMetadata {
                input_checksum,
                checksum,
                bytes,
                stamp: stamp(&fs::metadata(dest)?),
            });
        }
        let duplicates = overlaps(path, ends.len(), &current)?;
        File::open(path)?.sync_all()?;
        Ok((Self { ends, duplicates }, pieces, stats))
    }
}

fn write_run(
    dest: &Path,
    dir: &Path,
    group: &[ShardMetadata],
    current: &impl Fn() -> bool,
) -> Result<(), Error> {
    let loaded = SymbolIndex::load_shards(dir, group);
    if !loaded.failed.is_empty() {
        return Err(Error::InvalidFormat);
    }
    write_index(dest, &loaded.index, current)
}

fn write_index(dest: &Path, index: &SymbolIndex, current: &impl Fn() -> bool) -> Result<(), Error> {
    let mut files = Vec::new();
    for (path, occ) in &index.occurrences {
        files.push((path.clone(), packed_file(index, occ, current)?));
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut symbols: Vec<_> = index.by_symbol.keys().collect();
    symbols.sort_unstable();
    let mut defs = Vec::new();
    for symbol in &symbols {
        defs.push(((*symbol).clone(), encode(&index.definition_sites(symbol))?));
    }
    let mut keys = navigation::keys(index).collect::<Vec<_>>();
    let rows = navigation::rows(index, &symbols, &mut keys, true, current)?;
    create_piece(dest, Some(index), &files, &defs, &rows, index.definition_count(), current)
}

// Only paths declared in multiple runs can duplicate a site. The covering
// index finds those paths without reading every declaration payload.
fn overlaps(
    path: &Path,
    n: usize,
    current: &impl Fn() -> bool,
) -> Result<Vec<Vec<(u32, u32)>>, Error> {
    let mut seen = HashMap::new();
    let mut repeated = HashMap::new();
    let mut duplicates = vec![Vec::new(); n];
    if n == 1 {
        return Ok(duplicates);
    }
    let mut dbs = Vec::new();
    for part in 0..n {
        if !current() {
            return Err(Error::Cancelled);
        }
        let db =
            Connection::open_with_flags(piece_path(path, part), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        {
            let mut q = db.prepare("SELECT key FROM navigation WHERE kind=?1")?;
            for key in q.query_map([navigation::OUTLINE], |r| r.get::<_, String>(0))? {
                let key = key?;
                if let Some(first) = seen.get(&key) {
                    repeated.entry(key).or_insert_with(|| vec![*first]).push(part);
                } else {
                    seen.insert(key, part);
                }
            }
        }
        dbs.push(Mutex::new(db));
    }
    for (path, parts) in repeated {
        let mut sites = HashSet::new();
        for part in parts {
            let db = &dbs[part];
            let defs: Vec<Definition> =
                navigation::lookup(db, navigation::OUTLINE, &path)?.ok_or(Error::InvalidFormat)?;
            for d in defs {
                if sites.insert((d.symbol.clone(), d.range)) {
                    continue;
                }
                let (row, bytes): (u32, Vec<u8>) = db
                    .lock()
                    .map_err(|_| Error::InvalidFormat)?
                    .prepare_cached("SELECT id,payload FROM definitions WHERE symbol=?1")?
                    .query_row([&d.symbol], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let all: Vec<Definition> = navigation::decode(&bytes)?;
                let site = all
                    .iter()
                    .position(|a| a.path == path && a.range == d.range)
                    .ok_or(Error::InvalidFormat)?;
                duplicates[part].push((row, site as u32));
            }
        }
    }
    for rows in &mut duplicates {
        rows.sort_unstable();
    }
    Ok(duplicates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message as _;
    use scip::types::{Document, Index, Occurrence, SymbolRole};

    fn write(dir: &Path, file: &str, source: &str, symbols: &[&str]) {
        let mut doc = Document::new();
        doc.relative_path = source.into();
        for symbol in symbols {
            let mut o = Occurrence::new();
            o.symbol = (*symbol).into();
            o.range = vec![0, 1, 4];
            if *symbol == "Foo#" {
                o.symbol_roles = SymbolRole::Definition as i32;
            }
            doc.occurrences.push(o);
        }
        let mut shard = Index::new();
        shard.documents.push(doc);
        fs::write(dir.join(file), shard.write_to_bytes().unwrap()).unwrap();
    }

    #[test]
    fn incremental_matches_cold_across_overlap_reordering_removal_and_addition() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("shards");
        fs::create_dir(&dir).unwrap();
        write(&dir, "a.scip", "A.java", &["first", "Foo#"]);
        write(&dir, "b.scip", "B.java", &["second", "first", "Foo#"]);
        write(&dir, "c.scip", "B.java", &["second", "Foo#"]);
        let mut path = tmp.path().join("base");
        let mut shards = SymbolIndex::scan_shards(&dir).unwrap();
        let (mut layout, mut pieces, _) =
            Segments::build_with_target(&path, &dir, &shards, None, 1, || true).unwrap();
        let original = layout.open(&path).unwrap();
        // Three symbols share this range; the declaration wins, not whichever
        // was interned first.
        let resolved = original.resolve_at("B.java", 0, 2).unwrap();
        assert_eq!(resolved.selected.as_deref(), Some("Foo#"));
        assert_eq!(resolved.candidates, ["Foo#", "first", "second"]);
        for step in 0..3 {
            match step {
                0 => write(&dir, "a.scip", "A.java", &["replacement"]),
                1 => fs::remove_file(dir.join("b.scip")).unwrap(),
                _ => write(&dir, "ab.scip", "C.java", &["first", "Foo#"]),
            }
            let next = tmp.path().join(format!("new-{step}"));
            let new = SymbolIndex::scan_shards(&dir).unwrap();
            let (s, p, stats) = Segments::build_with_target(
                &next,
                &dir,
                &new,
                Some((&path, &layout, &shards, &pieces)),
                1,
                || true,
            )
            .unwrap();
            assert_eq!(stats.reused_pieces, 2);
            assert!(verified_pieces(&next, &p).unwrap());
            let db = s.open(&next).unwrap();
            let expected = SymbolIndex::load_validated(&dir).unwrap().index;
            assert_eq!(db.definition_count(), expected.definition_count());
            assert_eq!(db.search("foo", 1, &[]).unwrap().1, expected.search("foo").len());
            for file in ["A.java", "B.java", "C.java"] {
                let (disk, memory) =
                    (db.resolve_at(file, 0, 2).unwrap(), expected.resolve_at(file, 0, 2));
                assert_eq!(disk.selected.as_deref(), memory.selected);
                assert_eq!(disk.reason, memory.reason);
                assert_eq!(disk.candidates, memory.candidates);
            }
            for symbol in ["first", "second", "replacement", "Foo#"] {
                let mut view = SymbolIndex::default();
                db.load_symbol(&mut view, symbol, super::Query::References).unwrap();
                assert_eq!(
                    view.references(symbol).map(|r| r.path).collect::<Vec<_>>(),
                    expected.references(symbol).map(|r| r.path).collect::<Vec<_>>()
                );
                assert_eq!(
                    view.definition_sites(symbol).len(),
                    expected.definition_sites(symbol).len()
                );
            }
            (path, layout, shards, pieces) = (next, s, new, p);
        }
        assert_eq!(original.definition_count(), 2);
        assert_eq!(original.resolve_at("B.java", 0, 2).unwrap().selected.as_deref(), Some("Foo#"));
    }

    #[test]
    fn replaced_files_are_hashed_even_when_length_and_mtime_match() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(dir, "a.scip", "A.java", &["Foo#"]);
        let shards = SymbolIndex::scan_shards(dir).unwrap();
        let path = dir.join("base");
        let (_, pieces, _) = Segments::build(&path, dir, &shards, None, || true).unwrap();
        let file = piece_path(&path, 0);
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        let mut bytes = fs::read(&file).unwrap();
        bytes[100] ^= 1;
        let other = dir.join("other");
        fs::write(&other, bytes).unwrap();
        File::open(&other).unwrap().set_modified(mtime).unwrap();
        fs::rename(other, file).unwrap();
        assert!(!verified_pieces(&path, &pieces).unwrap());
    }
}
