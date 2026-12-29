//! First observation is a change detector, never proof of compiler provenance.
use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path};
use symbol_index::ShardMetadata;

#[derive(Default)]
pub struct Observations {
    hashes: HashMap<String, Vec<u8>>,
}

pub(crate) fn digest(root: &Path, path: &str) -> Option<Vec<u8>> {
    let bytes = paths::workspace::read(root, path, paths::workspace::MAX_SOURCE_BYTES).ok()?;
    Some(Sha256::digest(bytes).to_vec())
}

impl Observations {
    pub fn load(
        root: &Path,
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
        let generation = Sha256::digest(serde_json::to_vec(shards)?);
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
        tx.commit()?;
        Ok(Self { hashes })
    }

    pub fn stale(&self, root: &Path, path: &str) -> bool {
        self.hashes.get(path).is_some_and(|hash| digest(root, path).as_ref() != Some(hash))
    }

    pub fn contains(&self, path: &str) -> bool {
        self.hashes.contains_key(path)
    }
}
