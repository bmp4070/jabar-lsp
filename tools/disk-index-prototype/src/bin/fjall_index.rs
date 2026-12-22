use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::{BufRead, BufReader},
    time::Instant,
};

fn prefix(s: &str) -> Vec<u8> {
    let mut key = s.as_bytes().to_vec();
    key.push(0);
    key
}
fn append_u32(key: &mut Vec<u8>, n: u32) {
    key.extend(n.to_be_bytes());
}
fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn lookup(occ: &Keyspace, defs: &Keyspace, q: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let p = prefix(q[0].as_str().unwrap());
    let l = q[1].as_u64().unwrap() as u32;
    let c = q[2].as_u64().unwrap() as u32;
    let mut best: Option<(u64, String)> = None;
    for guard in occ.prefix(&p) {
        let (key, value) = guard.into_inner()?;
        let k = &key[p.len()..];
        let sl = read_u32(&k[0..4]);
        let sc = read_u32(&k[4..8]);
        let el = read_u32(&k[8..12]);
        let ec = read_u32(&k[12..16]);
        if sl > l {
            break;
        }
        if l > el || (l == sl && c < sc) || (l == el && c >= ec) {
            continue;
        }
        let span = (el - sl) as u64 * u32::MAX as u64 + ec.saturating_sub(sc) as u64;
        if best.as_ref().is_none_or(|(s, _)| span < *s) {
            best = Some((span, String::from_utf8(value.to_vec())?));
        }
    }
    let Some((_, symbol)) = best else { return Ok(Value::Null) };
    let mut sites = Vec::<Value>::new();
    for guard in defs.prefix(prefix(&symbol)) {
        let (_, value) = guard.into_inner()?;
        sites.push(serde_json::from_slice(&value)?);
    }
    Ok(json!([symbol, sites]))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() < 4 {
        return Err("usage: fjall_index build ROWS DIR | run DIR QUERIES EXPECTED".into());
    }
    let start = Instant::now();
    if a[1] == "build" {
        if std::path::Path::new(&a[3]).exists() {
            return Err("database already exists".into());
        }
        let db = Database::builder(&a[3]).open()?;
        let occ = db.keyspace("occ", KeyspaceCreateOptions::default)?;
        let defs = db.keyspace("defs", KeyspaceCreateOptions::default)?;
        let mut ids = HashMap::<String, u32>::new();
        let mut unique = HashSet::new();
        let mut n = 0u64;
        let durable = env::var_os("JABAR_DURABLE_BATCH").is_some();
        let mut batch = db.batch().durability(Some(PersistMode::SyncAll));
        for line in BufReader::new(File::open(&a[2])?).lines() {
            let v: Value = serde_json::from_str(&line?)?;
            let path = v[0].as_str().unwrap();
            let symbol = v[2].as_str().unwrap();
            let next = ids.len() as u32;
            let sid = *ids.entry(symbol.to_owned()).or_insert(next);
            let r: Vec<u32> =
                v[1].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u32).collect();
            let mut key = prefix(path);
            for n in &r {
                append_u32(&mut key, *n);
            }
            append_u32(&mut key, sid);
            if durable {
                batch.insert(&occ, key, symbol.as_bytes());
            } else {
                occ.insert(key, symbol.as_bytes())?;
            }
            if v[3].as_bool().unwrap()
                && unique.insert((path.to_owned(), r.clone(), symbol.to_owned()))
            {
                let mut key = prefix(symbol);
                key.extend(n.to_be_bytes());
                let site = json!([path, r[0], r[1], r[2], r[3], v[4]]);
                if durable {
                    batch.insert(&defs, key, serde_json::to_vec(&site)?);
                } else {
                    defs.insert(key, serde_json::to_vec(&site)?)?;
                }
            }
            n += 1;
            if durable && n.is_multiple_of(10_000) {
                batch.commit()?;
                batch = db.batch().durability(Some(PersistMode::SyncAll));
            }
        }
        if durable {
            batch.commit()?;
        }
        occ.rotate_memtable_and_wait()?;
        defs.rotate_memtable_and_wait()?;
        db.persist(PersistMode::SyncAll)?;
        println!(
            "{}",
            json!({"rows":n,"build_seconds":start.elapsed().as_secs_f64(),"db_bytes_reported":db.disk_space()?})
        );
    } else if a[1] == "run" && a.len() == 5 {
        let db = Database::builder(&a[2]).open()?;
        let occ = db.keyspace("occ", KeyspaceCreateOptions::default)?;
        let defs = db.keyspace("defs", KeyspaceCreateOptions::default)?;
        let opened = start.elapsed().as_secs_f64();
        let mut expected = BufReader::new(File::open(&a[4])?).lines();
        let mut n = 0;
        let mut matched = 0;
        let mut first = None;
        let mut failures = Vec::new();
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            let want: Value = serde_json::from_str(&expected.next().ok_or("expected missing")??)?;
            let got = lookup(&occ, &defs, &q)?;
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
        println!(
            "{}",
            json!({"open_seconds":opened,"first_query_seconds":first,"total_seconds":start.elapsed().as_secs_f64(),"queries":n,"matched":matched,"mismatches":failures})
        );
        if n == 0 || n != matched {
            std::process::exit(1);
        }
    } else {
        return Err("invalid arguments".into());
    }
    Ok(())
}
