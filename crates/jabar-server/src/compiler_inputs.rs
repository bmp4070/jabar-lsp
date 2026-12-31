//! Compiler input manifests: the compiler's own record of the bytes it read.
//!
//! The indexer runs inside the build, so it is the only place that can say
//! which version of a source file a shard describes. Each shard may be
//! accompanied by a sidecar named `<shard>-inputs.json`:
//!
//! ```json
//! {
//!   "schemaVersion": 1,
//!   "shardIdentity": { "algorithm": "sha256", "digest": "<hex of the shard bytes>" },
//!   "target": "//payments:service",
//!   "configurationId": "...",
//!   "indexer": "scip-java",
//!   "documents": [
//!     { "path": "src/PaymentService.java", "algorithm": "sha256",
//!       "compilerInputDigest": "<hex>", "origin": "compiler_action_input" }
//!   ]
//! }
//! ```
//!
//! A manifest is trusted only when it names the exact shard it sits beside, so
//! a shard rebuilt without its manifest cannot inherit an older one. Anything
//! that fails validation is dropped whole; a partial manifest would silently
//! turn "not covered" into "covered". Manifests hold digests and paths only.
use crate::freshness::CompilerInput;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
};
use symbol_index::ShardMetadata;

pub const SIDECAR_SUFFIX: &str = "-inputs.json";
const SCHEMA_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;
const ORIGIN: &str = "compiler_action_input";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    shard_identity: Digest256,
    #[serde(default)]
    target: String,
    #[serde(default)]
    configuration_id: String,
    #[serde(default)]
    indexer: String,
    documents: Vec<Document>,
}

#[derive(Deserialize)]
struct Digest256 {
    algorithm: String,
    digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    path: String,
    algorithm: String,
    compiler_input_digest: String,
    origin: String,
}

/// A validated manifest, bound to one shard.
#[derive(Debug, Eq, PartialEq)]
pub struct ShardInputs {
    pub target: String,
    pub configuration_id: String,
    pub indexer: String,
    pub documents: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Rejection {
    Unreadable,
    TooLarge,
    Malformed,
    UnsupportedSchema(u32),
    UnsupportedAlgorithm,
    BadDigest,
    ShardMismatch,
    UnknownOrigin,
    UnsafePath,
    ConflictingDocument,
    /// The shard on disk is no longer the one the index was loaded from.
    ShardChanged,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str("unreadable"),
            Self::TooLarge => f.write_str("too large"),
            Self::Malformed => f.write_str("malformed"),
            Self::UnsupportedSchema(v) => write!(f, "unsupported schema version {v}"),
            Self::UnsupportedAlgorithm => f.write_str("unsupported digest algorithm"),
            Self::BadDigest => f.write_str("invalid digest"),
            Self::ShardMismatch => f.write_str("does not describe the adjacent shard"),
            Self::UnknownOrigin => f.write_str("digest is not from a compiler action input"),
            Self::UnsafePath => f.write_str("unsafe document path"),
            Self::ConflictingDocument => f.write_str("document listed with different digests"),
            Self::ShardChanged => f.write_str("shard changed after the index was loaded"),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_digest(text: &str) -> Result<Vec<u8>, Rejection> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(Rejection::BadDigest);
    }
    Ok((0..32).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap()).collect())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buffer[..n]);
    }
}

pub fn sidecar_of(shard: &Path) -> PathBuf {
    let mut name = shard.as_os_str().to_owned();
    name.push(SIDECAR_SUFFIX);
    PathBuf::from(name)
}

