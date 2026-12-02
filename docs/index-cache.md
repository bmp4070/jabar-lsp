# Built-index cache for large Bazel workspaces

## Current path and observed cost

After answering LSP `initialize`, one startup worker resolves the output tree
and first attempts to load the keyed built-index snapshot. On a miss or rejected
snapshot, the validated-shard fallback stats the tree, reads every `.scip`
shard, decodes protobuf, and builds lookup maps. The first counted
representative run used a tree of a couple million files with 6,876 shards and
3.13M definitions. On the measured host, version 2 took about 100 seconds on the
shard-decode path and about 22 seconds on a warm cache hit. These are limited
samples on one workspace; see
[`monolith-measurement-results.md`](monolith-measurement-results.md) for the
environment and caveats.

A shard-path manifest skips the walk but still decodes every shard. A
concatenated `index.scip` also needs protobuf decoding and lookup construction.
Neither is the complete startup fast path. Persisting the built `SymbolIndex`
can remove those costs, subject to measuring deserialization, allocations,
memory, and map reconstruction. A cached index does **not** prove that Bazel
outputs match current source files.

## Cache and provenance

Store cache files below `.jabar/index/cache/`, leaving the existing
`.jabar/index/*.scip` fallback for hand-dropped shards. Ensure `.jabar/` is
ignored by the target workspace. Each complete generation contains:

- `index.bin`: a versioned built-index snapshot with a magic header and checksum.
- `manifest.json`: currently stores schema version, canonical workspace and
  output-tree paths, Bazel/configuration identity, target patterns, scip-java
  path, git HEAD, snapshot bytes/checksum, and shard paths with size/mtime
  fingerprints. Extend it with aspect/scip-java versions, build completion time,
  build outcome, and indexed/failed/skipped/unknown target counts when coverage
  reporting lands.

The cache root also contains `CURRENT`, an atomically replaced pointer to the
published generation.

A separate cache at `.jabar/index/definitions/` stores a SQLite definition
index. After a full index is loaded and its shards verified, Jabar builds this
cache in the background. It partitions file occurrences and definition sites
into 16 immutable SQLite pieces using stable file and symbol keys. On a later
startup it verifies each piece's SHA-256,
workspace/configuration identity, HEAD, and metadata for previously recorded
shards in a separate worker. It does not detect newly added shards until the
background full-tree reconciliation. Once checked, it can answer
`textDocument/definition` while the full index still loads. `jabar/status.definitionIndexLoaded` reports that narrow
availability; `indexLoaded` continues to mean the full index is available.
The initial build consumes additional disk space and CPU. Cache validation reads the entire SQLite file and stats recorded shard files;
it does not establish that the shards match uncommitted or otherwise unbuilt
source changes.
The early result has the same unverified-shard limitation as a full snapshot
cache hit; `shardsVerified` stays false until the full reconciliation finishes.
Missing, known-stale, unreadable, or corrupt definition caches fall back to the
normal full-index startup. Other indexed operations continue to wait for it.

With the original definition-cache layout, one macOS arm64 Core smoke test
with 10,377 shards found that the first definition
cache was published 329 seconds after process start and occupied approximately
15 GiB. A subsequent session answered a definition request after 29.1 seconds,
while the full index was still loading. The cache checked its recorded shard
files, but the full shard-tree reconciliation had not completed. This is a
single run, not a startup guarantee; full-file hashing and I/O contention still
make the fast path substantial on this corpus.

The compact cache format stores one packed occurrence list per file, integer
symbol IDs, and only the path, range, and encoding needed for definition
locations. Older definition-cache formats are rejected and rebuilt; the full
index snapshot format is unchanged. In a 502-shard Core sample, the compact
SQLite file was 347,709,440 bytes versus 679,051,264 bytes for the original,
and all 754 sampled position and definition lookups matched the in-memory
index. One backend build took 1.77 seconds versus 4.52 seconds previously;
these are single runs rather than statistically representative results. On a
fresh LSP workspace for that sample, one run published the compact cache in
5.68 seconds and answered a definition on restart in 0.72 seconds. A packed
file is decoded as a whole per position lookup, so latency on unusually large
files needs continued measurement.

