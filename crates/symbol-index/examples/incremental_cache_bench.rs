//! Compare an initial definition-cache build and a synthetic added-shard update.
//! Usage: incremental_cache_bench SNAPSHOT OUTPUT_DIR QUERIES_JSONL [--cache-header]
//! A cache-header input skips the 12-byte JABARIDX header; this benchmark does
//! not validate the original snapshot manifest or checksum.
use protobuf::Message as _;
use scip::types::{Document, Index, Occurrence, SymbolRole};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Instant,
};
use symbol_index::{
    SymbolIndex,
    disk::{DiskDefinitionIndex, PIECES},
};

fn check(
    index: &SymbolIndex,
    disk: &DiskDefinitionIndex,
    queries: &[Value],
) -> Result<(), Box<dyn std::error::Error>> {
    for query in queries {
        let path = query[0].as_str().ok_or("invalid query path")?;
        let line = u32::try_from(query[1].as_u64().ok_or("invalid query line")?)?;
        let col = u32::try_from(query[2].as_u64().ok_or("invalid query column")?)?;
        let expected = index.symbol_at(path, line, col);
        let actual = disk.symbol_at(path, line, col)?;
        if expected != actual.as_deref() {
            return Err(format!("symbol mismatch: {query}").into());
        }
        if let Some(symbol) = expected {
            let expected = index.definition_sites(symbol);
            let actual = disk.definition_sites(symbol)?;
            if expected.len() != actual.len()
                || expected.iter().zip(&actual).any(|(a, b)| {
                    a.path != b.path || a.range != b.range || a.encoding != b.encoding
                })
            {
                return Err(format!("definition mismatch: {query}").into());
            }
        }
    }
    Ok(())
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(args.len() == 4 || (args.len() == 5 && args[4] == "--cache-header")) {
        return Err(
            "usage: incremental_cache_bench SNAPSHOT OUTPUT_DIR QUERIES_JSONL [--cache-header]"
                .into(),
        );
    }
    let output = Path::new(&args[2]);
    std::fs::create_dir(output)?;
    let started = Instant::now();
    let mut input = BufReader::new(File::open(&args[1])?);
    if args.len() == 5 {
        let mut header = [0; 12];
        input.read_exact(&mut header)?;
        if &header[..8] != b"JABARIDX" {
            return Err("invalid snapshot header".into());
        }
    }
    let mut index = SymbolIndex::read_snapshot(input)?;
    let loaded = started.elapsed();
    let old_path = output.join("old");
    let old = DiskDefinitionIndex::create_with_reuse(&old_path, &index, None, || true)?;
    let built = started.elapsed();
    let old_db = DiskDefinitionIndex::open(&old_path)?;
    let queries: Vec<Value> = BufReader::new(File::open(&args[3])?)
        .lines()
        .map(|line| {
            let line = line?;
            serde_json::from_str(&line).map_err(std::io::Error::other)
        })
        .collect::<Result<_, _>>()?;
    check(&index, &old_db, &queries)?;
    let mut occ = Occurrence::new();
    occ.symbol = "semanticdb maven . . incremental/New#".into();
    occ.range = vec![0, 0, 3];
    occ.symbol_roles = SymbolRole::Definition as i32;
    let mut doc = Document::new();
    doc.relative_path = "incremental/New.java".into();
    doc.occurrences.push(occ);
    let mut shard = Index::new();
    shard.documents.push(doc);
    if !index.add_shard(&shard.write_to_bytes()?, "synthetic-added-shard") {
        return Err("shard rejected".into());
    }
    let updating = Instant::now();
    let new_path = output.join("new");
    let new =
        DiskDefinitionIndex::create_with_reuse(&new_path, &index, Some((&old_path, &old)), || {
            true
        })?;
    let update = updating.elapsed();
    let new_db = DiskDefinitionIndex::open(&new_path)?;
    if new_db.symbol_at("incremental/New.java", 0, 1)?.as_deref()
        != Some("semanticdb maven . . incremental/New#")
        || new_db.definition_sites("semanticdb maven . . incremental/New#")?.len() != 1
        || !old_db.definition_sites("semanticdb maven . . incremental/New#")?.is_empty()
    {
        return Err("generation mismatch".into());
    }
    check(&index, &new_db, &queries)?;
    let reused = old.iter().zip(&new).filter(|(a, b)| a.input_checksum == b.input_checksum).count();
    let new_piece_bytes: u64 = old
        .iter()
        .zip(&new)
        .filter(|(a, b)| a.input_checksum != b.input_checksum)
        .map(|(_, b)| b.bytes)
        .sum();
    println!(
        "{}",
        json!({"load_seconds":loaded.as_secs_f64(),"first_build_seconds":(built-loaded).as_secs_f64(),"update_seconds":update.as_secs_f64(),"pieces":PIECES,"reused":reused,"new_piece_bytes":new_piece_bytes,"old_logical_bytes":old.iter().map(|p|p.bytes).sum::<u64>(),"new_logical_bytes":new.iter().map(|p|p.bytes).sum::<u64>(),"parity_queries_before_and_after":queries.len()})
    );
    Ok(())
}
