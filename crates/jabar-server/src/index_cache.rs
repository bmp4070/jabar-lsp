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
use symbol_index::disk::DiskDefinitionIndex;
use symbol_index::{ShardMetadata, SymbolIndex};

use crate::config::Config;

// Rebuild older snapshots, which could silently omit typed-range occurrences.
const VERSION: u32 = 4;
// The compact definition database is incompatible with the original layout.
const DEFINITION_VERSION: u32 = 5;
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
    pub shards: Vec<ShardMetadata>,
}

#[derive(Serialize, Deserialize)]
struct DefinitionManifest {
    version: u32,
    key: CacheKey,
    shards: Vec<ShardMetadata>,
    bytes: u64,
    checksum: [u8; 32],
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
    "definitions.sqlite"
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
    let (bytes, checksum) = definition_data_hash(&path, false)?;
    if bytes != manifest.bytes {
        return Ok(None);
    }
    if checksum != manifest.checksum
        || !recorded_shards_match(dir, &manifest.shards)?
        || !key.still_current(root, dir)
    {
        return Ok(None);
    }
    let index = DiskDefinitionIndex::open(&path).map_err(io::Error::other)?;
    Ok(Some(DefinitionHit {
        index,
        key: key.clone(),
        dir: dir.to_owned(),
        shards: manifest.shards,
    }))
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
    if matches!(load_definitions(root, dir, key), Ok(Some(hit)) if hit.shards == shards) {
        return Ok(());
    }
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
        DiskDefinitionIndex::create_new(&path, index, &is_current).map_err(io::Error::other)?;
        let (bytes, checksum) = definition_data_hash(&path, true)?;
        if !is_current()
            || SymbolIndex::scan_shards(dir)? != shards
            || !key.still_current(root, dir)
        {
            return Err(io::Error::other(
                "shards or workspace changed while building definition cache",
            ));
        }
        let manifest = DefinitionManifest {
            version: DEFINITION_VERSION,
            key: key.clone(),
            shards: shards.to_vec(),
            bytes,
            checksum,
        };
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

/// Returns a validated snapshot, or a miss. Corruption never prevents a shard
/// fallback, and no recursive filesystem walk occurs on this path.
pub fn load(root: &Path, key: &CacheKey) -> io::Result<Option<CacheHit>> {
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
        let file = cache.join(generation.trim()).join(definition_data_name());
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
        manifest.version = VERSION;
        serde_json::to_writer(File::create(manifest_path).unwrap(), &manifest).unwrap();
        fs::remove_file(dir.join(definition_data_name())).unwrap();
        assert!(
            load_definitions(temp.path(), &temp.path().join("bazel-bin"), &key).unwrap().is_none()
        );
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
