//! Disposable LMDB benchmark; not a production index.
use heed::{CommitOrAbort, Database, EnvOpenOptions, RoTxn, types::Bytes};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::{BufRead, BufReader},
    time::Instant,
};

fn prefix(kind: u8, s: &str) -> Vec<u8> {
    let mut key = vec![kind];
    key.extend_from_slice(s.as_bytes());
    key.push(0);
    key
}
fn u32_at(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn lookup(
    db: &Database<Bytes, Bytes>,
    tx: &RoTxn,
    q: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let p = prefix(b'o', q[0].as_str().unwrap());
    let l = q[1].as_u64().unwrap() as u32;
    let c = q[2].as_u64().unwrap() as u32;
    let mut best: Option<(u64, String)> = None;
    for row in db.prefix_iter(tx, &p)? {
        let (key, value) = row?;
        let k = &key[p.len()..];
        let (sl, sc, el, ec) =
            (u32_at(&k[0..4]), u32_at(&k[4..8]), u32_at(&k[8..12]), u32_at(&k[12..16]));
        if sl > l {
            break;
        }
        if !(l > el || (l == sl && c < sc) || (l == el && c >= ec)) {
            let span = (el - sl) as u64 * u32::MAX as u64 + ec.saturating_sub(sc) as u64;
            if best.as_ref().is_none_or(|(s, _)| span < *s) {
                best = Some((span, String::from_utf8(value.to_vec())?));
            }
        }
    }
    let Some((_, symbol)) = best else { return Ok(Value::Null) };
    let mut sites = Vec::<Value>::new();
    for row in db.prefix_iter(tx, &prefix(b'd', &symbol))? {
        let (_, value) = row?;
        sites.push(serde_json::from_slice(value)?);
    }
    Ok(json!([symbol, sites]))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() < 4 {
        return Err("usage: lmdb_index build ROWS DIR | run DIR QUERIES EXPECTED".into());
    }
    let start = Instant::now();
    let path = if a[1] == "build" { &a[3] } else { &a[2] };
    if a[1] == "build" {
        std::fs::create_dir(path)?;
    }
    // Local, non-resized, single-owner experiment. No writer modifies this
    // environment while queries are measured. LMDB maps are unsafe if the
    // database files are externally modified or truncated.
    let env =
        unsafe { EnvOpenOptions::new().map_size(8 * 1024 * 1024 * 1024).max_dbs(1).open(path)? };
    let opened = start.elapsed().as_secs_f64();
    if a[1] == "build" {
        let db: Database<Bytes, Bytes> = env
            .create_databases_and_commit(env.write_txn()?, |dbo, tx| {
                dbo.create_database::<Bytes, Bytes>(tx, None).map(CommitOrAbort::<_, ()>::Commit)
            })?
            .unwrap_commit();
        let mut tx = env.write_txn()?;
        let mut ids = HashMap::<String, u32>::new();
        let mut unique = HashSet::new();
        let mut n = 0u64;
        for line in BufReader::new(File::open(&a[2])?).lines() {
            let v: Value = serde_json::from_str(&line?)?;
            let path = v[0].as_str().unwrap();
            let symbol = v[2].as_str().unwrap();
            let next = ids.len() as u32;
            let sid = *ids.entry(symbol.to_owned()).or_insert(next);
            let r: Vec<u32> =
                v[1].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u32).collect();
            let mut k = prefix(b'o', path);
            for x in &r {
                k.extend(x.to_be_bytes());
            }
            k.extend(sid.to_be_bytes());
            db.put(&mut tx, &k, symbol.as_bytes())?;
            if v[3].as_bool().unwrap()
                && unique.insert((path.to_owned(), r.clone(), symbol.to_owned()))
            {
                let mut k = prefix(b'd', symbol);
                k.extend(n.to_be_bytes());
                db.put(
                    &mut tx,
                    &k,
                    &serde_json::to_vec(&json!([path, r[0], r[1], r[2], r[3], v[4]]))?,
                )?;
            }
            n += 1;
            if n.is_multiple_of(10_000) {
                tx.commit()?;
                tx = env.write_txn()?;
            }
        }
        tx.commit()?;
        drop(env);
        println!("{}", json!({"rows":n,"build_seconds":start.elapsed().as_secs_f64()}));
    } else if a[1] == "run" && a.len() == 5 {
        let db: Database<Bytes, Bytes> = env
            .open_databases_and_commit(env.read_txn()?, |dbo, tx| {
                dbo.open_database::<Bytes, Bytes>(tx, None).map(CommitOrAbort::<_, ()>::Commit)
            })?
            .unwrap_commit()
            .ok_or("database missing")?;
        let tx = env.read_txn()?;
        let mut expected = BufReader::new(File::open(&a[4])?).lines();
        let mut n = 0;
        let mut matched = 0;
        let mut first = None;
        let mut failures = Vec::new();
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            let want: Value = serde_json::from_str(&expected.next().ok_or("expected missing")??)?;
            let got = lookup(&db, &tx, &q)?;
            if first.is_none() {
                first = Some(start.elapsed().as_secs_f64());
            }
            n += 1;
            if want == got {
                matched += 1;
            } else if failures.len() < 5 {
                failures.push(json!({"query":q,"expected":want,"actual":got}));
            }
        }
        if expected.next().is_some() {
            return Err("extra expected rows".into());
        }
        drop(tx);
        drop(env);
        println!(
            "{}",
            json!({"open_seconds":opened,"first_query_seconds":first,"total_seconds":start.elapsed().as_secs_f64(),"queries":n,"matched":matched,"mismatches":failures})
        );
        if n == 0 || matched != n {
            return Err("parity mismatch".into());
        }
    } else {
        return Err("invalid arguments".into());
    }
    Ok(())
}
