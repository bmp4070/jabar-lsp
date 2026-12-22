# Monolith measurement results — jabar vs. the Monolith

First counted run of the harness ([bench.rs](../crates/jabar-server/src/bench.rs)
+ [tools/bench-client](../tools/bench-client), driven per
[monolith-measurement-runbook.md](monolith-measurement-runbook.md)) against a
live checkout of the Monolith monorepo.

> **Status: partial.** Startup (cache-miss + cache-hit), steady-state
> responsiveness, memory, and cache footprint are measured. Refresh scenarios,
> auto-indexing (scip-java aspect), cold-storage startup, and the full
> correctness query corpus are **not yet run** — see [Not yet measured](#not-yet-measured).

## Current indexing and LSP smoke run — 2026-10-08

A separate run generated fresh SCIP on macOS arm64 (64 GiB RAM, 16 logical
cores), against the workspace revision recorded in the local run manifest.
It used Bazel 8.4.1, scip-java 0.13.1, JDK 21, and Jabar
`d1d4d58726a083f62ae6e1ff1c7371a2d9358951` with the uncommitted typed-range
loader fix and cache format v4. These are **single smoke runs**, with concurrent
Bazel activity, not repeated performance acceptance results. The historical
Linux v1/v2 measurements below describe a different corpus and revision.

| Result | Observed |
| --- | --- |
| Selected targets / emitted shards | 10,377 / 10,377 |
| Aggregated SCIP bytes | 19,532,419,846 (18.2 GiB) |
| Raw document / occurrence records | 642,600 / 208,711,645 |
| Jabar definitions / references | 11,530,746 / 153,463,745 |
| Jabar occurrences | 164,992,939 |
| Cold time to readiness | 273.3 s |
| Cached time to readiness / first symbol answer | 46.4 s / 46.7 s |
| Cached process start to initialize response | 18.3 ms |
| v4 snapshot bytes | 14,898,257,935 (13.9 GiB) |
| Cache publication duration | 145.4 s |
| Cold validation child-process peak RSS (macOS) | 26.4 GiB |

The selection was source-bearing `java_library` and `java_binary` rules with
`testonly=0`. It includes some functional-test libraries and excludes the large
individual unit-test target set. All aggregated shards decoded successfully.
Of 243 document-empty shards, 242 had no Java files after source-archive
extraction and one was annotation-processing-only. Raw SCIP records include
local symbols and repeated records; they are not the LSP's retained counts.

The full-index smoke check returned 14 matches for a symbol query and
successfully resolved a definition and references. That symbol had 15,455
reference results; the LSP response was capped at 5,000. The validator waited
for a v4 cache whose shard metadata matched the current files before shutdown.
The subsequent startup recorded an actual cache hit with matching definition,
reference, and occurrence counts. This is a limited navigation check, not the
full normalized-answer corpus or refresh test suite.

The indexing pass used `--config=local_javac`, cleared
`BAZEL_JAVAC_DISABLE`, and selected the existing Error Prone-off javac toolchain.
Targeted repairs increased heap and stack limits for two large targets
and used generated local aspects for three build utilities.
The analytics shard required Java 21 source syntax while reusing Java 17-built
dependency JARs. All known index-compiler errors were resolved by these retries.
This is **not** a successful full monolith application build: the broad baseline
returned build errors, and a separate classpath-fallback compile retry was
stopped. No Core application sources or `.bazelrc` files were changed.

Local evidence and exact repair commands are retained under
`.cache/monolith-index-2026-10-08/`: `environment.json`, `final-coverage.json`,
`full-audit.json`, `empty-shard-classification.json`, `validation.json`,
`cached-startup.json`, per-stage result files, and archived build logs/BEP files.
The directory is ignored and is not part of the committed documentation.

This run establishes usable navigation at the selected monolith scope. It does
not establish startup/refresh/query latency gates, steady-state RSS, concurrent
generation memory, source-level coverage parity, or automatic indexing readiness.

## Repeated serving measurements — 2026-10-09

The same macOS corpus and release binary were measured in **10 forced snapshot
misses and 30 cache hits**, with `index.auto=false` and existing SCIP artifacts.
Every process completed its first unchanged reconciliation, any cache publication,
and a further 30 seconds of quiescence before shutdown. All 40 runs succeeded.
Bazel compilation and SCIP generation are excluded. Filesystem caches were left
intact; these are process/cache-state measurements, not cold-storage measurements.

| Metric | Cache miss: p50 (range), n=10 | Cache hit: p50 / p95 / max, n=30 |
| --- | --- | --- |
| Spawn → initialize | 22.4 (17.5–34.9) ms | 23.3 / 30.1 / 31.8 ms |
| Spawn → index ready | 259.8 (243.9–262.8) s | 43.6 / 45.1 / 45.3 s |
| Spawn → first correct symbol answer | 259.9 (244.0–263.0) s | 43.7 / 45.2 / 45.4 s |
| Process peak RSS | 29.8 (28.7–30.1) GiB | 22.9 / 22.9 / 22.9 GiB |
| Quiescent RSS | 29.8 (28.7–30.1) GiB | 21.9 / 21.9 / 21.9 GiB |

Percentiles use nearest rank. The cache-hit first-answer p95 bootstrap 95% interval
is **44.6–45.4 s** (2,000 resamples, fixed seed). No outliers were removed.
Cache-hit quiescent RSS ranged **16.6–21.9 GiB**;
maximum hit peak/quiescent ratio was **1.28×**.

Definition/reference/occurrence counts matched the fresh-shard baseline in every
run. Normalized answers also matched across seven symbol queries and five
navigation positions, before and after background work. The corpus includes
absent and capped searches, and 15,455 references with 5,000 returned. A separate
index-level diagnostic confirmed that one capped symbol query returned 50 of
270,808 indexed matches. Sequential query screening had worst per-query p95 values
of 152 ms for cached symbol search and 39 ms for cached references; this does not
establish the open-loop refresh responsiveness gates.

| Phase or diagnostic | Observed |
| --- | --- |
| Cache-hit `cache.read`, p50 | 43.5 s |
| Unchanged reconciliation scan, cache-hit p50 | 90.3 s |
| Cache publication, cache-miss p50 | 138.3 s |
| Bare shard decode + lookup construction, diagnostic n=1 | 68.9 s |
| Snapshot restore without checksum/key validation, diagnostic n=1 | 31.4 s |

Cold startup's existing `shards.decode` event combines two full output-tree walks
with decoding and lookup construction. The diagnostic consumed the frozen shard
manifest directly and omitted those walks; its counts matched the LSP runs.
These diagnostic timings are separate workloads, not readiness measurements.
The snapshot diagnostic deliberately omitted integrity/key validation of an
already verified artifact; it is not a proposed production bypass.

This evidence prioritizes avoiding output-tree metadata walks and reducing
snapshot restoration cost. Inspect the per-entry `symlink_metadata` calls and
measure a shard-manifest path; profile checksum and deserialization separately
before choosing a new cache format. The initializer meets the 1-second budget
and cached readiness is 5.95× faster than the miss p50. The **12-second first-answer
budget and 16 GiB steady-RSS budget fail** on this corpus. Refresh/replacement
memory, lifecycle correctness, cold-storage and automatic-indexing gates remain
unmeasured.

This was a shared developer host with inherited swap and memory compression.
No sampled Bazel/Javac activity overlapped the runs; host swap use declined during
measurement, but that does not establish a clean-host memory acceptance result.
The release binary, workspace HEAD and all 10,377 SCIP size/mtime fingerprints were
unchanged at completion. Original cache generations were preserved and `CURRENT`
was restored after each run. Local reproducibility data, raw responses, 100 ms RSS
samples, phase logs, bootstrap statistics and diagnostics are retained under
`.cache/monolith-serving-benchmark-2026-10-09/`; supplementary physical-footprint
sampling began partway through and does not replace the all-run RSS measurements.

## What was tested

| | |
| --- | --- |
| Date | 2026-09-22 |
| Repo | `/path/to/monolith` |
| HEAD | `121f5979cb112` (freshly pulled to latest) |
| jabar | `bench/monolith-measurement-harness`, `--release` |
| Host | Linux, 122 GiB RAM, no cgroup memory cap; warm storage (shared host) |
| Mode | `index.auto=false` — measured from the SCIP shards already on disk (no aspect build) |

## Size of the monolith under test

This is the reported-scale monolith the protocol was written for.

| Dimension | Value |
| --- | --- |
| SCIP shards (`bazel-bin`) | **6,876** |
| Definitions | **3,130,763** |
| References | **39,434,571** |
| Occurrences | **42,567,085** |
| SCIP on disk | ≈5.4 GiB |
| Built index cache (`index.bin`) | **10.14 GiB** (10,892,558,559 B) + 949 KB manifest |
| In-memory index (steady-state resident) | ≈16.7 GiB |

These cache size, startup, and memory numbers describe the version 1 snapshot.
The later version 2 format interns reference paths and removes the duplicated
symbol and path strings from each reference row. Its counted results are in
[Version 2 snapshot](#version-2-snapshot--counted-results-2026-09-22) below; the
version 1 values here are retained as the comparison baseline.

Counts are identical across the cache-miss and cache-hit runs (3,130,763
definitions both times). This is a narrow structural-integrity signal between a
freshly decoded index and one restored from cache; it does not establish answer
equivalence for the query corpus.

## Version 2 snapshot — counted results (2026-09-22)

The version 2 format was then measured against the same Monolith checkout on this
host (jabar `perf/warm-start-memory` @ `8d06862`, `--release`, `index.auto=false`).
The version 1 cache was version-rejected, so the process decoded the shards once
and published a fresh v2 generation; a subsequent `startup` then hit it. Counts
match the v1 run exactly — 3,130,763 defs / 39,434,571 refs / 42,567,085
occurrences, across 165,165 distinct reference paths — and the `cache.read` hit
self-reports the snapshot byte count. Counts and serialized bytes support
snapshot completeness, while normalized responses for the fixed query corpus
still need comparison.

| Metric | v1 | v2 | Change |
| --- | --- | --- | --- |
| `index.bin` | 10.14 GiB (10,892,558,559 B) | **3.74 GiB** (4,017,239,476 B) | **2.71× smaller** (−63%) |
| Warm start (`cache.read` → first `workspace/symbol`) | ~57 s | **~22 s** (21.8 / 22.1 s) | **2.6× faster** |
| Warm peak RSS | 62.0 GiB | **24.6 GiB** | **2.5× lower** |
| Steady-state resident | ≈16.7 GiB | **≈7.3 GiB** | **2.3× lower** |
| Cache-miss decode-path peak RSS | 66.9 GiB | 29.7 GiB | 2.25× lower |
| `cache.write` (miss) | 80.7 s | 58.7 s | 1.37× faster |
| `workspace/symbol` p50 / p95 (probe) | 167 / 290 ms | 145 / 152 ms | now inside the 250 ms gate |

Both warm samples agree (`cache.read` 21.73 s / 22.03 s). `shards.decode` is
unchanged (~100 s here). Version 2 changes the persisted and in-memory reference
layout, while SCIP shard decoding remains serial inside a startup worker. The
long time to readiness remains; the event-loop block described in the version 1
baseline was removed after these measurements.

**What moved:** removing the owned `symbol` and `path` strings from every one of
the 39.4M reference rows — the symbol is now the map key, paths intern into a
165,165-entry table, and each row is a 24-byte `StoredReference` — shrinks the
snapshot by 6.4 GiB, roughly halves warm-start deserialization, and cuts resident
and peak memory by ~2.3–2.5×. It is still streaming MessagePack, so the
mmap/zero-copy and lazy-section options in recommendation 2 remain available for a
further cut; this is the incremental step ahead of that decision.

## Version 1 startup baseline

Median of the runs below; each is a single sample (not yet the ≥10/≥30 the
protocol asks for — see caveats).

| Boundary | Cache miss (storage warm) | Cache hit (storage warm) |
| --- | --- | --- |
| `cache.key` | 2.2 ms | 2.4 ms |
| `cache.read` | 0.02 ms (miss) | **57.41 s** (hit) |
| `shards.decode` | **118.04 s** | — (skipped) |
| `initialize.total` | 118.04 s | 57.42 s |
| `watcher.start` | 0.20 ms | 0.18 ms |
| **client spawn → first `workspace/symbol`** | **118.24 s** | **57.46 s** |
| Peak RSS | **66.9 GiB** | **62.0 GiB** |

The cache **halves** cold start (118 s → 57 s) but does **not** make startup
interactive: the hit path is dominated by deserializing the 10.14 GiB MessagePack
snapshot (~57 s ≈ 190 MB/s effective — deserialize-bound, not I/O-bound, since
the file was warm in page cache). See
[Findings from the version 1 baseline](#findings-from-the-version-1-baseline).

## Version 1 steady-state responsiveness

From the `probe` workload — open-loop probes over 210 s against the static
(unchanging) shard set, so this isolates query cost, not refresh cost.

| Method | cadence | count | p50 | p95 | max | errors |
| --- | --- | --- | --- | --- | --- | --- |
| `jabar/status` | 50 ms | 4,200 | 0.20 ms | 0.26 ms | 8.35 ms | 0 |
| `workspace/symbol` (a common type name) | 1 s | 210 | **167.0 ms** | **289.9 ms** | 313.4 ms | 0 |

`jabar/status` is effectively free. **`workspace/symbol` is the expensive
operation at monolith scale** — p50 167 ms, p95 290 ms — which exceeds the
protocol's 250 ms p95 responsiveness target. (Single query string; a broader
corpus is needed before treating this as the definitive number.)

## Version 1 event-loop health

`event_loop.heartbeat`, 20 ms cadence, armed only under bench:

| count | p50 lateness | p95 | p99 | max |
| --- | --- | --- | --- | --- |
| 8,735 | 0.085 ms | 0.096 ms | 158 ms | 309 ms |

Steady-state the loop is extremely healthy (99% of beats < 0.1 ms late). The
p99/max tail comes from the transition out of the blocking decode and
concurrent cache-write I/O; a few beats exceed the 100 ms (and one the 250 ms)
gate around that window. **Note:** heartbeats are *not* recorded during the
~118 s decode itself — the synchronous decode blocks the event loop entirely,
so no beats are serviced (see finding 1).

## Findings from the version 1 baseline

1. **Cold startup blocked the event loop for the full decode (~118 s) at the
   measured revision.** `shards.decode` ran synchronously inside `initialize`,
   so the server serviced no heartbeats or requests for about two minutes. The
   current server performs startup work on a bounded worker after the
   `initialize` response. Navigation requests fail quickly with `IndexNotReady`
   until the worker publishes an index; the roughly 100-second cold readiness
   cost itself has not yet been reduced.

2. **Cache-hit startup is still ~57 s and deserialize-bound.** Restoring the
   10.14 GiB snapshot only halves cold start. The cost is rmp-serde
   deserialization of 3.1M defs + 39.4M refs + 42.6M occurrences, not disk I/O.
   The built-index cache helps but does not deliver a near-instant warm start at
   this scale.

3. **`workspace/symbol` is the slow query (p50 167 ms / p95 290 ms).** Over a
   3.1M-definition index, symbol search exceeds the 250 ms p95 target, while
   `jabar/status` stays sub-millisecond.

4. **Peak RSS (~62–67 GiB) is ~3.7× the resident index (~17 GiB).** Both the
   decode and cache-load paths spike memory well above the steady-state
   footprint. The first run did not collect allocation or stage-specific RSS
   evidence, so it does not establish how much came from one-shard protobuf
   decoding, collection growth, duplicated reference strings, cache writing,
   or generation overlap. Sizing must use the observed peak until a fresh
   process and stage-specific rerun separates those causes.

5. **Harness gap — the `startup` workload cut off the async `cache.write`.**
   It shuts down immediately after the first query, killing the server
   mid-write; the first attempt left a partial `-tmp` generation with no
   `CURRENT` and no cache published. Worked around by using `probe` (keeps the
   server alive) to persist the cache. **Fix:** add a hold/quiesce step to
   `startup` so it waits for cache publication before shutdown — already listed
   as an open item in the runbook.

## Recommended fixes

The list below records the resulting work and the remaining measurement needs.

1. **Make the index build asynchronous (finding 1): implemented.** The server
   returns from `initialize`, builds the index on a bounded worker, reports
   readiness through `jabar/status`, and returns `IndexNotReady` for navigation
   requests until publication. The current implementation still needs the
   counted monolith rerun to verify event-loop responsiveness and measure time
   from process start to the first correct answer.

2. **Cut warm-start deserialization (finding 2).** The 10.14 GiB version 1
   MessagePack snapshot takes ~57 s to deserialize. Version 2 first compacts the
   39.4M reference rows: the containing map supplies their symbol and one path
   table replaces per-row path strings. It keeps streaming deserialization and
   rejects version 1 before loading, avoiding an old-plus-new conversion peak.
   The measured v2 warm load is about 22 seconds. Continue with an mmap-friendly
   layout, lazy sections, or a split hot index if the repeated measurements
   confirm that it misses the final readiness budget.

3. **Broaden the `workspace/symbol` corpus (finding 3).** The v2 probe measured
   152 ms p95 for one query, inside the provisional 250 ms gate. Run the fixed
   multi-query corpus before deciding whether a persisted prefix, trigram, or
   FST name index is justified.

4. **Continue measuring peak memory on both paths (finding 4).** Version 2
   reduced warm peak RSS from 62.0 to 24.6 GiB and the miss-path peak from 66.9
   to 29.7 GiB in the initial samples. Rerun each path in fresh processes with
   stage-correlated memory evidence, including cache publication and concurrent
   replacement generations, before selecting the next allocation target.

5. **Make `startup` wait for cache publication (finding 5).** Add a
   `--hold-secs`/quiesce step so the workload polls `jabar/status` (or waits)
   until `cache.write` publishes `CURRENT` before shutting down. Then
   cache-miss → publish → cache-hit is a single workload, no `probe` workaround.

Alongside these, raise sample counts to the protocol's targets (≥10 miss / ≥30
hit) before publishing any number as a gate result.

## Method / caveats

- Server phase events via `JABAR_BENCH_LOG`; client JSON from `jabar-bench`;
  peak RSS via `/usr/bin/time -v`. Client and server correlate by `run_id`.
- Percentiles are nearest-rank. Sample sizes are **single startup samples** and
  one 210 s probe window — below the protocol's ≥10 (miss) / ≥30 (hit) startup
  repetitions. Treat these as first-pass magnitudes, not published figures.
- `workspace/symbol` used one query (a common type name); no fixed multi-query corpus yet.
- Storage was warm (shared host); the cold-storage startup variant is deferred.

## Not yet measured

- The historical Linux corpus still lacks startup repetitions at the protocol's
  sample counts; the current macOS corpus has the 10/30 results recorded above.
- The 12 refresh and lifecycle scenarios (shard mutation, incremental build,
  branch switch, watcher-error → unverified, explicit reload, reclamation, and
  superseded cache writes) and their reload/heartbeat behaviour.
- Auto-indexing: the scip-java aspect build (`index.build`), and fresh-build vs
  cache-hit normalized response equivalence beyond raw counts.
- Cold-storage (page-cache-dropped) startup.
- A fixed query corpus with normalized responses compared in private.
- Invalid-cache and configuration-miss fallbacks against the Monolith.
