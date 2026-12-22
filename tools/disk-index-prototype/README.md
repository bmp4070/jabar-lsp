# Experimental disk-backed definition lookup

This standalone experiment compares disposable SQLite, Fjall, SurrealKV and
LMDB indexes, and the existing in-memory `SymbolIndex` snapshot on the **same** SCIP
shards. The [production SQLite backend](../../docs/index-cache.md) lives in
`symbol-index` and uses a different schema. LMDB remains a benchmark candidate
with an 8 GiB map and raw keys subject to the engine key length limit.
Publication requires at least one query, exactly one expected answer per
query and complete parity before a generation becomes visible.

The Rust exporter loads each selected shard into the existing `SymbolIndex`,
independently exports the SCIP occurrences and definitions as JSON lines, and
records expected answers from `symbol_at` and `definition_sites`. The disk
indexes resolve the same SCIP-native positions and return all matching definition
sites, including their SCIP-native encoding. All four preserve Jabar's narrowest
half-open occurrence rule and first-seen definition-site order.

## Test without a monolith

Run from the repository root with Rust and Python 3.9 or newer. The prototype
has its own Cargo workspace and lockfile. Set all four binary paths to run the
entire synthetic suite, including publication, parity and corruption checks.

```sh
tool=tools/disk-index-prototype
export CARGO_TARGET_DIR="$PWD/$tool/target"
cargo build --release --locked --manifest-path "$tool/Cargo.toml"
bin="$CARGO_TARGET_DIR/release"
JABAR_LMDB_PROTO="$bin/lmdb_index" JABAR_SQLITE_PROTO="$bin/sqlite_index" \
JABAR_FJALL_PROTO="$bin/fjall_index" JABAR_SURREAL_PROTO="$bin/surreal_index" \
  python3 -m unittest discover -v -s "$tool"
```

## Reproduce with local shards

Use the same shell as above. Keep the private input files outside version
control. The example uses three files under `.cache/disk-index-local`.

- `all.json` contains an ordered JSON array of absolute paths to SCIP shards.
- `extra.json` contains two additional paths, one for a reference and one for
  its declaration. Choose paths outside the first 500 entries of `all.json`.
- `cross.json` contains a single query such as `["src/Example.java", 22, 38]`.
  Positions use zero-based SCIP-native coordinates. The exporter checks that
  the query resolves to a definition in another file. Select the two shards
  yourself to ensure the lookup crosses a shard boundary.

Omit `JABAR_CROSS_QUERY` for sampling alone. The timing comparisons below
require the extra query and extract it from the last line of the query file.

```sh
export JABAR_CROSS_QUERY="$PWD/.cache/disk-index-local/cross.json"
prepare_sample() {
  data=$(mktemp -d)
  python3 - "$1" "$data" <<'PYTHON'
import json, sys
from pathlib import Path
local = Path(".cache/disk-index-local")
paths = json.loads((local / "all.json").read_text())[:int(sys.argv[1])]
paths.extend(json.loads((local / "extra.json").read_text()))
(Path(sys.argv[2]) / "shards.json").write_text(json.dumps(list(dict.fromkeys(paths))))
PYTHON
  rows="$data/rows.jsonl"
  queries="$data/queries.jsonl"
  "$bin/disk-index-prototype" "$data/shards.json" "$rows" "$queries" || return 1
  tail -n 1 "$queries" > "$data/cross.jsonl"
  tail -n 1 "$queries.expected" > "$data/cross.expected"
}

prepare_sample 100
python3 "$tool/benchmark.py" build "$rows" "$data/index.sqlite"
python3 "$tool/benchmark.py" run "$data/index.sqlite" "$queries" "$queries.expected"
for engine in fjall surreal lmdb; do
  db="$data/$engine"
  if [ "$engine" = fjall ]; then db="$data/fjall-flushed"; fi
  "$bin/${engine}_index" build "$rows" "$db"
  "$bin/${engine}_index" run "$db" "$queries" "$queries.expected"
done
python3 "$tool/compare.py" "$data" "$bin/disk-index-prototype" \
  "$bin/fjall_index" "$bin/surreal_index" "$bin/lmdb_index"
```

The first historical sample used the first 100 shards plus two cross-shard
fixtures. Queries sample every 1,000th usable occurrence at its start, plus
the explicit query. Set `JABAR_SAMPLE_STRIDE` and `JABAR_SAMPLE_LIMIT` to
adjust sampling. The subset was deterministic and may differ substantially
from the full monolith.

## Results on this host

