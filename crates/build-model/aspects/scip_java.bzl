# Derived from scip-code/scip-java at commit 0e47f47c4aebf47ce7f739eb51fa50938f3356d5.
# Modified by Jabar in 2026 to index targets whose sources are entirely .srcjar files
# and to record the digests of the source files the compiler action was given
# (see `<name>.scip-inputs.json` below).

"""
Bazel aspect to run scip-java against a Java Bazel codebase.

You can optionally commit this file into your git repository, gitignore it, or
just delete it. When you run `scip-java index` in a Bazel codebase, this file
will get re-created and the command will error if the file already exists but with
different contents.

This aspect is needed for scip-java to inspect the structure of the Bazel build
and register actions to index all java_library/java_test/java_binary targets.
The result of running this aspect is that your bazel-bin/ directory will contain
many *.scip (https://github.com/scip-code/scip) files.
These files encode information about which symbols are referenced from which
locations in your source code.

Use the command below to merge all of these SCIP files into a single index.
The `*.scip-targetroot` directories are excluded because they contain
intermediate per-source shards that are already aggregated into the sibling
`<target>.scip` files:

    find bazel-bin/ -type f -name '*.scip' -not -path '*.scip-targetroot/*' | xargs cat > index.scip

Use `src code-intel upload` to upload the unified SCIP file to Sourcegraph:

    npm install -g @sourcegraph/src
    export SRC_ENDPOINT=SOURCEGRAPH_URL
    export SRC_ACCESS_TOKEN=TOKEN_VALUE
    src login # confirm you are correctly authenticated
    src code-intel upload -file=index.scip

Example command to run this aspect directly:

    bazel build //... --aspects path/to/scip_java.bzl%scip_java_aspect --output_groups=scip --define=scip_java_binary=$(which scip-java) --define=java_home=$JAVA_HOME

To learn more about aspects: https://bazel.build/extending/aspects
"""

load("@rules_java//java/common:java_info.bzl", "JavaInfo")

# BEGIN INDEX SCRIPT
_INDEX_SCRIPT = r"""set -eu
scip_java="$1"; targetroot="$2"; config="$3"; output="$4"; manifest="$5"
list="$6"; target_json="$7"; configuration_json="$8"
digest() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The sources are hashed here, inside the indexing action, before the compiler
# starts and again after it finishes. A file whose two digests differ was saved
# while the compiler could have been reading it, so nobody can say which bytes
# the shard describes; it is left out and stays unverified.
: > "$work/before"
while IFS= read -r src; do
  [ -n "$src" ] || continue
  if d=$(digest "$src" 2>/dev/null); then printf '%s %s\n' "$d" "$src" >> "$work/before"; fi
done < "$list"
"$scip_java" index --no-cleanup --aggregate.allow-empty-index --targetroot "$PWD/$targetroot" --scip-config "$PWD/$config" --output "$PWD/$output"
shard=$(digest "$output")
{
  printf '{"schemaVersion":1,"shardIdentity":{"algorithm":"sha256","digest":"%s"},"target":%s,"configurationId":%s,"indexer":"scip-java","documents":[' "$shard" "$target_json" "$configuration_json"
  sep=''
  while IFS= read -r line; do
    want=${line%% *}
    src=${line#* }
    now=$(digest "$src" 2>/dev/null) || continue
    [ "$now" = "$want" ] || continue
    printf '%s{"path":"%s","algorithm":"sha256","compilerInputDigest":"%s","origin":"compiler_action_input"}' "$sep" "$src" "$want"
    sep=','
  done < "$work/before"
  printf ']}\n'
} > "$manifest"
"""
# END INDEX SCRIPT

def _plain_path(path):
    # The script writes paths into JSON without escaping, so a path that would
    # need escaping is simply not fingerprinted.
    for bad in ["\"", "\\", "\n", "\r", "\t"]:
        if bad in path:
            return False
    return True

