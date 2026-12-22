//! Validate the reusable definition backend against a saved SymbolIndex.
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    time::Instant,
};
use symbol_index::{
    PositionEncoding, SymbolIndex,
    disk::{DiskDefinitionIndex, PIECES, piece_path},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() == 5 && a[1] == "query" {
        let start = Instant::now();
        let index = DiskDefinitionIndex::open(Path::new(&a[2]))?;
        let opened = start.elapsed();
        let mut expected = BufReader::new(File::open(&a[4])?).lines();
        let mut count = 0usize;
        let mut first = None;
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            let want: Value = serde_json::from_str(&expected.next().ok_or("missing expected")??)?;
            let symbol = index.symbol_at(
                q[0].as_str().ok_or("bad path")?,
                q[1].as_u64().ok_or("bad line")? as u32,
                q[2].as_u64().ok_or("bad column")? as u32,
            )?;
            let actual = if let Some(symbol) = symbol {
                let sites: Vec<_> = index
                    .definition_sites(&symbol)?
                    .iter()
                    .map(|d| {
                        let r = d.range;
                        let encoding = match d.encoding {
                            PositionEncoding::Utf8 => "utf8",
                            PositionEncoding::Utf16 => "utf16",
                            PositionEncoding::Utf32 => "utf32",
                        };
                        json!([d.path, r.start_line, r.start_col, r.end_line, r.end_col, encoding])
                    })
                    .collect();
                json!([symbol, sites])
            } else {
                Value::Null
            };
            if actual != want {
                return Err(format!("mismatch for {q}").into());
            }
            count += 1;
            if first.is_none() {
                first = Some(start.elapsed().as_secs_f64());
            }
        }
        if expected.next().is_some() {
            return Err("extra expected rows".into());
        }
        if count == 0 {
            return Err("empty validation set".into());
        }
        println!(
            "{}",
            json!({"open_seconds":opened.as_secs_f64(),"first_query_seconds":first,"queries":count,"matched":count,"total_seconds":start.elapsed().as_secs_f64()})
        );
        return Ok(());
    }
    if a.len() != 4 {
        return Err("usage: backend_check SNAPSHOT DATABASE QUERIES".into());
    }
    let started = Instant::now();
    let index = SymbolIndex::read_snapshot(BufReader::new(File::open(&a[1])?))?;
    let loaded = started.elapsed();
    DiskDefinitionIndex::create_new(Path::new(&a[2]), &index, || true)?;
    let built = started.elapsed();
    let disk = DiskDefinitionIndex::open(Path::new(&a[2]))?;
    let mut count = 0usize;
    let mut resolved = 0usize;
    for line in BufReader::new(File::open(&a[3])?).lines() {
        let q: Value = serde_json::from_str(&line?)?;
        let (path, line, col) = (
            q[0].as_str().ok_or("bad path")?,
            q[1].as_u64().ok_or("bad line")? as u32,
            q[2].as_u64().ok_or("bad column")? as u32,
        );
        let expected = index.symbol_at(path, line, col);
        let actual = disk.symbol_at(path, line, col)?;
        if actual.as_deref() != expected {
            return Err(format!("symbol mismatch: {q}").into());
        }
        if let Some(symbol) = expected {
            let baseline = index.definition_sites(symbol);
            let sites = disk.definition_sites(symbol)?;
            if baseline.len() != sites.len()
                || baseline.iter().zip(&sites).any(|(a, b)| {
                    a.path != b.path || a.range != b.range || a.encoding != b.encoding
                })
            {
                return Err(format!("definition mismatch: {q}").into());
            }
            if !sites.is_empty() {
                resolved += 1;
            }
        }
        count += 1;
    }
    if count == 0 {
        return Err("empty validation set".into());
    }
    let mut database_bytes = 0;
    for part in 0..PIECES {
        database_bytes += std::fs::metadata(piece_path(Path::new(&a[2]), part))?.len();
    }
    println!(
        "{}",
        json!({"snapshot_load_seconds":loaded.as_secs_f64(),"disk_build_seconds":(built-loaded).as_secs_f64(),"queries":count,"resolved":resolved,"total_seconds":started.elapsed().as_secs_f64(),"database_bytes":database_bytes})
    );
    Ok(())
}
