use protobuf::Message;
use scip::types::{Index, Occurrence, SymbolRole};
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader, BufWriter, Write},
    time::Instant,
};
use symbol_index::SymbolIndex;

fn range(o: &Occurrence) -> Option<[u32; 4]> {
    let v = if o.has_single_line_range() {
        let r = o.single_line_range();
        vec![r.line, r.start_character, r.end_character]
    } else if o.has_multi_line_range() {
        let r = o.multi_line_range();
        vec![r.start_line, r.start_character, r.end_line, r.end_character]
    } else {
        o.range.clone()
    };
    match v.as_slice() {
        [l, s, e] => Some([*l as u32, *s as u32, *l as u32, *e as u32]),
        [sl, sc, el, ec] => Some([*sl as u32, *sc as u32, *el as u32, *ec as u32]),
        _ => None,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() == 4 && a[1] == "baseline" {
        let start = Instant::now();
        let baseline = SymbolIndex::read_snapshot(BufReader::new(File::open(&a[2])?))?;
        let loaded = start.elapsed();
        let mut n = 0;
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            if let Some(s) = baseline.symbol_at(
                q[0].as_str().unwrap(),
                q[1].as_u64().unwrap() as u32,
                q[2].as_u64().unwrap() as u32,
            ) {
                std::hint::black_box(baseline.definition_sites(s));
            }
            n += 1;
        }
        if n == 0 {
            return Err("empty validation set".into());
        }
        println!(
            "{}",
            json!({"snapshot_load_seconds":loaded.as_secs_f64(),"queries":n,"total_seconds":start.elapsed().as_secs_f64()})
        );
        return Ok(());
    }
    if a.len() != 4 {
        return Err("usage: exporter SHARDS.json ROWS.jsonl QUERIES.jsonl".into());
    }
    let paths: Vec<String> = serde_json::from_reader(File::open(&a[1])?)?;
    let mut rows = BufWriter::new(File::create(&a[2])?);
    let mut queries = BufWriter::new(File::create(&a[3])?);
    let started = Instant::now();
    let mut seen = 0u64;
    let mut selected = 0u64;
    let sample_stride = env::var("JABAR_SAMPLE_STRIDE")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(1_000);
    let sample_limit =
        env::var("JABAR_SAMPLE_LIMIT").ok().map(|s| s.parse::<u64>()).transpose()?.unwrap_or(3_000);
    if sample_stride == 0 {
        return Err("JABAR_SAMPLE_STRIDE must be positive".into());
    }
    let mut bytes = 0u64;
    let mut baseline = SymbolIndex::default();
    for path in &paths {
        let data = std::fs::read(path)?;
        bytes += data.len() as u64;
        if !baseline.add_shard(&data, path) {
            return Err(format!("failed: {path}").into());
        }
        let index = Index::parse_from_bytes(&data)?;
        for doc in index.documents {
            let encoding = match doc.position_encoding.enum_value_or_default() {
                scip::types::PositionEncoding::UTF8CodeUnitOffsetFromLineStart => "utf8",
                scip::types::PositionEncoding::UTF32CodeUnitOffsetFromLineStart => "utf32",
                _ => "utf16",
            };
            for occ in doc.occurrences {
                let Some(r) = range(&occ) else { continue };
                if occ.symbol.is_empty() || occ.symbol.starts_with("local ") {
                    continue;
                }
                seen += 1;
                let definition = occ.symbol_roles & SymbolRole::Definition as i32 != 0;
                serde_json::to_writer(
                    &mut rows,
                    &json!([doc.relative_path, r, occ.symbol, definition, encoding]),
                )?;
                writeln!(rows)?;
                if seen.is_multiple_of(sample_stride)
                    && selected < sample_limit
                    && (r[0] < r[2] || r[1] < r[3])
                {
                    serde_json::to_writer(&mut queries, &json!([doc.relative_path, r[0], r[1]]))?;
                    writeln!(queries)?;
                    selected += 1;
                }
            }
        }
    }
    // Keep workspace-specific paths and coordinates in the local fixture.
    if let Some(file) = env::var_os("JABAR_CROSS_QUERY") {
        let query: (String, u32, u32) = serde_json::from_reader(File::open(file)?)?;
        let symbol = baseline
            .symbol_at(&query.0, query.1, query.2)
            .ok_or("cross-shard query does not resolve to a symbol")?;
        if !baseline.definition_sites(symbol).iter().any(|site| site.path != query.0) {
            return Err("cross-shard query needs a definition in another file".into());
        }
        serde_json::to_writer(&mut queries, &query)?;
        writeln!(queries)?;
        selected += 1;
    }
    rows.flush()?;
    queries.flush()?;
    let index_time = started.elapsed().as_secs_f64();
    let snapshot = format!("{}.snapshot", a[3]);
    let mut writer = BufWriter::new(File::create(&snapshot)?);
    baseline.write_snapshot(&mut writer)?;
    writer.flush()?;
    let mut answers = BufWriter::new(File::create(format!("{}.expected", a[3]))?);
    for line in BufReader::new(File::open(&a[3])?).lines() {
        let q: Value = serde_json::from_str(&line?)?;
        let path = q[0].as_str().unwrap();
        let l = q[1].as_u64().unwrap() as u32;
        let c = q[2].as_u64().unwrap() as u32;
        let answer = baseline.symbol_at(path, l, c).map(|s| {
            let sites: Vec<_> = baseline
                .definition_sites(s)
                .iter()
                .map(|d| {
                    json!([
                        d.path,
                        d.range.start_line,
                        d.range.start_col,
                        d.range.end_line,
                        d.range.end_col,
                        format!("{:?}", d.encoding).to_lowercase()
                    ])
                })
                .collect();
            json!([s, sites])
        });
        serde_json::to_writer(&mut answers, &answer)?;
        writeln!(answers)?;
    }
    answers.flush()?;
    eprintln!(
        "{}",
        json!({"shards":paths.len(),"bytes":bytes,"occurrences":seen,"queries":selected,"export_and_baseline_seconds":index_time,"definitions":baseline.definition_count(),"snapshot":snapshot})
    );
    Ok(())
}
