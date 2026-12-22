//! A versioned, atomic snapshot of the already-built symbol index.
//!
//! The cache is keyed by the workspace, Bazel output tree, configuration and
//! HEAD. A hit avoids both the output-tree walk and SCIP protobuf decoding.
//! Shard freshness is checked separately after startup; HEAD alone cannot see
//! an external rebuild on the same commit.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use symbol_index::disk::{DiskDefinitionIndex, PIECES, PieceBuildStats, PieceMetadata, piece_path};
use symbol_index::{ShardFootprint, ShardMetadata, SymbolIndex};

use crate::config::Config;

// Rebuild older snapshots, which could silently omit typed-range occurrences.
const VERSION: u32 = 4;
// Partitioned definition generations are incompatible with earlier formats.
const DEFINITION_VERSION: u32 = 6;
const MAGIC: &[u8; 8] = b"JABARIDX";
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheKey {
    workspace: PathBuf,
    output_tree: PathBuf,
    head: Option<String>,
    output_base: Option<String>,
    bazel: Option<String>,
    targets: Vec<String>,
    scip_java: Option<String>,
}

impl CacheKey {
    pub fn new(root: &Path, dir: &Path, config: &Config) -> io::Result<Self> {
        Ok(Self {
            workspace: fs::canonicalize(root)?,
            output_tree: fs::canonicalize(dir)?,
            head: git_head(root),
            output_base: config.output_base.as_ref().map(|p| p.as_str().to_owned()),
            bazel: config.bazel.clone(),
            targets: config.index.targets.clone(),
            scip_java: config.index.scip_java.as_ref().map(|p| p.as_str().to_owned()),
        })
    }

    pub fn still_current(&self, root: &Path, dir: &Path) -> bool {
        self.head == git_head(root)
            && fs::canonicalize(root).is_ok_and(|workspace| workspace == self.workspace)
            && fs::canonicalize(dir).is_ok_and(|output| output == self.output_tree)
    }
}

fn git_head(root: &Path) -> Option<String> {
    let output = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    key: CacheKey,
    shards: Vec<ShardMetadata>,
    bytes: u64,
    checksum: u64,
}

pub struct CacheHit {
    pub index: SymbolIndex,
    pub shards: Vec<ShardMetadata>,
    pub bytes: u64,
}

fn cache_dir(root: &Path) -> PathBuf {
    root.join(".jabar/index/cache")
}

fn definition_cache_dir(root: &Path) -> PathBuf {
    root.join(".jabar/index/definitions")
}

/// A separately published, narrow definition index.
pub struct DefinitionHit {
    pub index: DiskDefinitionIndex,
    pub key: CacheKey,
    pub dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct DefinitionManifest {
    version: u32,
    key: CacheKey,
    shards: Vec<ShardMetadata>,
    #[serde(default)]
    pieces: Vec<PieceMetadata>,
    #[serde(default)]
    footprints: Option<Vec<ShardFootprint>>,
    #[serde(default)]
    symbol_order_checksum: Option<[u8; 32]>,
    #[serde(default)]
    provenance_checksum: Option<[u8; 32]>,
    #[serde(default)]
    build_stats: Option<PieceBuildStats>,
}

fn footprints_match(shards: &[ShardMetadata], footprints: &[ShardFootprint]) -> bool {
    shards.len() == footprints.len() && shards.iter().zip(footprints).all(|(a, b)| *a == b.shard)
}

fn provenance_checksum(manifest: &DefinitionManifest) -> io::Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&(
        manifest.version,
        &manifest.key,
        &manifest.shards,
        &manifest.pieces,
        &manifest.footprints,
        manifest.symbol_order_checksum,
    ))?;
    Ok(Sha256::digest(bytes).into())
}

fn sha256_file(mut file: &File) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(digest.finalize().into())
}

fn definition_data_name() -> &'static str {
    "pieces"
}

fn definition_data_hash(path: &Path, sync: bool) -> io::Result<(u64, [u8; 32])> {
    let file = File::open(path)?;
    if sync {
        file.sync_all()?;
    }
    Ok((file.metadata()?.len(), sha256_file(&file)?))
}

/// Verifies the definition generation checksum and the recorded shards without walking the
/// whole output tree. Newly added shards remain unverified until a full scan.
/// A missing or mismatched generation is a cache miss.
pub fn load_definitions(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
) -> io::Result<Option<DefinitionHit>> {
    let cache = definition_cache_dir(root);
    let generation = match fs::read_to_string(cache.join("CURRENT")) {
        Ok(value) => value,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let generation = generation.trim();
    if !generation.starts_with("g-")
        || !generation.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Ok(None);
    }
    let folder = cache.join(generation);
    let manifest: DefinitionManifest =
        serde_json::from_reader(File::open(folder.join("manifest.json"))?)?;
    if manifest.version != DEFINITION_VERSION
        || manifest.key != *key
        || !key.still_current(root, dir)
    {
        return Ok(None);
    }
    let path = folder.join(definition_data_name());
    if manifest.pieces.len() != PIECES {
        return Ok(None);
    }
    for (part, expected) in manifest.pieces.iter().enumerate() {
        let (bytes, checksum) = definition_data_hash(&piece_path(&path, part), false)?;
        if bytes != expected.bytes || checksum != expected.checksum {
            return Ok(None);
        }
    }
    if !recorded_shards_match(dir, &manifest.shards)? || !key.still_current(root, dir) {
        return Ok(None);
    }
    let index = DiskDefinitionIndex::open(&path).map_err(io::Error::other)?;
    Ok(Some(DefinitionHit { index, key: key.clone(), dir: dir.to_owned() }))
}