/// Reads and validates the manifest beside `shard`. `Ok(None)` means there is
/// none, which is the normal state for shards not produced by Jabar's aspect.
pub fn read_for_shard(shard: &Path) -> Result<Option<ShardInputs>, Rejection> {
    let sidecar = sidecar_of(shard);
    let meta = match std::fs::metadata(&sidecar) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Rejection::Unreadable),
    };
    if !meta.is_file() {
        return Err(Rejection::Unreadable);
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(Rejection::TooLarge);
    }
    let bytes = std::fs::read(&sidecar).map_err(|_| Rejection::Unreadable)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| Rejection::Malformed)?;
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(Rejection::UnsupportedSchema(manifest.schema_version));
    }
    if manifest.shard_identity.algorithm != "sha256" {
        return Err(Rejection::UnsupportedAlgorithm);
    }
    parse_digest(&manifest.shard_identity.digest)?;
    let actual = sha256_file(shard).map_err(|_| Rejection::Unreadable)?;
    if actual != manifest.shard_identity.digest {
        return Err(Rejection::ShardMismatch);
    }
    let mut documents: HashMap<String, Vec<u8>> = HashMap::new();
    for document in manifest.documents {
        if document.algorithm != "sha256" {
            return Err(Rejection::UnsupportedAlgorithm);
        }
        if document.origin != ORIGIN {
            return Err(Rejection::UnknownOrigin);
        }
        if document.path.contains('\\') || !paths::workspace::relative(Path::new(&document.path)) {
            return Err(Rejection::UnsafePath);
        }
        let digest = parse_digest(&document.compiler_input_digest)?;
        if documents.insert(document.path, digest.clone()).is_some_and(|prior| prior != digest) {
            return Err(Rejection::ConflictingDocument);
        }
    }
    let mut documents: Vec<_> = documents.into_iter().collect();
    documents.sort();
    Ok(Some(ShardInputs {
        target: manifest.target,
        configuration_id: manifest.configuration_id,
        indexer: manifest.indexer,
        documents,
    }))
}

/// The (length, modification time) identity `ShardMetadata` records at load.
pub(crate) fn identity_of(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let nanos = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), u64::try_from(nanos).ok()?))
}

/// Reads the manifest beside `path`, but only on behalf of the shard the index
/// was loaded from. A manifest that matches the bytes on disk now is not
/// enough: if the shard was rebuilt after it was loaded, the occurrences being
/// served are the old ones and the new manifest describes different input.
/// The identity is checked before and after the shard is hashed. The identity
/// is (length, mtime) only: no shard digest is computed at load, so a rewrite
/// that keeps both unchanged is a residual risk.
pub fn read_bound(path: &Path, loaded: &ShardMetadata) -> Result<Option<ShardInputs>, Rejection> {
    // A broken symlink is not "no manifest": it is a manifest we cannot read.
    match std::fs::symlink_metadata(sidecar_of(path)) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Rejection::Unreadable),
    }
    let expected = (loaded.len, loaded.modified_ns);
    if identity_of(path) != Some(expected) {
        return Err(Rejection::ShardChanged);
    }
    let inputs = read_for_shard(path)?;
    if identity_of(path) != Some(expected) {
        return Err(Rejection::ShardChanged);
    }
    Ok(inputs)
}

/// Fingerprint of every sidecar beside the shards (presence, length, mtime), so
/// a scan result is never reused after a manifest appears, vanishes or changes.
pub fn sidecar_fingerprint(dir: &Path, shards: &[ShardMetadata]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for shard in shards {
        hasher.update(shard.path.as_os_str().as_encoded_bytes());
        match identity_of(&sidecar_of(&dir.join(&shard.path))) {
            Some((len, ns)) => {
                hasher.update([1]);
                hasher.update(len.to_le_bytes());
                hasher.update(ns.to_le_bytes());
            }
            None => hasher.update([0]),
        }
    }
    hasher.finalize().into()
}

/// The merged compiler record for a shard set.
#[derive(Default, Debug)]
pub struct Collected {
    pub inputs: HashMap<String, CompilerInput>,
    pub accepted: usize,
    pub rejected: Vec<(PathBuf, Rejection)>,
}

impl Collected {
    pub fn merge(&mut self, inputs: ShardInputs) {
        self.accepted += 1;
        for (path, digest) in inputs.documents {
            match self.inputs.get(&path) {
                Some(CompilerInput::Hash(existing)) if *existing != digest => {
                    self.inputs.insert(path, CompilerInput::Conflict);
                }
                Some(_) => {}
                None => {
                    self.inputs.insert(path, CompilerInput::Hash(digest));
                }
            }
        }
    }
}

