# jabar for Claude Code

Claude Code discovers LSP servers through plugins, so this is a small local
marketplace containing one.

## Setup

jabar must be findable. Install a checksum-verified release from the repository
root:

```sh
./scripts/install.sh 0.1.0
export PATH="$HOME/.local/bin:$PATH"
```

Or build it from source and put it on PATH:

```sh
cargo build --release
mkdir -p "$HOME/.local/bin"
ln -sf "$PWD/target/release/jabar" "$HOME/.local/bin/jabar"
```

…or edit `command` in `.claude-plugin/marketplace.json` to the absolute path.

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

## If nothing works

The most likely cause is no index, which is indistinguishable from a broken
server unless you look. jabar logs to stderr at startup:

```
found an index at startup dir=… shards=97 definitions=50646
```

or

```
no index found; run the SCIP aspect, then reopen or call `jabar/loadIndex`
```

The second means the aspect has not run for that workspace. Build one per
`crates/build-model/aspects/README.md`.