macOS arm64, 102 shards, 216,875,246 input bytes, 1,882,928 nonlocal
occurrences and 115,615 definitions. SQLite and Fjall each matched the baseline
on all 1,883 sampled queries: **538 resolved to a definition within the
selected shards and 1,345 had no definition in that scope**. No sampled real
query had multiple definition sites. A separate synthetic test verifies
overlap selection, half-open boundaries, duplicate definitions, and multiple
sites for SQLite; it does not test Fjall. The following is one warm-cache experiment;
storage caches were not cleared and no concurrent-workload controls were applied.

| Workload | Existing snapshot | SQLite prototype | Fjall prototype |
| --- | ---: | ---: | ---: |
| One cross-shard query, process start to exit, median of 5 | 0.283 s | 0.060 s | 0.363 s |
| Same, peak RSS median (macOS bytes) | 271,958,016 | 16,973,824 | 9,486,336 |
| First answer inside process, median | 0.239 s | 0.00037 s | 0.340 s |
| Build from exported rows | Not measured separately | 4.79 s | 6.15 s |
| Data size | 157,641,027 B snapshot | 663,851,008 B | 274,640,941 B reported at build end |

The snapshot comparison is a **bare** `SymbolIndex::read_snapshot` without
Jabar's manifest, checksum, shard verification, startup, or LSP. The snapshot
also contains other navigation structures, while the prototypes cover only
position-to-definition; their storage sizes and construction work are not
equivalent. SQLite is accessed via Python, Fjall and the snapshot via Rust;
these results cannot identify an intrinsic winner between storage engines.
Fjall's build explicitly flushes its memtables; its reported size can change
with compaction. SQLite uses `synchronous=OFF` for a disposable build, and
therefore its timing is not comparable to a crash-safe production write.
SCIP decoding plus baseline construction and JSON export took 1.86 s in this
run, separately from either database's row ingestion and index creation.

The measured first-query timing includes process/driver differences in the
outer wall time; inner times start inside each program. The warm LSP result
reported elsewhere is for the entire 10,377-shard corpus, so it must not be
compared directly to this 102-shard microbenchmark.

### SurrealKV follow-up

SurrealKV 1.4.0 matched all 1,883 of the same queries, including 538 with a
definition in the selected shards. Building the database from the exported rows
took 2.90 seconds, with default eventual durability and 10,000-row transactions;
the closed database occupied 204,694,834 bytes on disk. A later warm interleaved
run of five fresh processes on the same cross-shard query had these medians:

| | Snapshot | SQLite | Fjall | SurrealKV |
| --- | ---: | ---: | ---: | ---: |
| Process start through exit | 282 ms | 60 ms | 369 ms | 42 ms |
| Peak RSS | 272,039,936 B | 16,957,440 B | 9,469,952 B | 6,782,976 B |
| First answer inside process | 243 ms | 0.37 ms | 346 ms | 19.7 ms |

Durability, compaction state, driver language, and stored information differ;
the build sizes and timings are not equivalent. No cold-cache or full-Core run
has been performed. SurrealKV's synthetic edge cases are not yet tested; the
synthetic test covers SQLite and LMDB.

### LMDB follow-up

`heed` 0.23.1 (LMDB via `lmdb-master-sys` 0.2.6) matched all 1,883 sampled
lookups, including 538 resolved within the selected shards. A synthetic test
also checked overlapping ranges, exclusive end positions, duplicate sites,
and multiple definitions. Two concurrent processes independently matched the
sample using the same database, a small concurrency smoke test.

An interleaved five-process-per-engine warm run measured median process start
through exit of **20.1 ms**, median first in-process answer of **0.201 ms**,
and median peak RSS of **2,506,752 bytes** for LMDB. The database was
725,303,296 bytes plus an 8,192-byte lock file; build from exported rows was
2.77 seconds with default LMDB settings and 10,000-row transactions. The index
uses an 8 GiB virtual map, which is not 8 GiB resident memory. RSS of mmap-backed
storage depends on pages touched and accounting; it is not total system cache.

The prototype uses literal path and symbol keys: the sample's longest keys fit
the default LMDB key size, but a real implementation must support longer keys,
encode separators safely, manage map growth and reader lifetimes, and never
truncate or externally modify mapped files. The sample does not establish these
properties. Its unsafe environment open is confined to a local disposable
benchmark. LMDB/`heed` uses native C code and its OpenLDAP license; review the
license and notices before shipping. Cold storage, full Core, crash recovery,
concurrent writers, and production freshness/integrity remain untested.

