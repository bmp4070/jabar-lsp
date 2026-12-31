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
use symbol_index::disk::{
    DiskDefinitionIndex, PieceBuildStats, PieceMetadata, Segments, verified_pieces,
};
use symbol_index::{ShardMetadata, SymbolIndex};

use crate::config::Config;

// Rebuild older snapshots, which could silently omit typed-range occurrences.
const VERSION: u32 = 5;
// Partitioned definition generations are incompatible with earlier formats.
const DEFINITION_VERSION: u32 = 10;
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

/// One checked, immutable SQLite navigation generation.
pub struct DefinitionHit {
    pub reconciled: bool,
    pub shards: Vec<ShardMetadata>,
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
    segments: Option<Segments>,
    #[serde(default)]
    provenance_checksum: Option<[u8; 32]>,
    #[serde(default)]
    build_stats: Option<PieceBuildStats>,
}

fn provenance_checksum(manifest: &DefinitionManifest) -> io::Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&(
        manifest.version,
        &manifest.key,
        &manifest.shards,
        &manifest.pieces,
        &manifest.segments,
    ))?;
    Ok(Sha256::digest(bytes).into())
}

fn definition_data_name() -> &'static str {
    "pieces"
}

/// Repair a stale disk generation directly from its current shard list.
/// A first migration may still serve an existing full snapshot while building.
pub fn startup_segments(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
) -> io::Result<Option<DefinitionHit>> {
    if let Ok(Some(hit)) = load_definitions(root, dir, key) {
        return Ok(Some(hit));
    }
    if current_generation(&definition_cache_dir(root))?.is_none() && current_cache(root)?.is_some()
    {
        return Ok(None);
    }
    let shards = SymbolIndex::scan_shards(dir)?;
    if shards.is_empty() {
        return Ok(None);
    }
    let mut hit = refresh_segments(root, dir, key, &shards, || true)?;
    hit.reconciled = true;
    Ok(Some(hit))
}

