# Built-index cache for large Bazel workspaces

## Current path and observed cost

After answering LSP `initialize`, one startup worker resolves the output tree
and checks the SQLite navigation generation. A miss falls back to the keyed
built-index snapshot. If neither cache is usable, the validated-shard fallback stats the tree, reads every `.scip`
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

## Primary navigation backend

Bazel navigation uses immutable SQLite segments under
`.jabar/index/definitions/`. Manifest version 8 and SQLite schema version 5
replace the earlier layouts. The recovery snapshot remains at version 4.

Each segment covers a consecutive range in the sorted SCIP shard list.
The builder aims for 256 MiB of input per segment and never splits a shard.
It loads one range at a time, interns reference paths within the range,
and uses LZ4 for payloads of at least 256 bytes when compression saves space.
A very large individual shard can still set peak build memory.

A warm start validates the manifest checksum, workspace, output tree,
configuration, HEAD and recorded shard sizes and modification times.
At publication each SQLite file receives a SHA-256 digest. On Unix Jabar
reuses that digest when the device, inode, length, mtime and ctime match.
It hashes changed files and uses full hashing on platforms without these
identity checks. This fast path assumes a trusted local filesystem. Silent
corruption that preserves all metadata can go undetected. A background
scan checks for newly added shards before `shardsVerified` becomes true.
Only a build can establish whether sources and shards agree.

During refresh Jabar compares the ordered shard metadata for each range,
hard-links unchanged segments and rebuilds changed ranges. A failed hard
link falls back to a verified copy. Publication checks the complete shard
list again and replaces `CURRENT` atomically. Existing readers retain their
connections. Refresh still scans the shard tree and checks declaration paths
for overlap across segments. Duplicate sites are excluded from search totals.
Equal-range cursor ties use the earliest symbol occurrence across all runs.

The server can use a full snapshot during migration. Explicit index loads
and hand-dropped shard directories continue to use memory.

`jabar/status` reports `indexBackend` (`sqlite`, `memory`, `native`, or `none`).
`indexLoaded` includes the native backend during compiler startup. The legacy
`definitionIndexLoaded` flag indicates that SQLite is active.

Per-file occurrences and per-segment references use local dictionaries.
Separate rows store declaration metadata, file outlines and implementors.
Workspace search lazily loads folded names and declaration IDs. It counts all
matches and merges ranked candidates from each segment. The existing
handlers merge live edits, convert positions and rank results. Broad searches
still scan all names. Each reference page decodes the symbol's full posting
list, so high fan-out symbols need separate latency and memory measurements.

### Reproduce the offline comparison

Use the same trusted snapshot, manifest and shard root throughout the
comparison. Output directories must be new. The example reads the snapshot
header but does not validate its original checksum. Use a separate copy of
the shard tree when testing a change.

```sh
cargo build --release --locked -p symbol-index --example navigation_bench
bench=target/release/examples/navigation_bench
"$bench" --segments BASE MANIFEST SHARD_ROOT
"$bench" --compare SNAPSHOT BASE RetryPolicy checkNotNull
"$bench" --read BASE RetryPolicy checkNotNull
"$bench" --refresh UPDATED MANIFEST CHANGED_SHARD_ROOT BASE
```

On one macOS arm64 run with 10,377 shards, 11,530,746 definitions and
153,463,745 references, the 66 segments occupied 17,570,316,288 bytes.
The prior layout occupied 40,533,573,632 bytes. Building directly from
shards took 194.6 seconds. Replacing one shard with an identical copy
with a new timestamp reused 65 segments and wrote 259,145,728 bytes
in 5.23 seconds including scanning an isolated tree containing just the
shards. Three sampled searches against the updated index matched the
snapshot totals and top results, including checks of 114 sites, 16,411
references and 25,773 implementations. These are individual measurements.
A full Bazel output tree may take considerably longer to traverse.

### CLI smoke test

An isolated workspace mirrored all 10,377 SCIP files through symlinks.
Adding a synthetic class and replacing it twice produced the new symbol
and removed each prior name. Each refresh reused 65 of 66 segments and
wrote 58,867,712 bytes. Reconciliation took 3.78–4.02 seconds including
the first query and status polling.

With the additional shard present, three fresh release CLI daemons per
operation answered the first definition in 0.28–0.69 seconds and the first
workspace search in 0.71–0.76 seconds. Each invocation included daemon
startup against a warm filesystem cache. The first response can precede
the background scan for new shards. This sample does not establish p95
latency or cold-filesystem performance.

### Historical definition-only measurements

With the original definition-cache layout, one macOS arm64 Core smoke test
with 10,377 shards found that the first definition
cache was published 329 seconds after process start and occupied approximately
15 GiB. A subsequent session answered a definition request after 29.1 seconds,
while the full index was still loading. The cache checked its recorded shard
files, but the full shard-tree reconciliation had not completed. This is a
single run, not a startup guarantee; full-file hashing and I/O contention still
make the fast path substantial on this corpus.

The earlier compact cache format stored one packed occurrence list per file, integer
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
   validate SQLite, then try `index.bin` on a miss. A double miss uses
   shard discovery on that worker. `jabar/status` exposes `indexLoading`,
   `startupState`, and `startupError`. Index-dependent requests arriving during
   startup wait for their backend, subject to the bounded queue and
   client timeout. In hybrid and auto modes a separate source worker publishes
   declarations while the compiler loads. Outlines can parse a file directly.
   Requests that need an unavailable backend fail explicitly.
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

The current in-memory snapshot version is 4. It invalidates snapshots produced before the
loader supported SCIP's typed occurrence and enclosing ranges, which scip-java
0.13.1 emits. Older loaders could silently omit those occurrences. The loader
now prefers typed ranges and falls back to legacy packed ranges; a rejected
snapshot is rebuilt from the original shards. The v2 measurements above remain
historical and have not been rerun for v4.

## Format versions and compiler input records

The SQLite definition format is version 7, and the snapshot and definition
cache versions are 5 and 10. Existing caches rebuild once. Occurrence roles
are stored so same-range selection is deterministic across backends.
`observations-v1.sqlite` gains `compiler_inputs_v1` and
`compiler_input_scans_v1`, written with the first observation of a shard
generation in the same transaction.
