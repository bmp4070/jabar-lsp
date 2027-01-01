//! Source provenance: what is known about the bytes a symbol index was built from.
//!
//! Three independent facts can be recorded for a source file, and they are not
//! interchangeable:
//!
//! * the **compiler input hash**: the digest of the file as the compiler action
//!   read it, captured while the index was produced (see `compiler_inputs`);
//! * the **observation hash**: the digest of the file when this server first
//!   looked at it. This is a change detector only. A file edited between the
//!   compile and the first look is hashed in its edited form and then reads as
//!   unchanged, so an observation can never prove the index describes the file;
//! * the **current hash**: the digest of the file now.
//!
//! Only a compiler input hash equal to the current hash yields
//! [`Provenance::CompilerInputVerified`]. Everything else is weaker, and an
//! unchanged observation is deliberately reported as `UnchangedSinceObservation`
//! rather than as anything that reads like "current".
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    path::Path,
};
use symbol_index::ShardMetadata;

/// What is known about one file relative to the index that describes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// The compiler read exactly the bytes now on disk.
    CompilerInputVerified,
    /// The compiler read different bytes from those now on disk.
    CompilerInputMismatch,
    /// No compiler evidence, and the file differs from our first observation.
    ChangedSinceObservation,
    /// No compiler evidence; the file matches our first observation. This says
    /// nothing about whether the observation matched the compiler's input.
    UnchangedSinceObservation,
    /// Nothing is known, or what is known is contradictory or unreadable.
    Unknown,
    /// The file no longer exists.
    Missing,
    /// Evidence is still being gathered.
    Checking,
}

impl Provenance {
    /// A location in this state must not be presented as describing the file.
    pub fn known_stale(self) -> bool {
        matches!(self, Self::CompilerInputMismatch | Self::ChangedSinceObservation | Self::Missing)
    }
}

/// Everything consulted to reach a [`Provenance`], for explanation and tests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Evidence {
    pub generation: String,
    pub path: String,
    pub compiler_input_hash: Option<Vec<u8>>,
    pub observation_hash: Option<Vec<u8>>,
    pub current_hash: Option<Vec<u8>>,
    pub provenance: Provenance,
    /// Why the evidence was downgraded, when it was.
    pub reason: Option<&'static str>,
}

/// The compiler's recorded digest for a path, or the fact that sources disagree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompilerInput {
    Hash(Vec<u8>),
    /// Two shards recorded different digests for one path. Neither is trusted.
    Conflict,
}

/// Counts of the files a request consulted, by provenance.
#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceSummary {
    pub compiler_input_verified: usize,
    pub compiler_input_mismatch: usize,
    pub changed_since_observation: usize,
    pub unchanged_since_observation: usize,
    pub unknown: usize,
    pub missing: usize,
    pub checking: usize,
    /// Files for which a first-observation hash existed, whatever else is known.
    pub observation_available: usize,
}

impl ProvenanceSummary {
    pub fn total(&self) -> usize {
        self.compiler_input_verified
            + self.compiler_input_mismatch
            + self.changed_since_observation
            + self.unchanged_since_observation
            + self.unknown
            + self.missing
            + self.checking
    }

    /// Every consulted file was proven to match the compiler's input.
    pub fn all_verified(&self) -> bool {
        self.total() == self.compiler_input_verified
    }

    pub fn any_known_stale(&self) -> bool {
        self.compiler_input_mismatch + self.changed_since_observation + self.missing > 0
    }

    /// The response shape: three booleans for quick reading plus the counts
    /// they were derived from. `vacuous` says whether an answer that consulted
    /// no files may still count as verified (it returned nothing to verify).
    pub fn report(&self, vacuous: bool) -> ProvenanceReport {
        ProvenanceReport {
            compiler_input_verified: self.all_verified() && (self.total() > 0 || vacuous),
            observation_available: self.observation_available > 0,
            changed_since_observation: self.changed_since_observation > 0,
            files: self.clone(),
        }
    }

