//! Disposable SurrealKV benchmark; not a production index.
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::{BufRead, BufReader},
    time::Instant,
};
use surrealkv::{LSMIterator, TreeBuilder};

fn prefix(kind: u8, s: &str) -> Vec<u8> {
    let mut key = vec![kind];
    key.extend_from_slice(s.as_bytes());
    key.push(0);
    key
}
fn u32_at(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn lookup(tx: &surrealkv::Transaction, q: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let p = prefix(b'o', q[0].as_str().unwrap());
    let mut end = p.clone();
    *end.last_mut().unwrap() = 1;
    let l = q[1].as_u64().unwrap() as u32;
    let c = q[2].as_u64().unwrap() as u32;
    let mut it = tx.range(p.as_slice(), end.as_slice())?;
    it.seek_first()?;
    let mut best: Option<(u64, String)> = None;
    while it.valid() {
        let k = &it.key().user_key()[p.len()..];
        let (sl, sc, el, ec) =
            (u32_at(&k[0..4]), u32_at(&k[4..8]), u32_at(&k[8..12]), u32_at(&k[12..16]));
        if sl > l {
            break;
        }
        if !(l > el || (l == sl && c < sc) || (l == el && c >= ec)) {
            let span = (el - sl) as u64 * u32::MAX as u64 + ec.saturating_sub(sc) as u64;
            if best.as_ref().is_none_or(|(s, _)| span < *s) {
                best = Some((span, String::from_utf8(it.value()?.to_vec())?));
            }
        }
        it.next()?;
    }
    let Some((_, symbol)) = best else { return Ok(Value::Null) };
    let p = prefix(b'd', &symbol);
    let mut end = p.clone();
    *end.last_mut().unwrap() = 1;
    let mut it = tx.range(p.as_slice(), end.as_slice())?;
    it.seek_first()?;
    let mut sites = Vec::<Value>::new();
    while it.valid() {
        sites.push(serde_json::from_slice(&it.value()?)?);
        it.next()?;
    }
    Ok(json!([symbol, sites]))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() < 4 {
        return Err("usage: surreal_index build ROWS DIR | run DIR QUERIES EXPECTED".into());
    }
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new()?;
    let _guard = rt.enter();
    let path = if a[1] == "build" { &a[3] } else { &a[2] };
    if a[1] == "build" && std::path::Path::new(path).exists() {
        return Err("database exists".into());
    }
    let db = TreeBuilder::new().with_path(path.into()).build()?;
    let opened = start.elapsed().as_secs_f64();
    if a[1] == "build" {
        let mut ids = HashMap::<String, u32>::new();
        let mut unique = HashSet::new();
        let mut tx = db.begin()?;
        if env::var_os("JABAR_DURABLE_BATCH").is_some() {
            tx.set_durability(surrealkv::Durability::Immediate);
        }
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
            tx.set(&k, symbol.as_bytes())?;
            if v[3].as_bool().unwrap()
                && unique.insert((path.to_owned(), r.clone(), symbol.to_owned()))
            {
                let mut k = prefix(b'd', symbol);
                k.extend(n.to_be_bytes());
                tx.set(&k, &serde_json::to_vec(&json!([path, r[0], r[1], r[2], r[3], v[4]]))?)?;
            }
            n += 1;
            if n.is_multiple_of(10_000) {
                rt.block_on(tx.commit())?;
                tx = db.begin()?;
                if env::var_os("JABAR_DURABLE_BATCH").is_some() {
                    tx.set_durability(surrealkv::Durability::Immediate);
                }
            }
        }
        rt.block_on(tx.commit())?;
        rt.block_on(db.close())?;
        println!("{}", json!({"rows":n,"build_seconds":start.elapsed().as_secs_f64()}));
    } else if a[1] == "run" && a.len() == 5 {
        let tx = db.begin_with_mode(surrealkv::Mode::ReadOnly)?;
        let mut expected = BufReader::new(File::open(&a[4])?).lines();
        let mut n = 0;
        let mut matched = 0;
        let mut first = None;
        let mut failures = Vec::new();
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            let want: Value = serde_json::from_str(&expected.next().ok_or("expected missing")??)?;
            let got = lookup(&tx, &q)?;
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
        drop(tx);
        rt.block_on(db.close())?;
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
