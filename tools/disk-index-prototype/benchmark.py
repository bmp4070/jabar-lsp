#!/usr/bin/env python3
"""Experimental SQLite positional index. Paths and positions are SCIP-native.

This is a benchmark, not a production cache: no provenance or integrity checks,
atomic publication, concurrent update handling, or LSP text-encoding conversion.
"""
import json
import os
import sqlite3
import sys
import time

def connect(path):
    db = sqlite3.connect(path)
    db.execute("PRAGMA query_only=ON")
    return db

def lookup(db, query):
    path, line, col = query
    rows = db.execute("""SELECT symbol, sl, sc, el, ec FROM occurrences
        WHERE path=? AND sl<=? ORDER BY sl, sc, el, ec, symbol_id""", (path, line))
    best = None
    for symbol, sl, sc, el, ec in rows:
        if line > el or (line == sl and col < sc) or (line == el and col >= ec):
            continue
        span = (el - sl) * 4294967295 + max(0, ec - sc)
        if best is None or span < best[0]:
            best = (span, symbol)
    if best is None:
        return None
    symbol = best[1]
    sites = [list(x) for x in db.execute(
        "SELECT path,sl,sc,el,ec,encoding FROM definitions WHERE symbol=? ORDER BY id", (symbol,))]
    return [symbol, sites]

def build(rows_path, db_path):
    if os.path.exists(db_path):
        raise SystemExit("output database already exists; choose a new path")
    start = time.monotonic()
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA journal_mode=DELETE")
    db.execute("PRAGMA synchronous=OFF")  # disposable experiment; not a safe publication scheme
    db.executescript("""
      CREATE TABLE occurrences(path TEXT,sl INTEGER,sc INTEGER,el INTEGER,ec INTEGER,
                               symbol TEXT,symbol_id INTEGER);
      CREATE TABLE definitions(id INTEGER PRIMARY KEY,path TEXT,sl INTEGER,sc INTEGER,
                               el INTEGER,ec INTEGER,symbol TEXT,encoding TEXT,
                               UNIQUE(path,sl,sc,el,ec,symbol));
    """)
    ids = {}
    count = 0
    with open(rows_path) as rows:
        for line in rows:
            path, (sl, sc, el, ec), symbol, definition, encoding = json.loads(line)
            sid = ids.setdefault(symbol, len(ids))
            db.execute("INSERT INTO occurrences VALUES(?,?,?,?,?,?,?)",
                       (path, sl, sc, el, ec, symbol, sid))
            if definition:
                db.execute("INSERT OR IGNORE INTO definitions(path,sl,sc,el,ec,symbol,encoding) VALUES(?,?,?,?,?,?,?)",
                           (path, sl, sc, el, ec, symbol, encoding))
            count += 1
    ingest = time.monotonic() - start
    db.executescript("""CREATE INDEX occurrence_lookup ON occurrences(path,sl,sc,el,ec,symbol_id);
                        CREATE INDEX definition_lookup ON definitions(symbol);""")
    db.commit()
    db.close()
    print(json.dumps({"rows": count, "ingest_seconds": ingest,
                      "total_seconds": time.monotonic() - start,
                      "db_bytes": os.path.getsize(db_path)}))

def run(db_path, query_path, expected_path):
    started = time.monotonic()
    db = connect(db_path)
    opened = time.monotonic()
    queries = [json.loads(line) for line in open(query_path)]
    expected = [json.loads(line) for line in open(expected_path)]
    if not queries or len(queries) != len(expected):
        db.close()
        raise ValueError("validation requires nonempty paired queries and expected answers")
    first = None
    failures = []
    answered = 0
    for i, (q, want) in enumerate(zip(queries, expected)):
        got = lookup(db, q)
        if first is None:
            first = time.monotonic() - started
        if got != want:
            failures.append({"query": q, "expected": want, "actual": got})
        if got is not None:
            answered += 1
    db.close()
    print(json.dumps({"open_seconds": opened-started, "first_query_seconds": first,
                      "total_seconds": time.monotonic()-started, "queries": len(queries),
                      "matched": len(queries)-len(failures), "answered": answered,
                      "mismatches": failures[:5]}))
    if failures:
        sys.exit(1)

if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "build":
        build(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 5 and sys.argv[1] == "run":
        run(*sys.argv[2:])
    else:
        sys.exit("usage: benchmark.py build ROWS DATABASE | run DATABASE QUERIES EXPECTED")