/// Reads every sidecar beside the given shards. Order does not matter: a
/// conflict between two shards is reported the same whichever is read first.
pub fn collect(dir: &Path, shards: &[ShardMetadata]) -> Collected {
    let mut collected = Collected::default();
    for shard in shards {
        match read_bound(&dir.join(&shard.path), shard) {
            Ok(Some(inputs)) => collected.merge(inputs),
            Ok(None) => {}
            Err(reason) => collected.rejected.push((shard.path.clone(), reason)),
        }
    }
    collected
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn digest(text: &str) -> String {
        hex(&Sha256::digest(text.as_bytes()))
    }

    fn shard_in(dir: &Path, name: &str, bytes: &str) -> ShardMetadata {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let (len, modified_ns) = identity_of(&path).unwrap();
        ShardMetadata { path, len, modified_ns }
    }

    fn manifest(shard_bytes: &str, documents: Value) -> Value {
        json!({
            "schemaVersion": 1,
            "shardIdentity": { "algorithm": "sha256", "digest": digest(shard_bytes) },
            "target": "//payments:service",
            "configurationId": "cfg-1",
            "indexer": "scip-java",
            "documents": documents,
        })
    }

    fn document(path: &str, source: &str) -> Value {
        json!({
            "path": path,
            "algorithm": "sha256",
            "compilerInputDigest": digest(source),
            "origin": "compiler_action_input",
        })
    }

    fn write_manifest(shard: &ShardMetadata, value: &Value) {
        std::fs::write(sidecar_of(&shard.path), serde_json::to_vec(value).unwrap()).unwrap();
    }

    #[test]
    fn a_valid_manifest_bound_to_its_shard_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        write_manifest(
            &shard,
            &manifest("shard-a", json!([document("src/PaymentService.java", "class A {}")])),
        );
        let inputs = read_for_shard(&shard.path).unwrap().unwrap();
        assert_eq!(inputs.target, "//payments:service");
        assert_eq!(inputs.documents.len(), 1);
        assert_eq!(inputs.documents[0].0, "src/PaymentService.java");
    }

    #[test]
    fn a_shard_without_a_manifest_is_simply_unfingerprinted() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        assert_eq!(read_for_shard(&shard.path), Ok(None));
        assert!(collect(Path::new(""), &[shard]).inputs.is_empty());
    }

    #[test]
    fn a_manifest_does_not_survive_a_rebuilt_shard() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        write_manifest(&shard, &manifest("shard-a", json!([document("src/A.java", "x")])));
        // The shard is rebuilt (different bytes) but the old sidecar is left.
        std::fs::write(&shard.path, "shard-a-rebuilt").unwrap();
        assert_eq!(read_for_shard(&shard.path), Err(Rejection::ShardMismatch));
        let collected = collect(Path::new(""), &[shard]);
        assert!(collected.inputs.is_empty());
        assert_eq!(collected.rejected.len(), 1);
    }

    #[test]
    fn invalid_manifests_are_rejected_whole() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        let good = document("src/A.java", "x");
        let cases: Vec<(Value, Rejection)> = vec![
            (
                {
                    let mut m = manifest("shard-a", json!([good.clone()]));
                    m["schemaVersion"] = json!(2);
                    m
                },
                Rejection::UnsupportedSchema(2),
            ),
            (
                {
                    let mut m = manifest("shard-a", json!([good.clone()]));
                    m["shardIdentity"]["algorithm"] = json!("md5");
                    m
                },
                Rejection::UnsupportedAlgorithm,
            ),
            (
                {
                    let mut doc = good.clone();
                    doc["compilerInputDigest"] = json!("not-hex");
                    manifest("shard-a", json!([doc]))
                },
                Rejection::BadDigest,
            ),
            (
                {
                    let mut doc = good.clone();
                    doc["origin"] = json!("workspace_scan");
                    manifest("shard-a", json!([doc]))
                },
                Rejection::UnknownOrigin,
            ),
            (
                manifest("shard-a", json!([document("../outside/A.java", "x")])),
                Rejection::UnsafePath,
            ),
            (manifest("shard-a", json!([document("/abs/A.java", "x")])), Rejection::UnsafePath),
            (
                manifest(
                    "shard-a",
                    json!([document("src/A.java", "one"), document("src/A.java", "two")]),
                ),
                Rejection::ConflictingDocument,
            ),
            (manifest("another-shard", json!([good.clone()])), Rejection::ShardMismatch),
        ];
        for (value, expected) in cases {
            write_manifest(&shard, &value);
            assert_eq!(read_for_shard(&shard.path), Err(expected));
        }
        std::fs::write(sidecar_of(&shard.path), b"{not json").unwrap();
        assert_eq!(read_for_shard(&shard.path), Err(Rejection::Malformed));
    }

    #[test]
    fn shards_that_disagree_about_a_file_are_marked_conflicting_in_any_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = shard_in(dir.path(), "a.scip", "shard-a");
        let b = shard_in(dir.path(), "b.scip", "shard-b");
        let c = shard_in(dir.path(), "c.scip", "shard-c");
        write_manifest(
            &a,
            &manifest(
                "shard-a",
                json!([document("src/A.java", "v1"), document("src/B.java", "b")]),
            ),
        );
        write_manifest(&b, &manifest("shard-b", json!([document("src/A.java", "v2")])));
        write_manifest(&c, &manifest("shard-c", json!([document("src/B.java", "b")])));
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let shards = [a.clone(), b.clone(), c.clone()];
            let ordered: Vec<_> = order.iter().map(|&i| shards[i].clone()).collect();
            let collected = collect(Path::new(""), &ordered);
            assert_eq!(collected.accepted, 3);
            assert_eq!(collected.inputs["src/A.java"], CompilerInput::Conflict);
            // Agreement between shards is not a conflict.
            assert_eq!(collected.inputs["src/B.java"], CompilerInput::Hash(digest_bytes("b")));
        }
    }

    fn digest_bytes(text: &str) -> Vec<u8> {
        Sha256::digest(text.as_bytes()).to_vec()
    }

    #[test]
    fn manifests_carry_digests_not_source_text() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        let secret = "class SecretBody { /* never stored */ }";
        write_manifest(&shard, &manifest("shard-a", json!([document("src/A.java", secret)])));
        let stored = std::fs::read_to_string(sidecar_of(&shard.path)).unwrap();
        assert!(!stored.contains("SecretBody"));
    }

    #[test]
    fn a_manifest_for_a_shard_rebuilt_after_it_was_loaded_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = shard_in(dir.path(), "a.scip", "shard-a");
        // The build rewrites the shard and publishes a manifest that is valid
        // for the new bytes. The index in memory was decoded from the old ones.
        std::fs::write(&loaded.path, "shard-a-rebuilt-with-new-occurrences").unwrap();
        write_manifest(
            &loaded,
            &manifest("shard-a-rebuilt-with-new-occurrences", json!([document("src/A.java", "x")])),
        );
        assert!(read_for_shard(&loaded.path).unwrap().is_some(), "valid for the bytes on disk");
        let collected = collect(Path::new(""), std::slice::from_ref(&loaded));
        assert!(collected.inputs.is_empty());
        assert_eq!(collected.accepted, 0);
        assert_eq!(collected.rejected[0].1, Rejection::ShardChanged);
        // A loader that decoded the rebuilt shard gets the manifest.
        let current = ShardMetadata {
            path: loaded.path.clone(),
            len: identity_of(&loaded.path).unwrap().0,
            modified_ns: identity_of(&loaded.path).unwrap().1,
        };
        assert_eq!(collect(Path::new(""), &[current]).accepted, 1);
    }

    #[test]
    fn the_sidecar_fingerprint_changes_when_a_manifest_appears_or_changes() {
        let dir = tempfile::tempdir().unwrap();
        let shard = shard_in(dir.path(), "a.scip", "shard-a");
        let relative = ShardMetadata { path: "a.scip".into(), ..shard.clone() };
        let none = sidecar_fingerprint(dir.path(), std::slice::from_ref(&relative));
        write_manifest(&shard, &manifest("shard-a", json!([document("src/A.java", "x")])));
        let one = sidecar_fingerprint(dir.path(), std::slice::from_ref(&relative));
        assert_ne!(none, one);
        std::fs::write(sidecar_of(&shard.path), b"{}").unwrap();
        assert_ne!(one, sidecar_fingerprint(dir.path(), &[relative]));
    }

    /// The generated indexing script, extracted from the aspect and executed
    /// with a stand-in for scip-java. The Starlark around it is not run, but
    /// everything that decides what the manifest says is.
    fn run_aspect_script(mutate_during_index: bool) -> (serde_json::Value, String) {
        let aspect = include_str!("../../build-model/aspects/scip_java.bzl");
        let begin = "# BEGIN INDEX SCRIPT\n_INDEX_SCRIPT = r\"\"\"";
        let start = aspect.find(begin).expect("script start") + begin.len();
        let end = aspect[start..].find("\"\"\"\n# END INDEX SCRIPT").expect("script end") + start;
        let script = &aspect[start..end];

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/Stable.java"), "class Stable {}").unwrap();
        std::fs::write(root.join("src/Edited.java"), "class Edited {}").unwrap();
        std::fs::write(root.join("index.sh"), script).unwrap();
        std::fs::write(root.join("sources.txt"), "src/Stable.java\nsrc/Edited.java\n").unwrap();
        let edit = if mutate_during_index {
            "echo 'class Edited { int saved; }' > src/Edited.java"
        } else {
            ":"
        };
        // A fake scip-java: writes the shard named by --output.
        std::fs::write(
            root.join("fake-scip-java"),
            format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=\"$2\"; shift; done\n{edit}\nprintf 'shard-bytes' > \"$out\"\n"
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("fake-scip-java"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let status = std::process::Command::new("sh")
            .current_dir(root)
            .args([
                "index.sh",
                "./fake-scip-java",
                "targetroot",
                "config.json",
                "out.scip",
                "out.scip-inputs.json",
                "sources.txt",
                "\"//payments:service\"",
                "\"cfg\"",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let manifest = std::fs::read_to_string(root.join("out.scip-inputs.json")).unwrap();
        (serde_json::from_str(&manifest).unwrap(), manifest)
    }

    #[test]
    fn the_indexing_script_records_inputs_the_compiler_could_have_read() {
        let (value, _) = run_aspect_script(false);
        assert_eq!(value["schemaVersion"], 1);
        assert_eq!(value["shardIdentity"]["digest"], digest("shard-bytes"));
        let docs = value["documents"].as_array().unwrap();
        let paths: Vec<_> = docs.iter().map(|d| d["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["src/Stable.java", "src/Edited.java"]);
        assert_eq!(docs[0]["compilerInputDigest"], digest("class Stable {}"));
        assert_eq!(docs[0]["origin"], ORIGIN);
    }

    #[test]
    fn a_source_saved_while_the_compiler_ran_is_left_out_of_the_manifest() {
        let (value, text) = run_aspect_script(true);
        let paths: Vec<_> = value["documents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["src/Stable.java"], "{text}");
    }

    /// Pins the contract the two sides share: file name, schema version,
    /// digest algorithm, origin.
    #[test]
    fn the_aspect_source_names_the_fields_the_reader_requires() {
        let aspect = include_str!("../../build-model/aspects/scip_java.bzl");
        assert!(aspect.contains(&format!(".scip{SIDECAR_SUFFIX}")));
        assert!(aspect.contains(&format!("\"schemaVersion\":{SCHEMA_VERSION}")));
        assert!(aspect.contains(&format!("\"origin\":\"{ORIGIN}\"")));
        for field in ["shardIdentity", "algorithm", "compilerInputDigest", "configurationId"] {
            assert!(aspect.contains(field), "{field}");
        }
    }
}