    fn count(&mut self, provenance: Provenance) {
        match provenance {
            Provenance::CompilerInputVerified => self.compiler_input_verified += 1,
            Provenance::CompilerInputMismatch => self.compiler_input_mismatch += 1,
            Provenance::ChangedSinceObservation => self.changed_since_observation += 1,
            Provenance::UnchangedSinceObservation => self.unchanged_since_observation += 1,
            Provenance::Unknown => self.unknown += 1,
            Provenance::Missing => self.missing += 1,
            Provenance::Checking => self.checking += 1,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceReport {
    pub compiler_input_verified: bool,
    pub observation_available: bool,
    pub changed_since_observation: bool,
    pub files: ProvenanceSummary,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Current {
    Present(Vec<u8>),
    Missing,
    Unreadable,
}

impl Current {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        Self::Present(Sha256::digest(bytes).to_vec())
    }
}

/// State that lives for exactly one request, so a path is read and hashed at
/// most once however many operations consult it.
pub(crate) struct RequestScope<'a> {
    baseline: &'a Observations,
    digests: RefCell<HashMap<String, Current>>,
    seen: RefCell<BTreeMap<String, (Provenance, bool)>>,
}

#[derive(Default)]
pub struct Observations {
    generation: String,
    hashes: HashMap<String, Vec<u8>>,
    compiler: HashMap<String, CompilerInput>,
    /// The newest shard write time. A source file modified after this cannot
    /// have been fully described by the shards; used only as a downgrade hint.
    newest_shard_ns: Option<u64>,
    /// (accepted, rejected) sidecar manifests for this shard generation.
    manifests: (usize, usize),
    /// How many shards the loaded index was built from.
    shard_count: usize,
    pending: bool,
}

/// The digest of a workspace file as the server reads it.
pub(crate) fn digest(root: &Path, path: &str) -> Option<Vec<u8>> {
    let bytes = paths::workspace::read(root, path, paths::workspace::MAX_SOURCE_BYTES).ok()?;
    Some(Sha256::digest(bytes).to_vec())
}

fn read_current(root: &Path, path: &str) -> Current {
    match paths::workspace::read(root, path, paths::workspace::MAX_SOURCE_BYTES) {
        Ok(bytes) => Current::from_bytes(&bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Current::Missing,
        Err(_) => Current::Unreadable,
    }
}

fn modified_ns(root: &Path, path: &str) -> Option<u64> {
    let file = paths::workspace::checked_path(root, Path::new(path)).ok()?;
    let nanos =
        file.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(nanos.as_nanos()).ok()
}

pub(crate) fn generation_of(shards: &[ShardMetadata]) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(shards)?).into())
}

impl Observations {
    /// An observation set that has not finished loading.
    pub fn pending() -> Self {
        Self { pending: true, ..Self::default() }
    }

    pub fn load(
        root: &Path,
        shard_dir: &Path,
        shards: &[ShardMetadata],
        paths: impl Iterator<Item = String>,
    ) -> Result<Self> {
        let dir = paths::workspace::directory(root, ".jabar/index/native")?;
        let mut db = Connection::open(paths::workspace::checked_path(
            &dir,
            Path::new("observations-v1.sqlite"),
        )?)?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS observations(generation BLOB, path TEXT, hash BLOB, PRIMARY KEY(generation,path)) WITHOUT ROWID;")?;
        let generation = generation_of(shards)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS compiler_inputs_v1(generation BLOB, path TEXT, hash BLOB, conflict INTEGER, PRIMARY KEY(generation,path)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS compiler_input_scans_v1(generation BLOB PRIMARY KEY, accepted INTEGER, rejected INTEGER) WITHOUT ROWID;",
        )?;
        let tx = db.transaction()?;
        let mut hashes = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT path, hash FROM observations WHERE generation=?")?;
            for row in stmt.query_map([generation.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (path, hash) = row?;
                hashes.insert(path, hash);
            }
        }
        if hashes.is_empty() {
            let mut stmt = tx.prepare("INSERT OR IGNORE INTO observations VALUES (?1,?2,?3)")?;
            for path in paths {
                if !path.ends_with(".java") || hashes.contains_key(&path) {
                    continue;
                }
                let Some(hash) = digest(root, &path) else { continue };
                stmt.execute(params![generation.as_slice(), path, hash])?;
                hashes.insert(path, hash);
            }
        }
        let (compiler, manifests) = compiler_inputs_for(&tx, &generation, shard_dir, shards)?;
        tx.commit()?;
        Ok(Self {
            generation: hex(&generation),
            hashes,
            compiler,
            manifests,
            shard_count: shards.len(),
            newest_shard_ns: shards.iter().map(|s| s.modified_ns).max(),
            ..Self::default()
        })
    }