fn recorded_shards_match(dir: &Path, shards: &[ShardMetadata]) -> io::Result<bool> {
    use std::path::Component;
    for shard in shards {
        if !shard.path.components().all(|c| matches!(c, Component::Normal(_))) {
            return Ok(false);
        }
        let metadata = match fs::metadata(dir.join(&shard.path)) {
            Ok(value) if value.is_file() => value,
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)
            .and_then(|d| u64::try_from(d.as_nanos()).map_err(io::Error::other))?;
        if metadata.len() != shard.len || modified != shard.modified_ns {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Builds in a private staging directory and atomically publishes only if the
/// source generation and shard manifest remain current. A per-workspace lock
/// prevents competing publishers from installing conflicting pointers.
pub fn store_definitions(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
    shards: &[ShardMetadata],
    index: &SymbolIndex,
    is_current: impl Fn() -> bool,
) -> io::Result<()> {
    if !is_current() {
        return Err(io::Error::other("definition cache generation superseded"));
    }
    let cache = definition_cache_dir(root);
    fs::create_dir_all(&cache)?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cache.join("PUBLISH.lock"))?;
    lock.lock()?;
    if !is_current() || !key.still_current(root, dir) {
        return Err(io::Error::other("definition cache generation superseded"));
    }
    // The lock excludes other publishers, so abandoned staging files from a
    // killed process can be reclaimed without touching an active generation.
    for entry in fs::read_dir(&cache)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("g-") && name.ends_with("-tmp") && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else if name.starts_with("CURRENT-g-")
            && name.ends_with("-tmp")
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    // Old pieces are immutable. Their content checksums are verified before reuse.
    // Shard metadata may have changed; each bucket is compared against the
    // newly built merged index before the previous bucket is reused.
    let previous = fs::read_to_string(cache.join("CURRENT")).ok().and_then(|value| {
        let name = value.trim();
        if !name.starts_with("g-") || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        let folder = cache.join(name);
        let manifest: DefinitionManifest =
            serde_json::from_reader(File::open(folder.join("manifest.json")).ok()?).ok()?;
        (manifest.version == DEFINITION_VERSION
            && manifest.key == *key
            && manifest.pieces.len() == PIECES)
            .then_some((folder.join(definition_data_name()), manifest))
    });
    if previous.as_ref().is_some_and(|(_, manifest)| manifest.shards == shards)
        && matches!(load_definitions(root, dir, key), Ok(Some(_)))
    {
        return Ok(());
    }
    let footprints = index
        .shard_footprints()
        .filter(|footprints| footprints_match(shards, footprints))
        .map(<[ShardFootprint]>::to_vec);
    let symbol_order_checksum = footprints
        .as_ref()
        .map(|_| symbol_index::disk::symbol_order_checksum(index, &is_current))
        .transpose()
        .map_err(io::Error::other)?;
    let affected = previous.as_ref().and_then(|(_, manifest)| {
        let old = manifest.footprints.as_deref()?;
        let new = footprints.as_deref()?;
        if !footprints_match(&manifest.shards, old)
            || manifest.symbol_order_checksum != symbol_order_checksum
            || symbol_order_checksum.is_none()
            || manifest.provenance_checksum != provenance_checksum(manifest).ok()
            || manifest.provenance_checksum.is_none()
        {
            return None;
        }
        Some(symbol_index::disk::affected_shard_buckets(old, new))
    });
    let generation = format!(
        "g-{}-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
        std::process::id(),
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    );
    let staging = cache.join(format!("{generation}-tmp"));
    fs::create_dir(&staging)?;
    let mut published = false;
    let result = (|| {
        let path = staging.join(definition_data_name());
        let (pieces, build_stats) = DiskDefinitionIndex::create_with_reuse_affected(
            &path,
            index,
            previous.as_ref().map(|(path, manifest)| (path.as_path(), manifest.pieces.as_slice())),
            affected,
            &is_current,
        )
        .map_err(io::Error::other)?;
        if !is_current()
            || SymbolIndex::scan_shards(dir)? != shards
            || !key.still_current(root, dir)
        {
            return Err(io::Error::other(
                "shards or workspace changed while building definition cache",
            ));
        }
        let mut manifest = DefinitionManifest {
            version: DEFINITION_VERSION,
            key: key.clone(),
            shards: shards.to_vec(),
            pieces,
            footprints,
            symbol_order_checksum,
            provenance_checksum: None,
            build_stats: Some(build_stats),
        };
        if manifest.footprints.is_some() {
            manifest.provenance_checksum = Some(provenance_checksum(&manifest)?);
        }
        let mut file = BufWriter::new(File::create(staging.join("manifest.json"))?);
        serde_json::to_writer(&mut file, &manifest)?;
        file.flush()?;
        file.get_ref().sync_all()?;
        File::open(&staging)?.sync_all()?;
        if !is_current() || !key.still_current(root, dir) {
            return Err(io::Error::other("definition cache generation superseded"));
        }
        fs::rename(&staging, cache.join(&generation))?;
        File::open(&cache)?.sync_all()?;
        let pointer = cache.join(format!("CURRENT-{generation}-tmp"));
        let mut current = File::create(&pointer)?;
        current.write_all(generation.as_bytes())?;
        current.sync_all()?;
        if !is_current() || !key.still_current(root, dir) {
            let _ = fs::remove_file(&pointer);
            return Err(io::Error::other("definition cache generation superseded"));
        }
        fs::rename(pointer, cache.join("CURRENT"))?;
        published = true;
        File::open(&cache)?.sync_all()?;
        cleanup(&cache);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
        if !published {
            let _ = fs::remove_dir_all(cache.join(&generation));
        }
    }
    result
}

/// Removes the published pointer after a confirmed empty shard set. Old
/// generations remain as a fallback for manual inspection and are pruned by a
/// later successful store.
pub fn invalidate(root: &Path) {
    let _ = fs::remove_file(cache_dir(root).join("CURRENT"));
}

fn current_cache(root: &Path) -> io::Result<Option<PathBuf>> {
    let cache = cache_dir(root);
    let generation = match fs::read_to_string(cache.join("CURRENT")) {
        Ok(generation) => generation,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let generation = generation.trim();
    if !generation.starts_with("g-")
        || !generation.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    {
        return Ok(None);
    }
    let dir = cache.join(generation);
    Ok(Some(dir))
}

/// Reuse the default output tree's cache identity for read-only navigation.
/// Never enable builds, resolve a custom output base, or run cached binaries.
/// The regular loader still validates the full key and snapshot.
pub fn cached_navigation_options(root: &Path) -> Option<serde_json::Value> {
    #[derive(Deserialize)]
    struct Header {
        key: CacheKey,
        version: u32,
    }
    let dir = current_cache(root).ok()??;
    let header: Header =
        serde_json::from_reader(BufReader::new(File::open(dir.join("manifest.json")).ok()?))
            .ok()?;
    let key = header.key;
    if header.version != VERSION
        || key.output_base.is_some()
        || key.workspace != root
        || key.output_tree != fs::canonicalize(root.join("bazel-bin")).ok()?
    {
        return None;
    }
    Some(
        serde_json::json!({"bazel":key.bazel,"index":{"auto":false,"targets":key.targets,"scipJava":key.scip_java}}),
    )
}

/// Returns a validated snapshot, or a miss. Corruption never prevents a shard
/// fallback, and no recursive filesystem walk occurs on this path.
pub fn load(root: &Path, key: &CacheKey) -> io::Result<Option<CacheHit>> {
    let Some(dir) = current_cache(root)? else { return Ok(None) };
    let manifest: Manifest = serde_json::from_reader(File::open(dir.join("manifest.json"))?)?;
    if manifest.version != VERSION || manifest.key != *key {
        return Ok(None);
    }

    let file = File::open(dir.join("index.bin"))?;
    if file.metadata()?.len() != manifest.bytes {
        return Ok(None);
    }
    // Buffer outside the digest wrapper so MessagePack's many small reads do
    // not run the checksum loop one field at a time.
    let mut reader = BufReader::new(DigestReader::new(file));
    let mut header = [0; 12];
    reader.read_exact(&mut header)?;
    if &header[..8] != MAGIC || u32::from_le_bytes(header[8..].try_into().unwrap()) != VERSION {
        return Ok(None);
    }
    let index = SymbolIndex::read_snapshot(&mut reader)?;
    let mut trailing = [0];
    if reader.read(&mut trailing)? != 0 || reader.get_ref().checksum() != manifest.checksum {
        return Ok(None);
    }
    Ok(Some(CacheHit { index, shards: manifest.shards, bytes: manifest.bytes }))
}

/// Publishes a generation only when the shard list still matches the index.
/// This runs off the LSP loop because serialization and verification can be
/// expensive on a large repository.
pub fn store(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
    shards: &[ShardMetadata],
    index: &SymbolIndex,
    is_current: impl Fn() -> bool,
) -> io::Result<()> {
    if !is_current() {
        return Err(io::Error::other("cache generation was superseded before serialization"));
    }
    let cache = cache_dir(root);
    fs::create_dir_all(&cache)?;
    let generation = format!(
        "g-{}-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
        std::process::id(),
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    );
    let staging = cache.join(format!("{generation}-tmp"));
    fs::create_dir(&staging)?;
    let result = (|| {
        let file = File::create(staging.join("index.bin"))?;
        // Buffer outside the digest wrapper for the same reason as the reader.
        let mut writer = BufWriter::new(DigestWriter::new(file));
        writer.write_all(MAGIC)?;
        writer.write_all(&VERSION.to_le_bytes())?;
        {
            let mut checked = CurrentWriter::new(&mut writer, &is_current);
            index.write_snapshot(&mut checked)?;
        }
        if !is_current() {
            return Err(io::Error::other("cache generation was superseded while serializing"));
        }
        writer.flush()?;
        writer.get_ref().inner.sync_all()?;
        let checksum = writer.get_ref().checksum();
        let bytes = fs::metadata(staging.join("index.bin"))?.len();

        // A build that rewrote shards while we serialized must not publish
        // this snapshot as if it represented the completed output tree.
        if SymbolIndex::scan_shards(dir)? != shards
            || !key.still_current(root, dir)
            || !is_current()
        {
            return Err(io::Error::other("shards or HEAD changed while caching"));
        }
        let manifest = Manifest {
            version: VERSION,
            key: key.clone(),
            shards: shards.to_vec(),
            bytes,
            checksum,
        };
        let mut stamp = BufWriter::new(File::create(staging.join("manifest.json"))?);
        serde_json::to_writer(&mut stamp, &manifest)?;
        stamp.flush()?;
        stamp.get_ref().sync_all()?;

        // Coordinate publication and pruning across server processes. No
        // cleanup can see this generation before its pointer is installed.
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(cache.join("PUBLISH.lock"))?;
        lock.lock()?;
        if !is_current() || !key.still_current(root, dir) {
            return Err(io::Error::other("cache generation superseded before publication"));
        }
        fs::rename(&staging, cache.join(&generation))?;

        let pointer = cache.join(format!("CURRENT-{generation}-tmp"));
        let mut current = File::create(&pointer)?;
        current.write_all(generation.as_bytes())?;
        current.sync_all()?;
        if !is_current() || !key.still_current(root, dir) {
            let _ = fs::remove_file(&pointer);
            return Err(io::Error::other("cache generation superseded before publication"));
        }
        fs::rename(pointer, cache.join("CURRENT"))?;
        cleanup(&cache);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(cache.join(&generation));
    }
    result
}

/// Checks cancellation periodically while a large snapshot is serialized.
struct CurrentWriter<'a, W, F> {
    inner: &'a mut W,
    is_current: &'a F,
    until_check: usize,
}

impl<'a, W, F> CurrentWriter<'a, W, F> {
    fn new(inner: &'a mut W, is_current: &'a F) -> Self {
        Self { inner, is_current, until_check: 0 }
    }
}

impl<W: Write, F: Fn() -> bool> Write for CurrentWriter<'_, W, F> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        const CHECK_BYTES: usize = 1024 * 1024;
        if self.until_check == 0 {
            if !(self.is_current)() {
                return Err(io::Error::other("cache generation was superseded while serializing"));
            }
            self.until_check = CHECK_BYTES;
        }
        let chunk = &buf[..buf.len().min(self.until_check)];
        let written = self.inner.write(chunk)?;
        self.until_check = self.until_check.saturating_sub(written);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn cleanup(cache: &Path) {
    let current = fs::read_to_string(cache.join("CURRENT")).unwrap_or_default();
    let Ok(entries) = fs::read_dir(cache) else { return };
    let mut generations: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            (entry.file_type().ok()?.is_dir() && name.starts_with("g-") && !name.ends_with("-tmp"))
                .then_some((name, entry.path()))
        })
        .collect();
    generations.sort_by(|a, b| b.0.cmp(&a.0));
    let mut kept_fallback = false;
    for (name, path) in generations {
        if name == current {
            continue;
        }
        if !kept_fallback {
            kept_fallback = true;
            continue;
        }
        let _ = fs::remove_dir_all(path);
    }
}

struct DigestWriter<W> {
    inner: W,
    checksum: u64,
}

impl<W> DigestWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, checksum: FNV_OFFSET }
    }

    fn checksum(&self) -> u64 {
        self.checksum
    }
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        update_checksum(&mut self.checksum, &buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct DigestReader<R> {
    inner: R,
    checksum: u64,
}

impl<R> DigestReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, checksum: FNV_OFFSET }
    }

    fn checksum(&self) -> u64 {
        self.checksum
    }
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        update_checksum(&mut self.checksum, &buf[..read]);
        Ok(read)
    }
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn update_checksum(checksum: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *checksum ^= u64::from(*byte);
        *checksum = checksum.wrapping_mul(FNV_PRIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message as _;
    use symbol_index::{Definition, PositionEncoding, Range, SymbolKind};

    #[test]
    fn definition_cache_rejects_corruption_and_shard_changes() {
        let (temp, dir, key, index) = fixture();
        fs::write(dir.join("tracked.scip"), b"tracked").unwrap();
        let shards = SymbolIndex::scan_shards(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &shards, &index, || true).unwrap();
        let hit = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        assert_eq!(hit.index.definition_sites("java Foo#").unwrap().len(), 1);
        drop(hit);
        fs::write(dir.join("new.scip"), b"change").unwrap();
        // The fast path checks recorded shards; additions require a full scan.
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_some());
        fs::remove_file(dir.join("new.scip")).unwrap();
        fs::remove_file(dir.join("tracked.scip")).unwrap();
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_none());
        fs::write(dir.join("tracked.scip"), b"tracked").unwrap();
        let cache = definition_cache_dir(temp.path());
        let generation = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let file = piece_path(&cache.join(generation.trim()).join(definition_data_name()), 0);
        use std::io::{Seek, SeekFrom};
        let mut f = OpenOptions::new().read(true).write(true).open(file).unwrap();
        f.seek(SeekFrom::Start(128)).unwrap();
        let mut byte = [0];
        f.read_exact(&mut byte).unwrap();
        f.seek(SeekFrom::Start(128)).unwrap();
        f.write_all(&[byte[0] ^ 1]).unwrap();
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_none());
    }

    #[test]
    fn old_definition_format_is_rejected_before_reading_data() {
        let (temp, dir, key, index) = fixture();
        store_definitions(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let cache = definition_cache_dir(temp.path());
        let generation = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let dir = cache.join(generation.trim());
        let manifest_path = dir.join("manifest.json");
        let mut manifest: DefinitionManifest =
            serde_json::from_reader(File::open(&manifest_path).unwrap()).unwrap();
        manifest.version = DEFINITION_VERSION - 1;
        serde_json::to_writer(File::create(manifest_path).unwrap(), &manifest).unwrap();
        fs::remove_dir_all(dir.join(definition_data_name())).unwrap();
        assert!(
            load_definitions(temp.path(), &temp.path().join("bazel-bin"), &key).unwrap().is_none()
        );
    }

    #[test]
    fn changed_shards_reuse_pieces_and_keep_old_reader_consistent() {
        let (temp, dir, key, index) = fixture();
        fs::write(dir.join("tracked.scip"), b"old").unwrap();
        let old_shards = SymbolIndex::scan_shards(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &old_shards, &index, || true).unwrap();
        let old_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        let cache = definition_cache_dir(temp.path());
        let old_name = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let old_manifest: DefinitionManifest = serde_json::from_reader(
            File::open(cache.join(old_name.trim()).join("manifest.json")).unwrap(),
        )
        .unwrap();

        let mut updated = SymbolIndex::default();
        let mut def = index.definition("java Foo#").unwrap().clone();
        def.path = "src/NewFoo.java".into();
        updated.insert(def);
        fs::write(dir.join("tracked.scip"), b"new content").unwrap();
        let new_shards = SymbolIndex::scan_shards(&dir).unwrap();
        let calls = std::cell::Cell::new(0);
        assert!(
            store_definitions(temp.path(), &dir, &key, &new_shards, &updated, || {
                calls.set(calls.get() + 1);
                calls.get() < 8
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(cache.join("CURRENT")).unwrap(), old_name);
        assert_eq!(old_reader.index.definition_sites("java Foo#").unwrap()[0].path, "src/Foo.java");

        store_definitions(temp.path(), &dir, &key, &new_shards, &updated, || true).unwrap();
        let new_name = fs::read_to_string(cache.join("CURRENT")).unwrap();
        assert_ne!(new_name, old_name);
        let new_manifest: DefinitionManifest = serde_json::from_reader(
            File::open(cache.join(new_name.trim()).join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            new_manifest
                .pieces
                .iter()
                .zip(&old_manifest.pieces)
                .filter(|(a, b)| a.input_checksum != b.input_checksum)
                .count(),
            1
        );
        assert_eq!(old_reader.index.definition_sites("java Foo#").unwrap()[0].path, "src/Foo.java");
        assert_eq!(
            load_definitions(temp.path(), &dir, &key)
                .unwrap()
                .unwrap()
                .index
                .definition_sites("java Foo#")
                .unwrap()[0]
                .path,
            "src/NewFoo.java"
        );
        // Publish enough later generations to trigger cleanup while a reader
        // still holds the original generation open.
        for version in 0..2 {
            let mut next = SymbolIndex::default();
            let mut def = index.definition("java Foo#").unwrap().clone();
            def.path = format!("src/Foo{version}.java");
            next.insert(def);
            fs::write(
                dir.join("tracked.scip"),
                format!("generation {version} with changed length"),
            )
            .unwrap();
            let shards = SymbolIndex::scan_shards(&dir).unwrap();
            store_definitions(temp.path(), &dir, &key, &shards, &next, || true).unwrap();
        }
        assert_eq!(old_reader.index.definition_sites("java Foo#").unwrap()[0].path, "src/Foo.java");
    }

    #[test]
    fn shard_footprints_skip_only_unaffected_buckets_and_corruption_disables_shortcut() {
        fn write_shard(path: &Path, symbol: &str, file: &str, repetitions: usize) {
            let mut doc = scip::types::Document::new();
            doc.relative_path = file.into();
            for _ in 0..repetitions {
                let mut occ = scip::types::Occurrence::new();
                occ.symbol = symbol.into();
                occ.range = vec![0, 0, 3];
                occ.symbol_roles = scip::types::SymbolRole::Definition as i32;
                doc.occurrences.push(occ);
            }
            let mut shard = scip::types::Index::new();
            shard.documents.push(doc);
            fs::write(path, shard.write_to_bytes().unwrap()).unwrap();
        }
        fn manifest(cache: &Path) -> (PathBuf, DefinitionManifest) {
            let name = fs::read_to_string(cache.join("CURRENT")).unwrap();
            let path = cache.join(name.trim()).join("manifest.json");
            let data = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
            (path, data)
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bazel-bin");
        fs::create_dir(&dir).unwrap();
        let a = dir.join("a.scip");
        let b = dir.join("b.scip");
        write_shard(&a, "java A#", "src/A.java", 1);
        write_shard(&b, "java B#", "src/B.java", 1);
        let key = CacheKey::new(temp.path(), &dir, &Config::default()).unwrap();
        let old = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &old.shards, &old.index, || true).unwrap();
        let cache = definition_cache_dir(temp.path());
        let (_, before) = manifest(&cache);
        assert!(before.footprints.is_some());
        assert_eq!(before.provenance_checksum, Some(provenance_checksum(&before).unwrap()));
        let old_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();

        // Same intern order, but the first shard's bytes and contribution change.
        write_shard(&a, "java A#", "src/A.java", 2);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        let mask = symbol_index::disk::affected_shard_buckets(
            before.footprints.as_deref().unwrap(),
            changed.index.shard_footprints().unwrap(),
        );
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (manifest_path, after) = manifest(&cache);
        assert_eq!(
            after.build_stats.as_ref().unwrap().skipped_fingerprints,
            PIECES - mask.count_ones() as usize
        );
        assert!(after.build_stats.as_ref().unwrap().skipped_fingerprints > 0);
        assert_eq!(
            load_definitions(temp.path(), &dir, &key)
                .unwrap()
                .unwrap()
                .index
                .definition_sites("java A#")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(old_reader.index.definition_sites("java B#").unwrap().len(), 1);

        // A corrupted provenance mask must never authorize skipping a bucket.
        let mut corrupt = after;
        corrupt.footprints.as_mut().unwrap()[0].bucket_mask = 0;
        serde_json::to_writer(File::create(manifest_path).unwrap(), &corrupt).unwrap();
        write_shard(&a, "java A#", "src/A.java", 3);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (_, after) = manifest(&cache);
        assert_eq!(after.build_stats.as_ref().unwrap().skipped_fingerprints, 0);
        assert_eq!(
            load_definitions(temp.path(), &dir, &key)
                .unwrap()
                .unwrap()
                .index
                .definition_sites("java A#")
                .unwrap()
                .len(),
            1
        );

        // New global symbol ordering conservatively falls back to fingerprinting.
        write_shard(&a, "java C#", "src/A.java", 1);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (_, after) = manifest(&cache);
        assert_eq!(after.build_stats.as_ref().unwrap().skipped_fingerprints, 0);
        let new_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        assert!(new_reader.index.definition_sites("java A#").unwrap().is_empty());
        assert_eq!(new_reader.index.definition_sites("java C#").unwrap().len(), 1);
    }

    #[test]
    fn overlapping_shard_addition_and_removal_preserve_definitions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bazel-bin");
        fs::create_dir(&dir).unwrap();
        let mut doc = scip::types::Document::new();
        doc.relative_path = "src/Shared.java".into();
        let mut occurrence = scip::types::Occurrence::new();
        occurrence.symbol = "java Shared#".into();
        occurrence.range = vec![0, 0, 3];
        occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
        doc.occurrences.push(occurrence);
        let mut shard = scip::types::Index::new();
        shard.documents.push(doc);
        let bytes = shard.write_to_bytes().unwrap();
        let first = dir.join("a.scip");
        fs::write(&first, &bytes).unwrap();
        fs::write(dir.join("b.scip"), &bytes).unwrap();
        let key = CacheKey::new(temp.path(), &dir, &Config::default()).unwrap();
        let original = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &original.shards, &original.index, || true)
            .unwrap();
        let old_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();

        fs::remove_file(first).unwrap();
        let removed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &removed.shards, &removed.index, || true)
            .unwrap();
        fs::write(dir.join("c.scip"), bytes).unwrap();
        let added = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &added.shards, &added.index, || true).unwrap();
        let cache = definition_cache_dir(temp.path());
        let generation = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let manifest: DefinitionManifest = serde_json::from_reader(
            File::open(cache.join(generation.trim()).join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert!(manifest.build_stats.unwrap().skipped_fingerprints > 0);
        let new_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        for reader in [&old_reader, &new_reader] {
            let sites = reader.index.definition_sites("java Shared#").unwrap();
            assert_eq!(sites.len(), 1);
            assert_eq!(sites[0].path, "src/Shared.java");
        }
    }

    #[test]
    fn symbol_reordering_rechecks_unchanged_files_with_equal_ranges() {
        fn write(path: &Path, file: &str, symbols: &[&str]) {
            let mut doc = scip::types::Document::new();
            doc.relative_path = file.into();
            for symbol in symbols {
                let mut occ = scip::types::Occurrence::new();
                occ.symbol = (*symbol).into();
                occ.range = vec![0, 0, 3];
                doc.occurrences.push(occ);
            }
            let mut shard = scip::types::Index::new();
            shard.documents.push(doc);
            fs::write(path, shard.write_to_bytes().unwrap()).unwrap();
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bazel-bin");
        fs::create_dir(&dir).unwrap();
        let first = dir.join("a.scip");
        let second = dir.join("b.scip");
        let early_file = "src/Early.java";
        let unchanged_file = (0..1000)
            .map(|n| format!("src/Use{n}.java"))
            .find(|path| {
                let bucket = symbol_index::disk::bucket(path);
                bucket != symbol_index::disk::bucket(early_file)
                    && bucket != symbol_index::disk::bucket("A")
                    && bucket != symbol_index::disk::bucket("LongSymbolC")
            })
            .unwrap();
        write(&first, early_file, &["A"]);
        write(&second, &unchanged_file, &["B", "A"]);
        let key = CacheKey::new(temp.path(), &dir, &Config::default()).unwrap();
        let old = SymbolIndex::load_validated(&dir).unwrap();
        assert_eq!(old.index.symbol_at(&unchanged_file, 0, 1), Some("A"));
        store_definitions(temp.path(), &dir, &key, &old.shards, &old.index, || true).unwrap();
        write(&first, early_file, &["LongSymbolC"]);
        let new = SymbolIndex::load_validated(&dir).unwrap();
        assert_eq!(new.index.symbol_at(&unchanged_file, 0, 1), Some("B"));
        let mask = symbol_index::disk::affected_shard_buckets(
            old.index.shard_footprints().unwrap(),
            new.index.shard_footprints().unwrap(),
        );
        assert_eq!(mask & (1u16 << symbol_index::disk::bucket(&unchanged_file)), 0);
        store_definitions(temp.path(), &dir, &key, &new.shards, &new.index, || true).unwrap();
        let cache = definition_cache_dir(temp.path());
        let generation = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let manifest: DefinitionManifest = serde_json::from_reader(
            File::open(cache.join(generation.trim()).join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest.build_stats.unwrap().skipped_fingerprints, 0);
        let reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        assert_eq!(reader.index.symbol_at(&unchanged_file, 0, 1).unwrap().as_deref(), Some("B"));
    }

    #[test]
    fn definition_cache_does_not_publish_cancelled_generation() {
        let (temp, dir, key, index) = fixture();
        assert!(store_definitions(temp.path(), &dir, &key, &[], &index, || false).is_err());
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_none());
    }

    #[test]
    fn concurrent_definition_publishers_leave_a_valid_generation() {
        let (temp, dir, key, index) = fixture();
        let index = std::sync::Arc::new(index);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let index = index.clone();
                let key = key.clone();
                let dir = dir.clone();
                let root = temp.path().to_owned();
                scope.spawn(move || {
                    store_definitions(&root, &dir, &key, &[], &index, || true).unwrap()
                });
            }
        });
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_some());
    }

    #[test]
    fn definition_publisher_removes_abandoned_staging_under_lock() {
        let (temp, dir, key, index) = fixture();
        let cache = definition_cache_dir(temp.path());
        let staging = cache.join("g-abandoned-tmp");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("partial.sqlite"), b"partial").unwrap();
        store_definitions(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        assert!(!staging.exists());
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_some());
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, CacheKey, SymbolIndex) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("bazel-bin");
        fs::create_dir(&dir).unwrap();
        let key = CacheKey::new(root, &dir, &Config::default()).unwrap();
        let mut index = SymbolIndex::default();
        index.insert(Definition {
            symbol: "java Foo#".into(),
            name: "Foo".into(),
            kind: SymbolKind::Class,
            path: "src/Foo.java".into(),
            range: Range { start_line: 0, start_col: 6, end_line: 0, end_col: 9 },
            encoding: PositionEncoding::Utf16,
            implements: Vec::new(),
            documentation: vec!["A class".into()],
            signature: "class Foo".into(),
            enclosing: None,
        });
        (temp, dir, key, index)
    }

    #[test]
    fn navigation_reuses_only_the_matching_default_tree_without_enabling_builds() {
        let (temp, dir, mut key, index) = fixture();
        let root = temp.path().canonicalize().unwrap();
        key.bazel = Some("custom-bazel".into());
        key.scip_java = Some("/tools/scip-java".into());
        key.targets = vec!["//java/...".into()];
        store(&root, &dir, &key, &[], &index, || true).unwrap();
        let opts = cached_navigation_options(&root).unwrap();
        let config = Config::from_initialization_options(Some(&opts));
        assert!(!config.index.auto);
        assert_eq!(CacheKey::new(&root, &dir, &config).unwrap(), key);
        key.output_base = Some("/custom".into());
        store(&root, &dir, &key, &[], &index, || true).unwrap();
        assert!(cached_navigation_options(&root).is_none());
    }

    #[test]
    fn snapshot_round_trips_and_rejects_a_changed_key() {
        let (temp, dir, key, index) = fixture();
        store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let hit = load(temp.path(), &key).unwrap().unwrap();
        assert_eq!(hit.index.definition("java Foo#").unwrap().signature, "class Foo");
        assert_eq!(hit.index.search("foo").len(), 1);

        let mut changed = key.clone();
        changed.targets = vec!["//other/...".into()];
        assert!(load(temp.path(), &changed).unwrap().is_none());
    }

    #[test]
    fn old_format_is_rejected_before_its_body_is_decoded() {
        let (temp, dir, key, index) = fixture();
        store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let cache = cache_dir(temp.path());
        let current = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let generation = cache.join(current);
        let manifest_path = generation.join("manifest.json");
        let body = b"legacy body is deliberately unreadable";
        fs::write(generation.join("index.bin"), body).unwrap();
        let mut manifest: Manifest =
            serde_json::from_reader(File::open(&manifest_path).unwrap()).unwrap();
        manifest.version = 2;
        manifest.bytes = body.len() as u64;
        serde_json::to_writer(File::create(manifest_path).unwrap(), &manifest).unwrap();

        assert!(load(temp.path(), &key).unwrap().is_none());

        // A miss leaves the shard path available to rebuild the index.
        let mut shard = scip::types::Index::new();
        let mut doc = scip::types::Document::new();
        doc.relative_path = "src/Foo.java".into();
        let mut occurrence = scip::types::Occurrence::new();
        occurrence.symbol = "java Foo#".into();
        occurrence.range = vec![0, 6, 9];
        occurrence.symbol_roles = scip::types::SymbolRole::Definition as i32;
        doc.occurrences.push(occurrence);
        shard.documents.push(doc);
        fs::write(dir.join("target.scip"), shard.write_to_bytes().unwrap()).unwrap();
        let rebuilt = SymbolIndex::load_validated(&dir).unwrap().index;
        assert_eq!(rebuilt.definition("java Foo#").unwrap().path, "src/Foo.java");
    }

    #[test]
    fn checksum_rejects_a_same_length_body_mutation() {
        let (temp, dir, key, index) = fixture();
        store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let cache = cache_dir(temp.path());
        let current = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let body = cache.join(current).join("index.bin");
        let mut bytes = fs::read(&body).unwrap();
        let offset = bytes
            .windows(3)
            .position(|window| window == b"Foo")
            .expect("fixture symbol is present in the snapshot");
        bytes[offset] = b'G';
        fs::write(body, bytes).unwrap();

        assert!(load(temp.path(), &key).unwrap().is_none());
    }

    #[test]
    fn trailing_snapshot_data_is_rejected() {
        let (temp, dir, key, index) = fixture();
        store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        let cache = cache_dir(temp.path());
        let current = fs::read_to_string(cache.join("CURRENT")).unwrap();
        let generation = cache.join(current);
        let body = generation.join("index.bin");
        OpenOptions::new().append(true).open(&body).unwrap().write_all(b"trailing").unwrap();

        let manifest_path = generation.join("manifest.json");
        let mut manifest: Manifest =
            serde_json::from_reader(File::open(&manifest_path).unwrap()).unwrap();
        let bytes = fs::read(body).unwrap();
        manifest.bytes = bytes.len() as u64;
        manifest.checksum = FNV_OFFSET;
        update_checksum(&mut manifest.checksum, &bytes);
        serde_json::to_writer(File::create(manifest_path).unwrap(), &manifest).unwrap();

        assert!(load(temp.path(), &key).unwrap().is_none());
    }

    #[test]
    fn snapshot_round_trip_crosses_buffer_boundaries() {
        let (temp, dir, key, mut index) = fixture();
        for number in 0..1_000 {
            let name = format!("Type{number}");
            index.insert(Definition {
                symbol: format!("java {name}#"),
                name,
                kind: SymbolKind::Class,
                path: format!("src/Type{number}.java"),
                range: Range { start_line: 0, start_col: 6, end_line: 0, end_col: 10 },
                encoding: PositionEncoding::Utf16,
                implements: Vec::new(),
                documentation: Vec::new(),
                signature: String::new(),
                enclosing: None,
            });
        }
        store(temp.path(), &dir, &key, &[], &index, || true).unwrap();

        let hit = load(temp.path(), &key).unwrap().unwrap();
        assert!(hit.bytes > 8 * 1024);
        assert_eq!(hit.index.definition_count(), 1_001);
    }

    #[test]
    fn truncated_snapshot_falls_back_and_old_generations_are_pruned() {
        let (temp, dir, key, index) = fixture();
        for _ in 0..3 {
            store(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        }
        let cache = cache_dir(temp.path());
        let generations = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .count();
        assert_eq!(generations, 2);

        let current = fs::read_to_string(cache.join("CURRENT")).unwrap();
        fs::write(cache.join(current).join("index.bin"), b"broken").unwrap();
        assert!(load(temp.path(), &key).unwrap().is_none());
    }

    #[test]
    fn concurrent_publishers_leave_a_loadable_current_generation() {
        let (temp, dir, key, index) = fixture();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| store(temp.path(), &dir, &key, &[], &index, || true).unwrap());
            }
        });
        let hit = load(temp.path(), &key).unwrap().unwrap();
        assert_eq!(hit.index.definition_count(), 1);
        let generations = fs::read_dir(cache_dir(temp.path()))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .count();
        assert!(generations <= 2, "old cache generations should be bounded");
    }

    #[test]
    fn a_superseded_writer_stops_during_serialization() {
        let (temp, dir, key, index) = fixture();
        let checks = std::cell::Cell::new(0);

        let error = store(temp.path(), &dir, &key, &[], &index, || {
            let check = checks.get();
            checks.set(check + 1);
            check == 0
        })
        .expect_err("the second cancellation check should stop serialization");

        assert!(!error.to_string().is_empty());
        assert!(checks.get() >= 2, "serialization performed a cancellation check");
        assert!(!cache_dir(temp.path()).join("CURRENT").exists());
    }
}