def _scip_java(target, ctx):
    if JavaInfo not in target or not hasattr(ctx.rule.attr, "srcs"):
        return None

    javac_action = None
    for a in target.actions:
        if a.mnemonic == "Javac":
            javac_action = a
            break

    if not javac_action:
        return None

    info = target[JavaInfo]
    compilation = info.compilation_info
    annotations = info.annotation_processing

    source_files = []
    source_files_as_inputs = []
    source_jars = []
    for src in ctx.rule.files.srcs:
        if src.path.endswith(".java"):
            source_files.append(src.path)
            if src.is_source and _plain_path(src.path) and not src.path.startswith("external/") and not src.path.startswith("../"):
                source_files_as_inputs.append(src)
        elif src.path.endswith(".srcjar"):
            source_jars.append(src)

    # A generated target may consist entirely of source jars. Those still need
    # to be extracted and indexed; only a target with neither form is empty.
    if len(source_files) == 0 and len(source_jars) == 0:
        return None

    output_dir = []

    for source_jar in source_jars:
        dir = ctx.actions.declare_directory(ctx.label.name + ".extracted_srcjar/" + source_jar.short_path)
        output_dir.append(dir)

        ctx.actions.run_shell(
            inputs = javac_action.inputs,
            outputs = [dir],
            mnemonic = "ExtractSourceJars",
            command = """
                [ "$(unzip -q -l {input_file} | wc -l)" -eq 0 ] || unzip {input_file} -d {output_dir}
            """.format(
                output_dir = dir.path,
                input_file = source_jar.path,
            ),
            progress_message = "Extracting source jar {jar}".format(jar = source_jar.path),
        )

        source_files.append(dir.path)

    classpath = [j.path for j in compilation.compilation_classpath.to_list()]
    bootclasspath = [j.path for j in compilation.boot_classpath]

    processorpath = []
    processors = []
    if annotations and annotations.enabled:
        processorpath += [j.path for j in annotations.processor_classpath.to_list()]
        processors = annotations.processor_classnames

    raw_options = compilation.javac_options
    if hasattr(raw_options, "to_list"):
        raw_options = raw_options.to_list()

    launcher_javac_flags = []
    compiler_javac_flags = []
    for raw in raw_options:
        for value in ctx.tokenize(raw):
            if not value:
                continue
            if value.startswith("-J"):
                launcher_javac_flags.append(value)
            else:
                compiler_javac_flags.append(value)

    build_config = struct(**{
        "javaHome": ctx.var["java_home"],
        "classpath": classpath,
        "sourceFiles": source_files,
        "javacOptions": compiler_javac_flags,
        "jvmOptions": launcher_javac_flags,
        "processors": processors,
        "processorpath": processorpath,
        "bootclasspath": bootclasspath,
        "reportWarningOnEmptyIndex": False,
    })
    build_config_path = ctx.actions.declare_file(ctx.label.name + ".scip.json")

    scip_output = ctx.actions.declare_file(ctx.label.name + ".scip")
    targetroot = ctx.actions.declare_directory(ctx.label.name + ".scip-targetroot")
    ctx.actions.write(
        output = build_config_path,
        content = json.encode(build_config),
    )

    deps = [javac_action.inputs, annotations.processor_classpath]

    manifest = ctx.actions.declare_file(ctx.label.name + ".scip-inputs.json")
    script = ctx.actions.declare_file(ctx.label.name + ".scip-index.sh")
    source_list = ctx.actions.declare_file(ctx.label.name + ".scip-sources.txt")
    ctx.actions.write(output = script, content = _INDEX_SCRIPT)
    ctx.actions.write(
        output = source_list,
        content = "".join([src.path + "\n" for src in source_files_as_inputs]),
    )

    # The action runs in the execroot (sandboxed or not), so bazel-out paths
    # resolve directly. The indexing and the recording of its inputs are one
    # action on purpose: see _INDEX_SCRIPT.
    ctx.actions.run_shell(
        command = "sh \"$@\"",
        arguments = [
            script.path,
            ctx.var["scip_java_binary"],
            targetroot.path,
            build_config_path.path,
            scip_output.path,
            manifest.path,
            source_list.path,
            json.encode(str(ctx.label)),
            json.encode(ctx.bin_dir.path),
        ],
        env = {
            "JAVA_HOME": ctx.var["java_home"],
            "NO_PROGRESS_BAR": "true",
        },
        mnemonic = "ScipJavaIndex",
        inputs = depset([build_config_path, script, source_list] + output_dir, transitive = deps),
        outputs = [scip_output, targetroot, manifest],
    )
    return [scip_output, manifest]

def _scip_java_aspect(target, ctx):
    outputs = _scip_java(target, ctx)
    if not outputs:
        return []
    return [OutputGroupInfo(scip = outputs)]

scip_java_aspect = aspect(
    _scip_java_aspect,
)

def _scip_java_impl(ctx):
    output = ctx.attr.compilation[OutputGroupInfo]
    return [
        OutputGroupInfo(scip = output.scip),
        DefaultInfo(files = output.scip),
    ]

scip_java = rule(
    implementation = _scip_java_impl,
    attrs = {"compilation": attr.label(aspects = [scip_java_aspect])},
)
