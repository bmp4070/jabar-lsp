# Hybrid Java navigation

A fresh checkout can answer declaration queries without a JDK, Bazel or SCIP.
An agent can inspect the available evidence before deciding how to use it.

```sh
jabar symbol PaymentService --extended
jabar outline src/main/java/PaymentService.java --extended
jabar status
jabar coverage
```

## Indexing modes

| Mode | Behavior |
| --- | --- |
| `auto` | Default. Discover SCIP and supplement it with Java declarations. Fall back to declarations when no shards are available. |
| `native` | Index source only. Skip Bazel discovery and automatic builds. |
| `scip` | Require an existing or explicitly built compiler index. |
| `hybrid` | Enable both backends and serve native declarations as soon as the first batch commits. |

Use `jabar start --mode native` or set `index.mode` in initialization options.
The first launcher selects the mode for the shared daemon. Stop the daemon
before changing it. Only `index.auto=true` authorizes a startup build.
`jabar reindex --target //java/com/acme/core:core` explicitly schedules a
Bazel build. `jabar reindex --file src/Service.java` prioritizes a local Java
file. Both return scheduling acknowledgments. Check status for progress.

## Queries during startup and rescans

Hybrid and auto start source discovery alongside compiler loading. An outline
can use the open buffer or workspace file immediately. Auto gives the compiler
up to 150 ms to supply a mixed first symbol page. During a longer startup,
`indexLoaded` can be true and `startupState` can still be `loading`. Check
`indexBackend` for `sqlite` or `memory` when you need compiler results.
Compiler-dependent operations and requests with `requireCompiler` or
`requireSemantic` wait for compiler startup to finish. An early declaration
page has partial coverage. A change of generation can expire its cursor.

`native.initialScanComplete` records whether discovery has finished at least
once for the configured source selection. A first scan can return
`index_loading` for a missing symbol. During later scans the same query
returns `no_match` with `freshness: checking` and partial coverage. This
describes the published declarations and cannot establish repository-wide
absence. Changing the include or exclude rules resets the completion marker.

## Evidence and pagination

Standard LSP methods retain their original response types. The CLI keeps
the legacy shapes for unflagged commands. Use `--extended` or `jabar explain`
for schema version 1. The LSP equivalent is `jabar/query` with an
`operation` and the usual LSP parameters.

```json
{"operation":"symbol","query":"Service","limit":25}
```

| Field | Meaning |
| --- | --- |
| `status` | `resolved`, `no_match`, `unresolved`, `stale`, `file_not_indexed`, `index_loading`, `index_unavailable` or `unsupported`. |
| `backends`, `resolution` | Compiler evidence, native semantic analysis or syntactic declarations. Mixed declaration queries also identify the backend on each result. |
| `freshness` | Evidence about the source contents. A verified shard list can still have unknown source freshness. |
| `coverage` | Scope and completeness. A partial or unknown scope cannot establish repository-wide absence. |
| `generation` | Opaque identifier for the daemon's query state. |
| `total`, `returned` | Known matching population and page length. An unresolved symbol can have a null total. |
| `truncated`, `nextCursor` | Whether another page is available and the token to request it. |
| `staleResultsSuppressed` | Excluded compiler references from changed files. |
| `warnings`, `results` | Limitations and the navigation results. |

Pass `--cursor TOKEN` with the same operation and filters. A changed query
or replaced generation expires the token. Restart from the first page.
Use `--all` to collect pages in one CLI invocation. The CLI buffers the
result, so use individual pages for broad searches. Legacy references use
a JSON cursor. Use `--extended` consistently throughout a query.

```sh
jabar callers src/Service.java 42 15 --limit 25
jabar references src/Service.java 42 15 --all --require-fresh --require-complete --require-compiler
```

Strict flags also include `--require-semantic`. The CLI returns exit code 2
and a structured failure when a requirement cannot be established or a cursor
expires. Externally supplied SCIP has unknown source provenance. Strict
compiler freshness and complete target coverage therefore fail closed.

## Source discovery and invalidation

A single background worker walks Java files using repository ignore rules.
It excludes symlinks, Git metadata, Jabar caches, dependency directories and
common build outputs by default. Set `index.native.include` and
`index.native.exclude` to workspace-relative glob lists. Explicit includes
can opt into generated directories. The worker publishes batches of 32
files into SQLite under `.jabar/index/native`. It reuses declarations by
SHA-256 content hash, checks metadata every two seconds and repeats content
verification every 30 seconds. It skips files above 8 MiB. Progress includes
the number of skipped files. Tree-sitter recovers declarations from incomplete
files and reuses a bounded active syntax tree across edits.

