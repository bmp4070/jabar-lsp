# Using Jabar from Codex

Codex can run Jabar as a shell command. One process owns the Java index for
a Java workspace. Subsequent commands share its memory and return JSON on
stdout. Errors go to stderr with a nonzero exit code.

## First query

Build from the Jabar checkout on macOS or Linux. Make the binary available
to the agent, then run a query in a Java workspace.

```sh
cargo build --release --locked -p jabar-server
export PATH="$PWD/target/release:$PATH"
cd /path/to/java/workspace
jabar symbol RetryPolicy --extended
jabar status
```

The first navigation request starts one background daemon. Concurrent
clients share startup, and the next lookup starts a replacement if the
daemon exits. `status` and `stop` only address an existing daemon. Run
`jabar --help` for the complete command syntax.

Jabar walks upward to a Bazel workspace marker, `.jabar/index`, Maven or Gradle project, or Git root.
At a Git root without a marker it also checks immediate child directories for a
single workspace. Use `jabar --root DIR symbol RetryPolicy` to choose a
workspace explicitly, especially if the checkout contains several.

On a Bazel workspace, `jabar status` reports `indexBackend` as `sqlite`,
`memory`, `native` or `none`. Native syntax supports symbols and outlines. Jabar
can use an existing memory snapshot during migration. Normal refreshes
rebuild only the changed ranges of SCIP shards. Upgrading from the old definition-only cache
requires a one-time rebuild. Check `shardsVerified` separately to see whether
Jabar has reconciled the complete shard list, including new outputs.
For source edits, check `staleResultsSuppressed` and `freshness`. The
[extended contract](hybrid-indexing.md) explains when strict queries fail.

### Suggested AGENTS.md entry

```md
For Java navigation, use jabar symbol NAME to locate declarations and
jabar definition FILE LINE COLUMN or jabar references FILE LINE COLUMN
--extended --limit 20 to follow them. Copy zero-based UTF-16 positions directly from
the JSON output. Continue references with --cursor when needed. Inspect
jabar status on failure. Check source files and target coverage before
concluding that a symbol is unused.
```

## Lifecycle and configuration

| Setting | Default | Meaning |
| --- | --- | --- |
| `JABAR_TIMEOUT_SECS` | 600 | Per-command wait budget in seconds, including initial index loading. |
| `JABAR_IDLE_SECS` | 1800 | Background daemon idle timeout. Set to 0 to disable. |
| `JABAR_OPTIONS` | unset | Path to an [initialization options](configuration.md) JSON file. |
| `JABAR_RUNTIME_DIR` | private user directory under the system temporary directory | Shared command pipe, background logs and private request directories. |

The first launcher selects the daemon's configuration. Run `jabar stop`
before changing options or replacing the binary. Without explicit options,
Jabar can reuse target patterns recorded for a matching default Bazel
output tree. Executable paths come from initialization options or PATH.
Cache validation checks HEAD and the full key. Specify a custom output base
explicitly. Automatic builds are off by default. For a fresh checkout,
use source navigation or schedule a build with `jabar reindex --target`.

For manual control, `jabar start [OPTIONS.json]` prewarms the daemon.
`jabar serve [OPTIONS.json]` runs in the foreground with no default idle
timeout. Use it in a persistent terminal if your shell runner reaps child
processes. Clients must share a user account, workspace and runtime directory.

The [Claude Code plugin](../editors/claude-code/README.md) runs `jabar --shared`.
Its stdio adapter includes the client's open buffers in each request so another
session cannot see unsaved edits. The adapter conservatively treats changed
files as stale for its session. A client shutdown leaves the daemon running.
The separate `jabar --stdio` mode keeps the original standalone LSP lifecycle.

The daemon reserves two workers for outlines, definitions and hovers.
Searches and reference enumeration share a second pair of workers.
Each worker takes a workspace snapshot for each page and releases it after
the lookup. CLI and shared LSP status and reindex requests bypass both
queues, as does CLI stop. Each queue accepts up to 32 waiting requests. Retry a
queue-full response after a short delay. A client timeout ends the wait and
stops further page requests once the daemon sees the client directory
disappear. An active page can still finish in the background.

Check `startupState` and `startupError` if the index remains unavailable.
A ready index covers the loaded shards. It cannot prove that all Bazel targets
built successfully or that files edited since the build match the index.

## Query examples

For a symbol result, pass its `location.uri`, `location.range.start.line` and
`location.range.start.character` directly to positional commands. Line and
column are **zero-based**, with columns counted in UTF-16 code units.
Absolute and workspace-relative file paths also work. With Bash and jq,
this example selects the first result after an exact name check.

```bash
hit=$(jabar symbol RetryPolicy |
  jq -ce 'first(.[] | select(.name == "RetryPolicy")) | .location')
at=("$(jq -r .uri <<<"$hit")" "$(jq .range.start.line <<<"$hit")" "$(jq .range.start.character <<<"$hit")")
jabar definition "${at[@]}"
jabar hover "${at[@]}"
jabar outline "${at[0]}"
jabar implementation "${at[@]}" --limit 20
page=$(jabar references "${at[@]}" --limit 20)
jq '{total, returned, nextCursor}' <<<"$page"
if cursor=$(jq -ce '.nextCursor // empty' <<<"$page"); then
  jabar references "${at[@]}" --limit 20 --cursor "$cursor"
fi
```

Use `callers FILE LINE COLUMN` and `callees FILE LINE COLUMN` on callable
symbols. They prepare the call hierarchy automatically. A null response means
there was no callable item at the supplied position.

* References exclude declarations unless `--include-declaration` is set.
  Keep the query and this flag unchanged across pages. Pass the opaque
  `nextCursor` back until it is null. Restart on an expired cursor after a
  server restart or index replacement. Each page scans the symbol's references
  and converts only the selected locations. Ranking prioritizes the same file,
  then directory, then other files.
* Implementation pages accept `--offset` from `nextOffset`. The server still
  computes the complete list internally. Restart if the index changes.
* Both commands default to 100 results and accept `--limit` from 1 to 5,000.
  Workspace symbol search and call hierarchy keep their LSP caps.
* Native LSP clients can send optional top-level `limit` and `cursor` fields
  on `jabar/references`. The default limit there is 5,000. The existing
  `truncated` field compares this page's returned count to the full total.
  Only `nextCursor` tells you whether another page exists.

Queries execute sequentially once the index is ready. While the index
loads, waiting clients poll for readiness and other commands can inspect
status. Temporary request directories are private to the current user and
may contain unsaved source text until the request finishes.