Not implemented: LSP integration or text-encoding conversion, all-files
correctness, name search, references, relationships/call hierarchy, safe
incremental updates, live-file overlays, provenance, stale-index detection,
checksums, schema migration, atomic publication, cold-cache trials, concurrency,
or crash recovery. Missing definitions in the selected shard set remain missing.
The databases are generated from the same experiment's output; they
do not prove complete parity with unselected shards or current source files.

## Preliminary linked binary size (macOS arm64)

A separate temporary copy of Jabar was built in release mode using Rust 1.97.1.
Each variant retained a minimal database open and point-read path behind a
runtime environment variable; the rest of Jabar was identical. SQLite used
`rusqlite` 0.43.0 with `bundled`, Fjall 3.1.13 used default features, and
SurrealKV 1.4.0 used default features and a Tokio multi-thread runtime. Sizes
are bytes, before signing; gzip is level 6 on the binary, not a release tarball.

| Variant | Binary | Increase vs baseline | Gzip | Increase vs baseline |
| --- | ---: | ---: | ---: | ---: |
| Baseline | 6,175,936 | — | 1,929,285 | — |
| SQLite | 8,043,440 | 1,867,504 | 2,871,962 | 942,677 |
| Fjall | 7,553,712 | 1,377,776 | 2,455,323 | 526,038 |
| SurrealKV + Tokio | 9,309,552 | 3,133,616 | 3,123,714 | 1,194,429 |
| LMDB via heed | 6,299,392 | 123,456 | 1,984,291 | 55,006 |

These are **lower-bound integration probes**, not full backend implementations:
queries, writes, migrations, and additional features can change linker output.
Only macOS arm64 was measured. The temporary SurrealKV probe initially panicked
without a Tokio reactor; a Tokio runtime was needed to open, read, and close it.
The build also included native `zstd-sys` through its compatibility dependencies.
SQLite and Fjall query measurements above do not use equivalent Rust drivers
or durability settings; SurrealKV uses a separate Rust prototype.
The LMDB binary-size probe contains only open and point-read operations; the
LMDB write path and a complete index integration are absent from that number.

Fjall 3.1.13 and SurrealKV 1.4.0 lock the database directory on open; multi-process
reuse needs explicit testing and a shared service or another design if concurrent
opens are required. SQLite supports separate connections from multiple processes.
These integration measurements do not establish production suitability.

## Four-engine Rust comparison with a shared publication harness

This second experiment uses **502** real Core shards (the first 500 recorded
paths and two cross-shard fixtures), 887,029,159 SCIP input bytes, 7,538,038
nonlocal occurrence records, and 483,497 baseline definitions. It samples
every 10,000th usable occurrence across the subset plus the cross-shard query.
All four Rust backends matched all 754 sampled position-to-symbol and definition
site answers from `SymbolIndex`. Of those, 252 had at least one definition in
the selected shard set; 502 did not, and none had multiple sites. Synthetic
tests separately cover overlaps, boundaries, duplicate and multiple sites.

The SQLite variant uses bundled `rusqlite` 0.43.0, the same encoded ordered
keys and values as LMDB, and a `WITHOUT ROWID` key/value table. LMDB uses
`heed` 0.23.1. The Fjall and SurrealKV variants use equivalent lookup semantics,
but Fjall uses separate keyspaces. All four commit 10,000 exported rows at a
time; SQLite uses DELETE journal mode and `synchronous=FULL`, LMDB uses its
default sync settings, Fjall uses `PersistMode::SyncAll`, and SurrealKV uses
`Durability::Immediate`.
They do not necessarily have identical power-loss semantics across platforms.

`publish.py` gives each backend the same benchmark-only protocol: SHA-256 the
exported rows and expected-query inputs; build into a fresh staging directory;
check every sampled answer; hash and fsync all data files; fsync a manifest;
then rename the stage to a new generation and fsync its parent. `verify` hashes
the complete published data file. A synthetic test checks parity, rejected
replacement, failed-validation non-publication, and corruption detection.

| Measure | Existing snapshot | SQLite | LMDB | Fjall | SurrealKV |
| --- | ---: | ---: | ---: | ---: | ---: |
| Process start through one cross-shard query and exit, warm median of 5 | 1.072 s | 21.9 ms | 18.2 ms | 24.9 ms | 41.6 ms |
| First answer inside process, warm median of 5 | 967 ms | 0.313 ms | 0.200 ms | 7.568 ms | 24.916 ms |
| Peak RSS median | 1,103,822,848 B | 3,571,712 B | 2,506,752 B | 14,680,064 B | 7,356,416 B |
| Hashed data bytes | Snapshot includes other structures | 1,807,720,448 | 2,972,598,272 | 689,869,924 | 835,307,437 |
| Backend build after input hashing | Not comparable | 13.30 s | 11.14 s | 14.46 s | 14.56 s |
| Complete publication, including input hashing and answer check | Not comparable | 14.54 s | 12.69 s | 15.68 s | 15.79 s |
| Full data SHA-256 verification, median of 3 warm runs, process included | Not measured | 0.683 s | 1.080 s | 0.323 s | 0.371 s |