The SQLite compiler cache now stores a path ID with each name. Jabar checks
matching paths before counting and paging. Existing definition caches rebuild
once on the new format. The source reader rejects symlinked paths, non-regular
files and oversized inputs. Cache pointers and manifests have separate size
limits, and cache cleanup preserves unrelated files.

SCIP observations are stored separately by shard generation. A hash taken
on first observation detects subsequent changes, including across restarts.
It cannot establish what the compiler saw. Missing sources at first observation
remain unknown. The server checks reference origins before ranking and counting.
A changed file can also invalidate consumers in other files. Cross-file
dependency invalidation and generation-time source manifests remain open.

The Bazel aspect runner captures build events and persists the most recent
report at `.jabar/index/coverage-v1.json`. The report records output paths,
failed and skipped labels and the build exit code. Output events alone cannot
prove that all targets were enumerated or that every output was loaded.
`jabar coverage --failed`, `--unindexed` and `--target //java/...` filter the
reported events. Test classification is unavailable.

## Optional semantics

The normal workspace uses Rust 1.97.1. The experimental compiler requires
Rust 1.100.1. Build the same binary with the opt-in feature and select
`ristretto` in the daemon configuration.

```sh
cargo +1.100.1 build --locked -p jabar-server --features native-semantic
```

```json
{"index":{"mode":"hybrid","native":{"semanticEngine":"ristretto"}}}
```

The worker currently analyzes up to 512 files and 4 MiB of source in path
order. These are input limits. Compiler heap use can exceed those limits.
The experimental backend supports definitions, references and hover with
system libraries disabled. It reports scope and diagnostic counts. Unsaved
buffers stay private. A changed buffer can leave semantic queries pending
until saved. Large workspaces need target-aware selection, classpath discovery,
eviction and validation against generated sources before default enablement.

## Validation and decisions

The starting revision was `976d1cc`. The reproducible tests live in
`crates/jabar-server/tests/cli.rs`, `crates/overlay/src/lib.rs`,
`crates/build-model/src/coverage.rs` and `crates/symbol-index/tests/fixture.rs`.
The isolated compiler experiment lives in `tools/ristretto-eval`.

The measurements below used debug builds on an Apple M3 Pro with 12 cores
and 36 GB of RAM. The synthetic corpus has 104 Java files and one SCIP shard.
One cold CLI reference request took 720 ms before these changes and 860 ms
afterward. Warm medians include process startup and IPC. Each run used ten
requests per operation. The extra file reads are visible in the timings.

| Operation | Baseline | Hybrid |
| --- | ---: | ---: |
| Symbol search | 8.3 ms | 13.1 ms |
| Incoming calls | 16.9 ms | 26.2 ms |
| References | 8.7 ms | 12.7 ms |

The baseline reported 103 removed calls and zero newly added calls after
restart. The updated server suppresses all 103 stale references. The optional
compiler resolved the added call in the cross-file edit test.

Ristretto 0.37.0 found two references to Clock.nowMillis, zero to the
SystemClock implementation and 30 to Preconditions.checkNotNull across
15 files. Deleting one invocation reduced the count to one. Both primitive
overloads resolved correctly. The 26-file fixture generated 178 diagnostics
with the default classpath disabled. The incomplete method retained the
class outline. The flexible constructor example produced zero diagnostics
while Tree-sitter reported a syntax error.

The following measurements used one process per input size, adding independent
synthetic classes to the 26-file fixture. Peak RSS includes the complete
experiment. These results motivated the opt-in compiler and small input scope.

| Files | Initial analysis | One edit | Peak RSS |
| ---: | ---: | ---: | ---: |
| 26 | 11.3 ms | 4.2 ms | 17 MiB |
| 1,026 | 20.0 ms | 15.1 ms | 59 MiB |
| 5,026 | 80.3 ms | 64.6 ms | 206 MiB |

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked -- --show-output
cargo +1.100.1 test -p jabar-server --features native-semantic --locked
cargo +1.100.1 run --manifest-path tools/ristretto-eval/Cargo.toml --locked -- 0
```

For the golden suite set `JABAR_SCIP_DIR` to the fixture's generated
`bazel-bin` and `JABAR_FIXTURE_DIR` to the fixture root. Without these
inputs the tests print their skip reasons with `--show-output`. The local
validation used all 11 generated shards and ran the nine Bazel tests and
16 SCIP golden assertions. The JDK test resolves the type at its source
position so the test works across compiler versions.

These measurements cover one machine and a small fixture. Representative
monolith tests, ECJ builds, release-platform checks, high-fan-out memory
bounds, build-time fingerprints and complete target accounting remain
release gates. The current extended symbol query retrieves a growing prefix
for later pages. It needs a bounded seek implementation at monolith scale.