In one full-Core run with 10,377 shards, the compact cache occupied
7,944,441,856 bytes and was published 255.1 seconds after process start. A
warm restart answered a definition in 14.8 seconds while the full index was
still loading. The original-format runs measured 15,895,379,968 bytes,
328.9 seconds to publication, and 29.1 seconds to the sampled answer. These
are individual runs; they include full-file checksum verification, and are not
latency guarantees.

When shards change, Jabar uses recorded shard footprints to identify pieces
that could have changed. It skips fingerprinting other pieces when both shard
sets have complete, intact provenance and the symbol intern order is unchanged.
Missing or corrupt provenance, incomplete shard loading, or a change in symbol
order causes a conservative full fingerprint pass. Symbol order matters because
it can change which occurrence wins when ranges overlap, even in a file from an
unchanged shard. The footprint is computed during a direct shard load; a full
index snapshot does not contain it. Existing definition manifests without
footprints remain usable and fall back to full fingerprinting on refresh.

Jabar verifies the previous piece checksum before reusing that piece,
hard-links unchanged pieces into a new staged
generation when the filesystem permits, and copies them if hard-linking is
unavailable. Changed pieces are rebuilt. A complete manifest is published
atomically only after the shard set and workspace are revalidated. Readers open
all pieces for one generation and retain their connections while it is in use.
Older monolithic definition caches are rejected and rebuilt.

This reduces the amount of definition-cache data rewritten and can skip
serializing and fingerprinting unaffected pieces. It still traverses the merged
index and reads reused pieces to validate them. The full in-memory index and its snapshot still rebuild
on shard changes. Newly added shards still require the full reconciliation
scan. The path and symbol dictionaries are now partition-local; the resulting
cache may be larger than the previous monolithic compact format.

An experimental 64-piece layout reduced the amount rebuilt for a synthetic
change but did not improve update time in the measured runs. Jabar retains 16
pieces while larger piece counts and representative changes are evaluated.

To reproduce a backend comparison with a saved `SymbolIndex` snapshot and
JSON-lines query corpus:

```sh
cargo run --release --locked -p symbol-index --example incremental_cache_bench -- \
  SNAPSHOT NEW_OUTPUT_DIRECTORY QUERIES_JSONL
```

Use `--cache-header` after the query path for a Jabar `index.bin` snapshot. The
example skips that file's header but does not validate its original manifest or
checksum, so validate the snapshot separately before relying on the result.
The output directory must not already exist.

Write a generation in a temporary directory, flush it, then publish `CURRENT`
last. On a crash, the previous complete generation stays usable. Reject corrupt
or incompatible files and mismatched workspace, output base, configuration, or
HEAD. The generation ID prevents a late worker from replacing an index loaded
after a newer build or branch switch. Hashing all shard bytes at startup would
reintroduce the walk and reads, so fingerprint validation happens when producing
the manifest and during background reconciliation, not on the handshake path.

For builds Jabar initiates, create the manifest from the aspect's output list as
part of the build. A Bazel build performed outside Jabar may change outputs
without updating this manifest; support an explicit `jabar/refresh` or
equivalent build hook, plus a background reconciliation scan. A same-HEAD build,
uncommitted sources, or an external build while Jabar was stopped cannot be
detected from HEAD alone. Treat a loaded cache's shard state as **unverified**
until reconciliation. Reconciliation only verifies the cache against the shards;
only a completed build can establish which sources those shards cover. Surface
both states and cache age in `jabar/status`, and do not claim that a matching
stamp proves source freshness. If the source tree has moved to another HEAD,
follow the existing branch-switch behavior and do not serve the old snapshot as
current.

## Load and refresh path