    /// Attaches the compiler's own record of the bytes it read.
    #[cfg(test)]
    pub fn with_compiler_inputs(mut self, inputs: HashMap<String, CompilerInput>) -> Self {
        self.compiler = inputs;
        self
    }

    /// Concurrent readers share the baseline, never a digest or an answer summary.
    pub(crate) fn request(&self) -> RequestScope<'_> {
        RequestScope { baseline: self, digests: Default::default(), seen: Default::default() }
    }
}

impl RequestScope<'_> {
    /// The provenance of every file consulted since the request began.
    pub fn request_summary(&self) -> ProvenanceSummary {
        let mut summary = ProvenanceSummary::default();
        for (provenance, observed) in self.seen.borrow().values() {
            summary.count(*provenance);
            summary.observation_available += usize::from(*observed);
        }
        summary
    }

    pub(crate) fn current(&self, root: &Path, path: &str) -> Current {
        if let Some(hit) = self.digests.borrow().get(path) {
            return hit.clone();
        }
        let read = read_current(root, path);
        self.digests.borrow_mut().insert(path.to_owned(), read.clone());
        read
    }

    pub fn evidence(&self, root: &Path, path: &str) -> Evidence {
        self.evidence_of(root, path, true)
    }

    /// Like [`RequestScope::stale`], but the file is not entered in the
    /// request's provenance summary. For routing decisions that look at files
    /// the answer will not necessarily use.
    #[cfg(any(test, feature = "native-semantic"))]
    pub fn stale_unrecorded(&self, root: &Path, path: &str) -> bool {
        self.evidence_of(root, path, false).provenance.known_stale()
    }

    fn evidence_of(&self, root: &Path, path: &str, record: bool) -> Evidence {
        let observation = self.baseline.hashes.get(path);
        let compiler = self.baseline.compiler.get(path);
        let mut reason = None;
        let current = if observation.is_none() && compiler.is_none() {
            // Nothing to compare against: avoid reading a file we cannot judge.
            None
        } else {
            Some(self.current(root, path))
        };
        let provenance = match (compiler, observation, &current) {
            (Some(CompilerInput::Conflict), ..) => {
                reason = Some("shards recorded conflicting compiler input digests");
                Provenance::Unknown
            }
            (Some(CompilerInput::Hash(_)), _, Some(Current::Missing)) => Provenance::Missing,
            (Some(CompilerInput::Hash(_)), _, Some(Current::Unreadable)) => {
                reason = Some("the source could not be read to compare with the compiler input");
                Provenance::Unknown
            }
            (Some(CompilerInput::Hash(wanted)), _, Some(Current::Present(now))) => {
                if wanted == now {
                    Provenance::CompilerInputVerified
                } else {
                    Provenance::CompilerInputMismatch
                }
            }
            (None, Some(_), Some(Current::Missing)) => Provenance::Missing,
            (None, Some(_), Some(Current::Unreadable)) => {
                reason = Some("the source could not be read");
                Provenance::Unknown
            }
            (None, Some(seen), Some(Current::Present(now))) if seen != now => {
                Provenance::ChangedSinceObservation
            }
            (None, Some(_), Some(Current::Present(_))) => {
                // Unchanged since we first looked, but a file written after the
                // shards were may have been edited before that look.
                if self.newer_than_shards(root, path) {
                    reason = Some(
                        "the source was modified after the index was built and has no compiler input fingerprint",
                    );
                    Provenance::Unknown
                } else {
                    Provenance::UnchangedSinceObservation
                }
            }
            _ if self.baseline.pending => Provenance::Checking,
            _ => Provenance::Unknown,
        };
        if record {
            self.seen.borrow_mut().insert(path.to_owned(), (provenance, observation.is_some()));
        }
        Evidence {
            generation: self.baseline.generation.clone(),
            path: path.to_owned(),
            compiler_input_hash: match compiler {
                Some(CompilerInput::Hash(h)) => Some(h.clone()),
                _ => None,
            },
            observation_hash: observation.cloned(),
            current_hash: match current {
                Some(Current::Present(h)) => Some(h),
                _ => None,
            },
            provenance,
            reason,
        }
    }

    fn newer_than_shards(&self, root: &Path, path: &str) -> bool {
        match (self.baseline.newest_shard_ns, modified_ns(root, path)) {
            (Some(shards), Some(file)) => file > shards,
            _ => false,
        }
    }

    /// Whether a location in `path` is known not to match the index.
    pub fn stale(&self, root: &Path, path: &str) -> bool {
        self.evidence(root, path).provenance.known_stale()
    }
}