/// Verifies the definition generation checksum and the recorded shards without walking the
/// whole output tree. Newly added shards remain unverified until a full scan.
/// A missing or mismatched generation is a cache miss.
pub fn load_definitions(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
) -> io::Result<Option<DefinitionHit>> {
    let Some(folder) = current_generation(&definition_cache_dir(root))? else {
        return Ok(None);
    };
    let manifest: DefinitionManifest = read_manifest(&folder)?;
    if manifest.version != DEFINITION_VERSION
        || manifest.key != *key
        || !key.still_current(root, dir)
    {
        return Ok(None);
    }
    let path = folder.join(definition_data_name());
    let Some(segments) = &manifest.segments else {
        return Ok(None);
    };
    if !segments.valid(manifest.shards.len(), manifest.pieces.len()) {
        return Ok(None);
    }
    if manifest.provenance_checksum != Some(provenance_checksum(&manifest)?) {
        return Ok(None);
    }
    if !verified_pieces(&path, &manifest.pieces).map_err(io::Error::other)? {
        return Ok(None);
    }
    if !recorded_shards_match(dir, &manifest.shards)? || !key.still_current(root, dir) {
        return Ok(None);
    }
    let index = segments.open(&path).map_err(io::Error::other)?;
    Ok(Some(DefinitionHit {
        reconciled: false,
        shards: manifest.shards,
        index,
        key: key.clone(),
        dir: dir.to_owned(),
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
    current: impl Fn() -> bool,
) -> io::Result<()> {
    publish_segments(
        root,
        dir,
        key,
        shards,
        Segments::fits_single(shards).then_some(index),
        current,
    )
}

pub fn refresh_segments(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
    shards: &[ShardMetadata],
    current: impl Fn() -> bool,
) -> io::Result<DefinitionHit> {
    publish_segments(root, dir, key, shards, None, current)?;
    load_definitions(root, dir, key)?
        .filter(|hit| hit.shards == shards)
        .ok_or_else(|| io::Error::other("SQLite generation changed during refresh"))
}

fn publish_segments(
    root: &Path,
    dir: &Path,
    key: &CacheKey,
    shards: &[ShardMetadata],
    index: Option<&SymbolIndex>,
    is_current: impl Fn() -> bool,
) -> io::Result<()> {
    if !is_current() {
        return Err(io::Error::other("definition cache generation superseded"));
    }
    let cache = paths::workspace::directory(root, ".jabar/index/definitions")?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(paths::workspace::checked_path(&cache, Path::new("PUBLISH.lock"))?)?;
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
        if let Some(id) = name.strip_suffix("-tmp") {
            if generation_name(id) && entry.file_type()?.is_dir() {
                remove_generation(&entry.path());
            } else if id.strip_prefix("CURRENT-").is_some_and(generation_name)
                && entry.file_type()?.is_file()
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    let previous = current_generation(&cache)?.and_then(|folder| {
        let manifest: DefinitionManifest = read_manifest(&folder).ok()?;
        (manifest.version == DEFINITION_VERSION
            && manifest.key == *key
            && manifest.segments.as_ref()?.valid(manifest.shards.len(), manifest.pieces.len())
            && manifest.provenance_checksum == Some(provenance_checksum(&manifest).ok()?))
        .then_some((folder.join(definition_data_name()), manifest))
    });
    if previous.as_ref().is_some_and(|(_, manifest)| manifest.shards == shards)
        && matches!(load_definitions(root, dir, key), Ok(Some(_)))
    {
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
        let previous = previous.as_ref().and_then(|(p, m)| {
            Some((p.as_path(), m.segments.as_ref()?, m.shards.as_slice(), m.pieces.as_slice()))
        });
        let (segments, mut pieces, build_stats) = if let Some(index) = index {
            Segments::single(&path, index, shards, &is_current)
        } else {
            Segments::build(&path, dir, shards, previous, &is_current)
        }
        .map_err(io::Error::other)?;
        if index.is_none()
            && segments.open(&path).map_err(io::Error::other)?.definition_count() == 0
        {
            return Err(io::Error::other("no usable definitions after reload"));
        }
        if !is_current()
            || SymbolIndex::scan_shards(dir)? != shards
            || !key.still_current(root, dir)
        {
            return Err(io::Error::other(
                "shards or workspace changed while building definition cache",
            ));
        }
        // The current pointer remains untouched until publication. Prune
        // only older generations before recording final hard-link identities.
        cleanup(&cache, false);
        symbol_index::disk::after_prune(&path, &mut pieces).map_err(io::Error::other)?;
        let mut manifest = DefinitionManifest {
            version: DEFINITION_VERSION,
            key: key.clone(),
            shards: shards.to_vec(),
            pieces,
            segments: Some(segments),
            provenance_checksum: None,
            build_stats: Some(build_stats),
        };
        manifest.provenance_checksum = Some(provenance_checksum(&manifest)?);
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
        let mut current = File::create_new(&pointer)?;
        current.write_all(generation.as_bytes())?;
        current.sync_all()?;
        if !is_current() || !key.still_current(root, dir) {
            let _ = fs::remove_file(&pointer);
            return Err(io::Error::other("definition cache generation superseded"));
        }
        fs::rename(pointer, cache.join("CURRENT"))?;
        published = true;
        File::open(&cache)?.sync_all()?;

        Ok(())
    })();
    if result.is_err() {
        remove_generation(&staging);
        if !published {
            remove_generation(&cache.join(&generation));
        }
    }
    result
}

/// Removes the published pointer after a confirmed empty shard set. Old
/// generations remain as a fallback for manual inspection and are pruned by a
/// later successful store.
pub fn invalidate(root: &Path) {
    for name in [".jabar/index/cache/CURRENT", ".jabar/index/definitions/CURRENT"] {
        if let Ok(pointer) = paths::workspace::checked_path(root, Path::new(name)) {
            let _ = fs::remove_file(pointer);
        }
    }
}

fn current_cache(root: &Path) -> io::Result<Option<PathBuf>> {
    current_generation(&cache_dir(root))
}

fn read_manifest<T: serde::de::DeserializeOwned>(dir: &Path) -> io::Result<T> {
    let bytes = paths::workspace::read(dir, "manifest.json", 64 * 1024 * 1024)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn read_pointer(cache: &Path) -> io::Result<String> {
    String::from_utf8(paths::workspace::read(cache, "CURRENT", 128)?).map_err(io::Error::other)
}

fn current_generation(cache: &Path) -> io::Result<Option<PathBuf>> {
    let root = cache.ancestors().nth(3).ok_or_else(|| io::Error::other("invalid cache root"))?;
    let relative = cache.strip_prefix(root).map_err(io::Error::other)?;
    paths::workspace::checked_path(root, relative)?;
    let generation = match read_pointer(cache) {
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
    let dir = paths::workspace::checked_path(cache, Path::new(generation))?;
    for name in ["manifest.json", "index.bin", "pieces"] {
        paths::workspace::checked_path(&dir, Path::new(name))?;
    }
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
    let read = |dir: PathBuf, version: u32| {
        let header: Header = read_manifest(&dir).ok()?;
        (header.version == version).then_some(header.key)
    };
    // A snapshot can be newer while SQLite publication is in flight.
    let key =
        current_cache(root).ok().flatten().and_then(|dir| read(dir, VERSION)).or_else(|| {
            read(current_generation(&definition_cache_dir(root)).ok()??, DEFINITION_VERSION)
        })?;
    if key.output_base.is_some()
        || key.workspace != root
        || key.output_tree != fs::canonicalize(root.join("bazel-bin")).ok()?
    {
        return None;
    }
    Some(serde_json::json!({"index":{"auto":false,"targets":key.targets}}))
}

/// Returns a validated snapshot, or a miss. Corruption never prevents a shard
/// fallback, and no recursive filesystem walk occurs on this path.
pub fn load(root: &Path, key: &CacheKey) -> io::Result<Option<CacheHit>> {
    let Some(dir) = current_cache(root)? else { return Ok(None) };
    let manifest: Manifest = read_manifest(&dir)?;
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
    let cache = paths::workspace::directory(root, ".jabar/index/cache")?;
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
            .open(paths::workspace::checked_path(&cache, Path::new("PUBLISH.lock"))?)?;
        lock.lock()?;
        if !is_current()
            || !key.still_current(root, dir)
            || SymbolIndex::scan_shards(dir)? != shards
        {
            return Err(io::Error::other("cache generation superseded before publication"));
        }
        fs::rename(&staging, cache.join(&generation))?;

        let pointer = cache.join(format!("CURRENT-{generation}-tmp"));
        let mut current = File::create_new(&pointer)?;
        current.write_all(generation.as_bytes())?;
        current.sync_all()?;
        if !is_current() || !key.still_current(root, dir) {
            let _ = fs::remove_file(&pointer);
            return Err(io::Error::other("cache generation superseded before publication"));
        }
        fs::rename(pointer, cache.join("CURRENT"))?;
        cleanup(&cache, true);
        Ok(())
    })();
    if result.is_err() {
        remove_generation(&staging);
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

fn generation_name(name: &str) -> bool {
    let mut parts = name.split('-');
    parts.next() == Some("g")
        && (0..3).all(|_| {
            parts.next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        && parts.next().is_none()
}

// Remove only files Jabar creates. Preserve foreign files even in a
// directory whose name happens to resemble a generation.
fn remove_generation(path: &Path) {
    if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let pieces = path.join("pieces");
    if pieces.symlink_metadata().is_ok_and(|m| m.is_dir())
        && let Ok(entries) = fs::read_dir(&pieces)
    {
        for entry in entries.flatten() {
            let filename = entry.file_name();
            if filename
                .to_str()
                .and_then(|s| s.strip_prefix("part-"))
                .and_then(|s| s.strip_suffix(".sqlite"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(pieces);
    }
    for file in ["index.bin", "manifest.json"] {
        let _ = fs::remove_file(path.join(file));
    }
    let _ = fs::remove_dir(path);
}

fn cleanup(cache: &Path, keep_fallback: bool) {
    let current = match read_pointer(cache) {
        Ok(name) => name,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    let Ok(entries) = fs::read_dir(cache) else { return };
    let mut generations: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            (entry.file_type().ok()?.is_dir() && generation_name(&name))
                .then_some((name, entry.path()))
        })
        .collect();
    generations.sort_by(|a, b| b.0.cmp(&a.0));
    let mut kept_fallback = false;
    for (name, path) in generations {
        if name == current {
            continue;
        }
        if keep_fallback && !kept_fallback {
            kept_fallback = true;
            continue;
        }
        remove_generation(&path);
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
        let file = symbol_index::disk::piece_path(
            &cache.join(generation.trim()).join(definition_data_name()),
            0,
        );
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
    fn changed_shards_keep_old_reader_consistent() {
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
        assert_ne!(new_manifest.pieces[0].input_checksum, old_manifest.pieces[0].input_checksum);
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
    fn damaged_segment_metadata_cannot_authorize_reuse() {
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
        assert!(before.segments.is_some());
        assert_eq!(before.provenance_checksum, Some(provenance_checksum(&before).unwrap()));
        let old_reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();

        // Same intern order, but the first shard's bytes and contribution change.
        write_shard(&a, "java A#", "src/A.java", 2);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (manifest_path, after) = manifest(&cache);
        assert_eq!(after.build_stats.as_ref().unwrap().reused_pieces, 0);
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

        // A corrupted segment boundary must never authorize reuse.
        let mut corrupt = after;
        corrupt.segments.as_mut().unwrap().ends[0] = 0;
        serde_json::to_writer(File::create(manifest_path).unwrap(), &corrupt).unwrap();
        assert!(load_definitions(temp.path(), &dir, &key).unwrap().is_none());
        write_shard(&a, "java A#", "src/A.java", 3);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (_, after) = manifest(&cache);
        assert_eq!(after.build_stats.as_ref().unwrap().reused_pieces, 0);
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

        // A change in symbol order must be reflected in the new generation.
        write_shard(&a, "java C#", "src/A.java", 1);
        let changed = SymbolIndex::load_validated(&dir).unwrap();
        store_definitions(temp.path(), &dir, &key, &changed.shards, &changed.index, || true)
            .unwrap();
        let (_, after) = manifest(&cache);
        assert_eq!(after.build_stats.as_ref().unwrap().reused_pieces, 0);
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
        assert_eq!(manifest.shards, added.shards);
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
        // Two unrelated symbols at one range are ambiguous whatever order they
        // were interned in; nothing is picked by position.
        assert_eq!(old.index.symbol_at(&unchanged_file, 0, 1), None);
        assert!(old.index.resolve_at(&unchanged_file, 0, 1).is_ambiguous());
        store_definitions(temp.path(), &dir, &key, &old.shards, &old.index, || true).unwrap();
        write(&first, early_file, &["LongSymbolC"]);
        let new = SymbolIndex::load_validated(&dir).unwrap();
        assert_eq!(new.index.symbol_at(&unchanged_file, 0, 1), None);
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
        assert_eq!(manifest.build_stats.unwrap().reused_pieces, 0);
        let reader = load_definitions(temp.path(), &dir, &key).unwrap().unwrap();
        let resolved = reader.index.resolve_at(&unchanged_file, 0, 1).unwrap();
        assert_eq!(resolved.selected, None);
        assert_eq!(resolved.candidates, ["A", "B"]);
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
        let staging = cache.join("g-1-2-3-tmp");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("manifest.json"), b"partial").unwrap();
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
    fn cleanup_preserves_unrelated_files() {
        let (temp, dir, key, index) = fixture();
        let cache = definition_cache_dir(temp.path());
        let names = ["g-user-project", "g-1-2-3", "g-1-2-4-tmp"];
        for name in names {
            let folder = cache.join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("notes.txt"), "keep").unwrap();
        }
        store_definitions(temp.path(), &dir, &key, &[], &index, || true).unwrap();
        for name in names {
            assert!(cache.join(name).join("notes.txt").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_parent_is_rejected() {
        let (temp, dir, key, index) = fixture();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), temp.path().join(".jabar")).unwrap();
        assert!(store(temp.path(), &dir, &key, &[], &index, || true).is_err());
        assert!(store_definitions(temp.path(), &dir, &key, &[], &index, || true).is_err());
        assert!(fs::read_dir(other.path()).unwrap().next().is_none());
    }

    #[test]
    fn navigation_reuses_only_the_matching_default_tree_without_enabling_builds() {
        let (temp, dir, mut key, index) = fixture();
        let root = temp.path().canonicalize().unwrap();
        key.bazel = Some("custom-bazel".into());
        key.scip_java = Some("/tools/scip-java".into());
        key.targets = vec!["//java/...".into()];
        store_definitions(&root, &dir, &key, &[], &index, || true).unwrap();
        let opts = cached_navigation_options(&root).unwrap();
        let config = Config::from_initialization_options(Some(&opts));
        assert!(!config.index.auto);
        assert!(config.bazel.is_none());
        assert!(config.index.scip_java.is_none());
        assert_eq!(config.index.targets, key.targets);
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