After validation, the harness hashes all generation files except lock files.
Fjall passed checksum verification after the five additional query processes.
SurrealKV passed verification before a new query, but after just one normal
open/read/close it changed its WAL file set; verification then failed. After
five queries it had also replaced SSTables. These are normal engine mutations,
not evidence of corruption, but this immutable-file integrity protocol is not
compatible with that behavior. A production design must account for recovery,
compaction and integrity without ignoring essential mutable files. In this
experiment, all four passed the same pre-publication validation protocol;
they **do not** provide equivalent post-publication behavior.

The 5-run wall-time ranges were SQLite 20.9–100.2 ms, LMDB 17.7–79.1 ms,
Fjall 24.2–327.6 ms and SurrealKV 33.2–638.9 ms. This includes process exit;
background cleanup and compaction may affect it, so the medians alone are not
evidence of stable tail latency.

The process/query figures **exclude** checksum verification, source freshness,
LSP initialization, and shard reconciliation. Full verification figures are
separate, not part of the 18–42 ms results. A full checksum on every startup
would dominate the prototype lookup on this warm subset. The snapshot baseline
is a bare deserialize with neither checksum nor LSP and includes indexes beyond
position-to-definition. RSS does not count the whole OS page cache; no cold
storage or full-Core results were measured. The subset is deterministic, not
statistically representative, and the timing runs were not isolated from other
host activity. All stores are disposable experiments, not LSP backends.

The harness assumes frozen input files and one publisher per destination; it
does not revalidate source/Bazel provenance, enforce an atomic no-replace rename
against a competing publisher, or test crashes and power loss. Its checksum
detects accidental data changes, not malicious replacement of data and manifest.
The LMDB database also reserves a fixed 8 GiB virtual map. Production use needs
long-key handling, map resizing, safe mmap lifetimes, robust generation and
concurrent-reader coordination, recoverable publication, source freshness,
LSP encoding, incremental updates, and complete query coverage.

Use the shell variables and function above to run the larger comparison
in a new temporary directory.

```sh
JABAR_SAMPLE_STRIDE=10000 JABAR_SAMPLE_LIMIT=10000 prepare_sample 500
for engine in lmdb sqlite fjall surreal; do
  target="$data/$engine-published"
  python3 "$tool/publish.py" publish "$engine" "$bin/${engine}_index" \
    "$rows" "$queries" "$queries.expected" "$target"
  python3 "$tool/publish.py" verify "$target"
done
python3 "$tool/compare_rust.py" "$data" "$bin/disk-index-prototype" \
  "$bin/sqlite_index" "$bin/lmdb_index" "$bin/fjall_index" "$bin/surreal_index"
```

## Reusable SQLite definition backend

The server now uses `symbol_index::disk::DiskDefinitionIndex` for early
definition queries. See [the cache design](../../docs/index-cache.md).
The standalone `backend_check` builds the current partitioned SQLite
index directly from an exported snapshot, compares its lookups with the
in-memory index, and sums the sizes of the SQLite pieces. It bypasses the
server's publication and freshness checks. The following historical figures
describe the earlier single-file implementation.

On the same 502-shard subset, `backend_check` loaded the existing snapshot in
0.98 s, built the SQLite definition database in 4.52 s, and matched all 754
sampled lookups (252 resolved). The database was 679,051,264 bytes. A separate
warm run of five fresh processes for one cross-shard query had median wall time
18.7 ms (range 15.9–221.1 ms) and median peak RSS 3,801,088 bytes. These figures
exclude integrity, freshness, publication, LSP and the other query types; the
outlier and limited sample make them unsuitable as a tail-latency estimate.
SQLite `PRAGMA integrity_check` on the earlier identical-layout database returned
`ok` in 1.13 s in one warm run. No production startup improvement is claimed.

```sh
"$bin/backend_check" "$queries.snapshot" "$data/backend" "$queries"
"$bin/backend_check" query "$data/backend" "$data/cross.jsonl" "$data/cross.expected"
```