1. Reply to `initialize`, then use one startup worker to resolve Bazel output,
   inspect `CURRENT`, validate metadata, and load `index.bin`. A cache miss uses
   shard discovery on that worker. `jabar/status` exposes `indexLoading`,
   `startupState`, and `startupError`. Index-dependent requests arriving during
   startup wait for an available generation, subject to the bounded queue and
   client timeout. Definition requests can use the checked SQLite cache first;
   if no usable index is found, requests fail rather than return empty results.
2. Cached sessions now avoid the recursive `bazel-bin` watch and use bounded
   periodic reconciliation. Add a watch on a small build-published manifest or
   generation pointer, or an explicit refresh trigger, to reduce detection
   latency for external builds. A watcher overflow/error must mark the index
   unverified and schedule a scan.
3. Startup cache decode, cold shard loading, optional `index.auto` build,
   watcher setup, refresh scans, and cache writes run on workers. Completed
   generations return to the event loop for publication. Startup cannot overlap
   an explicit load or refresh, and stale or cancelled results are discarded.
4. Rapid refresh changes are coalesced and progress/errors are reported. Add
   rate limiting for repeated failures and expose cache age. Keep the prior
   index while refreshing when its provenance still matches. Measure peak RSS
   while old and new snapshots coexist. A refresh that fails or never runs does
   not impose a bound on staleness.

## Serialization decision

Benchmark at least two formats on the same representative shard set:

| Format | Expected tradeoff |
| --- | --- |
| Whole built index | Larger file and coupling to internal maps; avoids rebuilding them on load. |
| Value snapshot (`definitions`, `references`, `occurrences`, symbol names, shard metadata) | Smaller file; reconstructs maps for millions of entries and may allocate heavily. |

Record serialized bytes, write time, warm and cold read time, map rebuild time,
peak and steady RSS, and query parity with the shard-built index. Choose only
after measuring; the snapshot is not assumed to take seconds or half the space.
Version the format and preserve a safe fallback to shards. Test corruption,
partial writes, stale generations, same-HEAD rebuilds, output-base changes,
branch switches, and a refresh finishing after a newer generation.

## Completion criteria

Run the protocol in
[`docs/monolith-measurements.md`](monolith-measurements.md), including its
cache-state definitions, phase timings, peak/steady RSS collection, response
probes during reload, normalized response comparisons, raw artifacts, and
acceptance gates. Accept the cache only when the warm path meets those gates and
produces the same answers as a fresh shard load. `docs/monolith-roadmap.md`
tracks the other requirements for large repositories.

**Status:** the first implementation persists the complete built index with a
versioned MessagePack snapshot, checksum, configuration/HEAD key, exact shard
metadata, atomic generation pointer, and bounded old-generation cleanup. A hit
loads before scanning `bazel-bin`; reconciliation and reload run on worker
threads, cached sessions avoid a recursive output-tree watcher, and
`jabar/status` distinguishes a cache hit from verified shard metadata. Cache
format version 2 stores each reference as a compact row and interns its file
path instead of serializing an owned symbol and path for every reference. The
surrounding map supplies the symbol. Cache reads validate the path ids before
publishing the index, and version 1 snapshots fall back to shard loading rather
than being converted in memory. Benchmark events record snapshot bytes,
reference/occurrence counts, and distinct reference paths on cache hits.

The version 2 layout still uses streaming MessagePack. It is an incremental
reduction in bytes, allocations, and resident state ahead of any mmap or lazy
format decision. Cache misses still scan and decode serially inside the startup
worker. Version 2 has initial representative-monolith measurements; the required
repetitions, refresh workloads, normalized query-response comparison,
source-build freshness, indexing coverage, and CI distribution work remain open.

The current cache version is 4. It invalidates snapshots produced before the
loader supported SCIP's typed occurrence and enclosing ranges, which scip-java
0.13.1 emits. Older loaders could silently omit those occurrences. The loader
now prefers typed ranges and falls back to legacy packed ranges; a rejected
snapshot is rebuilt from the original shards. The v2 measurements above remain
historical and have not been rerun for v4.
