//! Disposable SQLite comparison using the same ordered keys as lmdb_index.
use rusqlite::{Connection, OpenFlags, params};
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
fn end(p: &[u8]) -> Vec<u8> {
    let mut e = p.to_vec();
    *e.last_mut().unwrap() = 1;
    e
}
fn u32_at(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}
fn lookup(db: &Connection, q: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let p = prefix(b'o', q[0].as_str().unwrap());
    let l = q[1].as_u64().unwrap() as u32;
    let c = q[2].as_u64().unwrap() as u32;
    let mut stmt = db.prepare_cached("SELECT k,v FROM kv WHERE k>=?1 AND k<?2 ORDER BY k")?;
    let mut rows = stmt.query(params![p, end(&p)])?;
    let mut best: Option<(u64, String)> = None;
    while let Some(row) = rows.next()? {
        let key: Vec<u8> = row.get(0)?;
        let val: Vec<u8> = row.get(1)?;
        let k = &key[p.len()..];
        let (sl, sc, el, ec) =
            (u32_at(&k[0..4]), u32_at(&k[4..8]), u32_at(&k[8..12]), u32_at(&k[12..16]));
        if sl > l {
            break;
        }
        if !(l > el || (l == sl && c < sc) || (l == el && c >= ec)) {
            let span = (el - sl) as u64 * u32::MAX as u64 + ec.saturating_sub(sc) as u64;
            if best.as_ref().is_none_or(|(s, _)| span < *s) {
                best = Some((span, String::from_utf8(val)?));
            }
        }
    }
    let Some((_, symbol)) = best else { return Ok(Value::Null) };
    let p = prefix(b'd', &symbol);
    let mut stmt = db.prepare_cached("SELECT v FROM kv WHERE k>=?1 AND k<?2 ORDER BY k")?;
    let mut rows = stmt.query(params![p, end(&p)])?;
    let mut sites = Vec::<Value>::new();
    while let Some(row) = rows.next()? {
        let v: Vec<u8> = row.get(0)?;
        sites.push(serde_json::from_slice(&v)?);
    }
    Ok(json!([symbol, sites]))
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() < 4 {
        return Err("usage: sqlite_index build ROWS FILE | run FILE QUERIES EXPECTED".into());
    }
    let start = Instant::now();
    if a[1] == "build" {
        if std::path::Path::new(&a[3]).exists() {
            return Err("database already exists".into());
        }
        let db = Connection::open(&a[3])?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; CREATE TABLE kv(k BLOB PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID; BEGIN IMMEDIATE;")?;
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
            db.prepare_cached("INSERT OR REPLACE INTO kv(k,v) VALUES(?1,?2)")?
                .execute(params![k, symbol.as_bytes()])?;
            if v[3].as_bool().unwrap()
                && unique.insert((path.to_owned(), r.clone(), symbol.to_owned()))
            {
                let mut k = prefix(b'd', symbol);
                k.extend(n.to_be_bytes());
                db.prepare_cached("INSERT OR REPLACE INTO kv(k,v) VALUES(?1,?2)")?.execute(
                    params![k, serde_json::to_vec(&json!([path, r[0], r[1], r[2], r[3], v[4]]))?],
                )?;
            }
            n += 1;
            if n.is_multiple_of(10_000) {
                db.execute_batch("COMMIT; BEGIN IMMEDIATE;")?;
            }
        }
        db.execute_batch("COMMIT")?;
        drop(db);
        println!("{}", json!({"rows":n,"build_seconds":start.elapsed().as_secs_f64()}));
    } else if a[1] == "run" && a.len() == 5 {
        let db = Connection::open_with_flags(&a[2], OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let opened = start.elapsed().as_secs_f64();
        let mut expected = BufReader::new(File::open(&a[4])?).lines();
        let mut n = 0;
        let mut matched = 0;
        let mut first = None;
        let mut failures = Vec::new();
        for line in BufReader::new(File::open(&a[3])?).lines() {
            let q: Value = serde_json::from_str(&line?)?;
            let want: Value = serde_json::from_str(&expected.next().ok_or("expected missing")??)?;
            let got = lookup(&db, &q)?;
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
        drop(db);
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
