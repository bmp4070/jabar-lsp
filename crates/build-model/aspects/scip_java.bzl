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
            if src.is_source and not src.path.startswith("external/") and not src.path.startswith("../"):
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

    ctx.actions.run_shell(
        # The action runs in the execroot (sandboxed or not), so bazel-out
        # paths resolve directly. Prefix them with $PWD to make them absolute,
        # which keeps them unambiguous regardless of how scip-java resolves
        # relative paths.
        command = "\"{}\" index --no-cleanup --aggregate.allow-empty-index --targetroot \"$PWD/{}\" --scip-config \"$PWD/{}\" --output \"$PWD/{}\"".format(
            ctx.var["scip_java_binary"],
            targetroot.path,
            build_config_path.path,
            scip_output.path,
        ),
        env = {
            "JAVA_HOME": ctx.var["java_home"],
            "NO_PROGRESS_BAR": "true",
        },
        mnemonic = "ScipJavaIndex",
        inputs = depset([build_config_path] + output_dir, transitive = deps),
        outputs = [scip_output, targetroot],
    )

    manifest = _inputs_manifest(ctx, scip_output, source_files_as_inputs)
    return [scip_output, manifest]

def _shell_quote(text):
    return "'" + text.replace("'", "'\\''") + "'"

def _inputs_manifest(ctx, scip_output, sources):
    """Records what the compiler was given, beside the shard it produced.

    The manifest is built from the very artifacts Bazel hands the indexing
    action, in the same build, so it describes the bytes the compiler read and
    not whatever is in the working tree afterwards. It names the exact shard by
    sha256, so a shard rebuilt without it cannot inherit an old manifest.

    Only checked-in sources of the main repository are listed. Generated files,
    extracted source jars and external repositories have no workspace path to
    compare against, so their documents are left unfingerprinted and stay
    unverified. A document compiled by several targets appears in several
    manifests; Jabar reports disagreement between them as a conflict.
    """
    manifest = ctx.actions.declare_file(ctx.label.name + ".scip-inputs.json")
    script = ctx.actions.declare_file(ctx.label.name + ".scip-inputs.sh")
    lines = [
        "set -eu",
        "digest() { if command -v sha256sum >/dev/null 2>&1; then sha256sum \"$1\" | cut -d' ' -f1; else shasum -a 256 \"$1\" | cut -d' ' -f1; fi; }",
        "shard=$(digest \"$1\")",
        "{",
        "printf '{\"schemaVersion\":1,\"shardIdentity\":{\"algorithm\":\"sha256\",\"digest\":\"%s\"},\"target\":%s,\"configurationId\":%s,\"indexer\":\"scip-java\",\"documents\":[' \"$shard\" " +
        _shell_quote(json.encode(str(ctx.label))) + " " + _shell_quote(json.encode(ctx.bin_dir.path)),
        "sep=''",
    ]
    for src in sources:
        lines.append("d=$(digest {path}); printf '%s{{\"path\":%s,\"algorithm\":\"sha256\",\"compilerInputDigest\":\"%s\",\"origin\":\"compiler_action_input\"}}' \"$sep\" {encoded} \"$d\"; sep=','".format(
            path = _shell_quote(src.path),
            encoded = _shell_quote(json.encode(src.path)),
        ))
    lines.append("printf ']}\\n'")
    lines.append("} > \"$2\"")
    ctx.actions.write(output = script, content = "\n".join(lines) + "\n")
    ctx.actions.run_shell(
        command = "sh \"$1\" \"$2\" \"$3\"",
        arguments = [script.path, scip_output.path, manifest.path],
        inputs = [script, scip_output] + sources,
        outputs = [manifest],
        mnemonic = "ScipJavaInputs",
        progress_message = "Recording compiler inputs for {label}".format(label = ctx.label),
    )
    return manifest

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
