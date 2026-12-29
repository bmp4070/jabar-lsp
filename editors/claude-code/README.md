# jabar for Claude Code

Claude Code discovers LSP servers through plugins, so this is a small local
marketplace containing one.

## Setup

Build a version that supports `--shared` and put it on PATH before
starting Claude Code. Run these commands from the Jabar checkout.

```sh
cargo build --release --locked -p jabar-server
export PATH="$PWD/target/release:$PATH"
```

The plugin runs `jabar --shared` to reuse the workspace daemon started by
a shell client or another Claude session. The first navigation request
starts it if needed. Each client keeps its own unsaved edits.
Source-only workspaces support workspace symbols and outlines. Use
`jabar status` and `jabar coverage` from the same workspace to inspect
indexing progress. See [hybrid indexing](../../docs/hybrid-indexing.md)
for optional semantic navigation and strict CLI queries.

Then, in Claude Code:

```
/plugin marketplace add /path/to/jabar/editors/claude-code
/plugin install jabar-lsp@jabar-local
```

Restart Claude Code. Verify with `/plugin` — `jabar-lsp` should be listed and
enabled.

**Disable `jdtls-lsp` if it is on.** The official catalog ships it, it also
claims `.java`, and two servers for one extension is not a defined situation.

## Using it

Open a Bazel Java repo. By default Jabar loads existing SCIP shards from the
Bazel output tree or `.jabar/index`. Jabar can also produce shards by running
its bundled aspect when the client enables `index.auto`; that requires a
separately installed compatible `scip-java` binary on `PATH` or in
`index.scipJava`, plus `JAVA_HOME` in the environment that launches Claude. The
local Claude plugin uses Jabar's defaults, so produce the
first index manually as described below before asking Claude to use the LSP
tool, for example:

- "find the definition of ProjectCache"
- "who calls getAllProjects"
- "what does ProjectCacheImpl.getAllProjects call"
- "list the symbols in ProjectCache.java"

All nine operations the tool exposes are served: `workspaceSymbol`,
`goToDefinition`, `findReferences`, `hover`, `documentSymbol`,
`goToImplementation`, `prepareCallHierarchy`, `incomingCalls`, `outgoingCalls`.

On a large workspace, loading the index can take time after Claude starts.
Jabar holds navigation requests received during initial loading and answers
them when the index is ready. The first request still waits for loading and can
time out if the client has a shorter timeout.

## Troubleshooting

Run `jabar status` in the same workspace after a navigation request.
Check `daemonPid`, `startupState`, `indexLoaded` and `startupError`.
For missing shards see the [aspect instructions](../../crates/build-model/aspects/README.md).
For timeouts, the runtime directory and initialization options see
[the CLI guide](../../docs/codex.md). Stop an older daemon with `jabar stop`
after upgrading the binary.