impl Observations {
    pub fn contains(&self, path: &str) -> bool {
        self.hashes.contains_key(path)
    }

    #[cfg(test)]
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// How many compiler input manifests were accepted and rejected.
    pub fn manifests(&self) -> (usize, usize) {
        self.manifests
    }

    /// Whether every shard of the loaded index has an accepted manifest. Only
    /// then can an answer that consulted no file claim to be verified: with a
    /// shard lacking one, "nothing was found" may be the unverified part.
    pub fn fully_manifested(&self) -> bool {
        self.shard_count > 0 && self.manifests == (self.shard_count, 0)
    }
}

/// The compiler record for a shard generation, scanned once and then served
/// from the same database. The scan and its rows commit together, so a reader
/// never sees a half-published set.
fn compiler_inputs_for(
    tx: &rusqlite::Transaction<'_>,
    generation: &[u8; 32],
    shard_dir: &Path,
    shards: &[ShardMetadata],
) -> Result<(HashMap<String, CompilerInput>, (usize, usize))> {
    // The cache is keyed by the sidecars as well as the shards: a manifest that
    // lands after its shard (or is replaced) must not be hidden by a scan made
    // before it existed.
    let mut keyed = Sha256::new();
    keyed.update(generation);
    keyed.update(crate::compiler_inputs::sidecar_fingerprint(shard_dir, shards));
    let scan_key: [u8; 32] = keyed.finalize().into();
    let generation = &scan_key;
    let scanned: Option<(usize, usize)> = tx
        .query_row(
            "SELECT accepted, rejected FROM compiler_input_scans_v1 WHERE generation=?",
            [generation.as_slice()],
            |r| Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize)),
        )
        .ok();
    if let Some(counts) = scanned {
        let mut inputs = HashMap::new();
        let mut stmt =
            tx.prepare("SELECT path, hash, conflict FROM compiler_inputs_v1 WHERE generation=?")?;
        for row in stmt.query_map([generation.as_slice()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)?))
        })? {
            let (path, hash, conflict) = row?;
            inputs.insert(
                path,
                if conflict != 0 { CompilerInput::Conflict } else { CompilerInput::Hash(hash) },
            );
        }
        return Ok((inputs, counts));
    }
    let collected = crate::compiler_inputs::collect(shard_dir, shards);
    for (shard, reason) in &collected.rejected {
        tracing::warn!(shard = %shard.display(), %reason, "ignoring compiler input manifest");
    }
    {
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO compiler_inputs_v1 VALUES (?1,?2,?3,?4)")?;
        for (path, input) in &collected.inputs {
            match input {
                CompilerInput::Hash(hash) => {
                    insert.execute(params![generation.as_slice(), path, hash, 0])?
                }
                CompilerInput::Conflict => {
                    insert.execute(params![generation.as_slice(), path, Vec::<u8>::new(), 1])?
                }
            };
        }
    }
    let counts = (collected.accepted, collected.rejected.len());
    tx.execute(
        "INSERT OR REPLACE INTO compiler_input_scans_v1 VALUES (?1,?2,?3)",
        params![generation.as_slice(), counts.0 as i64, counts.1 as i64],
    )?;
    Ok((collected.inputs, counts))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shards(modified_ns: u64) -> Vec<ShardMetadata> {
        vec![ShardMetadata { path: "a.scip".into(), len: 1, modified_ns }]
    }

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/PaymentService.java"), "class PaymentService {}")
            .unwrap();
        dir
    }

    fn sha(text: &str) -> Vec<u8> {
        Sha256::digest(text.as_bytes()).to_vec()
    }

    const PATH: &str = "src/PaymentService.java";

    fn observed(dir: &Path, modified_ns: u64) -> Observations {
        Observations::load(dir, dir, &shards(modified_ns), [PATH.to_owned()].into_iter()).unwrap()
    }

    fn shard_with_manifest(dir: &Path, with_manifest: bool) -> Vec<ShardMetadata> {
        let shard = dir.join("a.scip");
        std::fs::write(&shard, "shard-bytes").unwrap();
        if with_manifest {
            write_manifest(dir);
        }
        let (len, modified_ns) = crate::compiler_inputs::identity_of(&shard).unwrap();
        vec![ShardMetadata { path: "a.scip".into(), len, modified_ns }]
    }

    fn write_manifest(dir: &Path) {
        let digest: String =
            Sha256::digest(b"shard-bytes").iter().map(|b| format!("{b:02x}")).collect();
        let source: String =
            Sha256::digest(b"class PaymentService {}").iter().map(|b| format!("{b:02x}")).collect();
        let manifest = serde_json::json!({
            "schemaVersion": 1,
            "shardIdentity": { "algorithm": "sha256", "digest": digest },
            "target": "//pay:service",
            "configurationId": "cfg",
            "indexer": "scip-java",
            "documents": [{
                "path": PATH, "algorithm": "sha256",
                "compilerInputDigest": source, "origin": "compiler_action_input",
            }],
        });
        std::fs::write(dir.join("a.scip-inputs.json"), serde_json::to_vec(&manifest).unwrap())
            .unwrap();
    }

    #[test]
    fn a_manifest_that_lands_after_its_shard_is_picked_up_on_the_next_load() {
        // Finding 5: the scan used to be cached per shard generation, so a
        // sidecar written later was never seen, even across restarts.
        let dir = workspace();
        let shards = shard_with_manifest(dir.path(), false);
        let load = |shards: &[ShardMetadata]| {
            Observations::load(dir.path(), dir.path(), shards, [PATH.to_owned()].into_iter())
                .unwrap()
        };
        let first = load(&shards);
        assert_eq!(first.manifests(), (0, 0));
        assert!(!first.fully_manifested());
        write_manifest(dir.path());
        let second = load(&shards);
        assert_eq!(second.manifests(), (1, 0));
        assert!(second.fully_manifested());
        assert_eq!(
            second.request().evidence(dir.path(), PATH).provenance,
            Provenance::CompilerInputVerified
        );
    }

    #[test]
    fn a_manifest_for_a_shard_rebuilt_after_loading_does_not_verify_the_loaded_occurrences() {
        // Finding 2: the index was loaded from the old shard; a rebuild then
        // wrote a new shard and a manifest that validates against it.
        let dir = workspace();
        let loaded = shard_with_manifest(dir.path(), false);
        std::fs::write(dir.path().join("a.scip"), "shard-bytes").unwrap();
        write_manifest(dir.path());
        let stale_identity = vec![ShardMetadata { len: loaded[0].len + 1, ..loaded[0].clone() }];
        let observations = Observations::load(
            dir.path(),
            dir.path(),
            &stale_identity,
            [PATH.to_owned()].into_iter(),
        )
        .unwrap();
        assert_eq!(observations.manifests(), (0, 1));
        assert!(!observations.fully_manifested());
        assert_ne!(
            observations.request().evidence(dir.path(), PATH).provenance,
            Provenance::CompilerInputVerified
        );
    }

    #[test]
    fn a_routing_probe_does_not_enter_the_provenance_summary() {
        // Finding 6: native routing used to check every snapshot file with
        // `stale`, filling the summary with files the answer never used.
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX);
        let request = observations.request();
        assert!(!request.stale_unrecorded(dir.path(), PATH));
        assert_eq!(request.request_summary().total(), 0);
        assert!(!request.stale(dir.path(), PATH));
        assert_eq!(request.request_summary().total(), 1);
    }

    #[test]
    fn an_unchanged_observation_is_never_reported_as_compiler_verified() {
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX);
        let evidence = observations.request().evidence(dir.path(), PATH);
        assert_eq!(evidence.provenance, Provenance::UnchangedSinceObservation);
        assert!(evidence.compiler_input_hash.is_none());
        assert!(!observations.request().stale(dir.path(), PATH));
    }

    #[test]
    fn a_change_after_observation_is_stale() {
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX);
        std::fs::write(dir.path().join(PATH), "class PaymentService { int x; }").unwrap();
        assert_eq!(
            observations.request().evidence(dir.path(), PATH).provenance,
            Provenance::ChangedSinceObservation
        );
        assert!(observations.request().stale(dir.path(), PATH));
    }

    #[test]
    fn a_file_edited_before_first_observation_is_unknown_not_unchanged() {
        // The compile saw one version; the file was edited; only then did the
        // server look. The observation matches the file, not the compiler.
        let dir = workspace();
        let observations = observed(dir.path(), 1);
        let evidence = observations.request().evidence(dir.path(), PATH);
        assert_eq!(evidence.provenance, Provenance::Unknown);
        assert!(evidence.reason.unwrap().contains("modified after the index"));
        assert!(!evidence.provenance.known_stale());
    }

    #[test]
    fn matching_compiler_input_verifies_and_mismatching_input_is_stale() {
        let dir = workspace();
        let current = sha("class PaymentService {}");
        let verified = observed(dir.path(), 1).with_compiler_inputs(
            [(PATH.to_owned(), CompilerInput::Hash(current))].into_iter().collect(),
        );
        // Even though the file is newer than the shard, the compiler's own
        // record settles it.
        assert_eq!(
            verified.request().evidence(dir.path(), PATH).provenance,
            Provenance::CompilerInputVerified
        );
        let mismatched = observed(dir.path(), u64::MAX).with_compiler_inputs(
            [(PATH.to_owned(), CompilerInput::Hash(sha("class PaymentService { int old; }")))]
                .into_iter()
                .collect(),
        );
        let evidence = mismatched.request().evidence(dir.path(), PATH);
        // The observation equals the file, so a pure observation would call
        // this unchanged. The compiler record is what exposes the edit.
        assert_eq!(evidence.observation_hash, evidence.current_hash);
        assert_eq!(evidence.provenance, Provenance::CompilerInputMismatch);
        assert!(mismatched.request().stale(dir.path(), PATH));
    }

    #[test]
    fn conflicting_compiler_records_are_not_trusted() {
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX).with_compiler_inputs(
            [(PATH.to_owned(), CompilerInput::Conflict)].into_iter().collect(),
        );
        let evidence = observations.request().evidence(dir.path(), PATH);
        assert_eq!(evidence.provenance, Provenance::Unknown);
        assert!(evidence.reason.unwrap().contains("conflicting"));
    }

    #[test]
    fn deleted_and_unknown_files_are_distinguished() {
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX);
        std::fs::remove_file(dir.path().join(PATH)).unwrap();
        assert_eq!(
            observations.request().evidence(dir.path(), PATH).provenance,
            Provenance::Missing
        );
        assert!(observations.request().stale(dir.path(), PATH));
        assert_eq!(
            observations.request().evidence(dir.path(), "src/Other.java").provenance,
            Provenance::Unknown
        );
        assert!(!observations.request().stale(dir.path(), "src/Other.java"));
        assert_eq!(
            Observations::pending().request().evidence(dir.path(), PATH).provenance,
            Provenance::Checking
        );
    }

    #[test]
    fn a_request_reads_each_file_once_and_never_reuses_a_digest_across_requests() {
        let dir = workspace();
        let observations = observed(dir.path(), u64::MAX);
        let request = observations.request();
        assert!(!request.stale(dir.path(), PATH));
        // An edit mid-request is not observed: the request has one view.
        std::fs::write(dir.path().join(PATH), "class PaymentService { int x; }").unwrap();
        assert!(!request.stale(dir.path(), PATH));
        assert_eq!(request.request_summary().unchanged_since_observation, 1);
        // Overlapping daemon requests see independent content and summaries.
        let other = observations.request();
        assert!(other.stale(dir.path(), PATH));
        assert_eq!(other.request_summary().changed_since_observation, 1);
        assert!(!request.stale(dir.path(), PATH));
        assert_eq!(request.request_summary().changed_since_observation, 0);
        std::fs::write(dir.path().join(PATH), "class PaymentService {}").unwrap();
        assert!(!observations.request().stale(dir.path(), PATH));
    }

    #[test]
    fn the_baseline_is_persisted_per_shard_generation() {
        let dir = workspace();
        let first = observed(dir.path(), u64::MAX);
        std::fs::write(dir.path().join(PATH), "class PaymentService { int x; }").unwrap();
        // Same shards: the persisted baseline is kept, so the edit is seen.
        let second = observed(dir.path(), u64::MAX);
        assert_eq!(first.generation(), second.generation());
        assert!(second.request().stale(dir.path(), PATH));
        // A rebuilt shard set is a new generation and a new baseline.
        let third = observed(dir.path(), u64::MAX - 1);
        assert_ne!(first.generation(), third.generation());
        assert!(!third.request().stale(dir.path(), PATH));
    }
}
