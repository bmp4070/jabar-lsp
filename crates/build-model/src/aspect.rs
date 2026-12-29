//! Running the SCIP aspect to produce an index.
//!
//! Bazel loads an aspect by label, so the `.bzl` file has to live inside the
//! workspace being indexed. jabar ships the file (see `aspects/`) and writes it
//! into `.jabar/aspects/` on demand — a directory named for its owner, so it is
//! obvious what wrote it and safe to delete.
//!
//! The upstream aspect writes outputs within Bazel's execroot. A workspace
//! does not need a prior build or a `bazel-out` convenience symlink.

use std::process::Command;

use paths::{AbsPath, AbsPathBuf, Utf8Path, Utf8PathBuf};

use crate::bazel::BazelError;

/// The aspect source, shipped in the binary so there is nothing to install.
const ASPECT_SOURCE: &str = include_str!("../aspects/scip_java.bzl");

/// Where the aspect is written inside the workspace, relative to its root.
const ASPECT_DIR: &str = ".jabar/aspects";
const ASPECT_LABEL: &str = "//.jabar/aspects:scip_java.bzl%scip_java_aspect";

/// What to index and how.
#[derive(Clone, Debug)]
pub struct AspectConfig {
    /// Target pattern to index.
    ///
    /// The server configuration defaults to `//...` so a small repository works
    /// without configuration. Large repositories should narrow the pattern to
    /// avoid broken, credentialed, or locally unsupported targets.
    pub targets: Vec<String>,
    /// Absolute path to the `scip-java` binary.
    pub scip_java: Utf8PathBuf,
    /// `JAVA_HOME` for the indexer, which requires it explicitly.
    pub java_home: Utf8PathBuf,
}

/// Installs and runs the aspect.
pub struct AspectRunner<'a> {
    workspace_root: &'a AbsPath,
    program: &'a str,
    output_base: Option<&'a Utf8Path>,
}

impl<'a> AspectRunner<'a> {
    pub fn new(
        workspace_root: &'a AbsPath,
        program: &'a str,
        output_base: Option<&'a Utf8Path>,
    ) -> AspectRunner<'a> {
        AspectRunner { workspace_root, program, output_base }
    }

    /// Writes the aspect into the workspace, returning whether anything changed.
    ///
    /// Rewritten whenever it differs, so upgrading jabar upgrades the aspect
    /// rather than silently running an old one against a new server.
    pub fn install(&self) -> std::io::Result<bool> {
        let root = std::path::Path::new(self.workspace_root.as_str());
        let dir = paths::workspace::directory(root, ASPECT_DIR)?;
        let mut changed = false;
        for (name, content) in [
            ("scip_java.bzl", ASPECT_SOURCE),
            ("BUILD.bazel", "exports_files([\"scip_java.bzl\"])\n"),
        ] {
            let path = paths::workspace::checked_path(&dir, std::path::Path::new(name))?;
            if std::fs::read_to_string(&path).is_ok_and(|s| s == content) {
                continue;
            }
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            std::io::Write::write_all(&mut file, content.as_bytes())?;
            file.persist(path)?;
            changed = true;
        }
        Ok(changed)
    }

    /// Builds the SCIP output group, producing one shard per Java target.
    ///
    /// Returns the directory the shards landed in.
    pub fn run(&self, config: &AspectConfig) -> Result<AbsPathBuf, AspectError> {
        let bazel_bin = self.workspace_root.join("bazel-bin");
        self.install().map_err(AspectError::Install)?;

        let mut args: Vec<String> = Vec::new();
        if let Some(base) = self.output_base {
            // A startup option: bazel rejects it after the command.
            args.push(format!("--output_base={base}"));
        }
        args.push("build".to_owned());
        args.extend(config.targets.iter().cloned());
        args.extend([
            format!("--aspects={ASPECT_LABEL}"),
            "--output_groups=scip".to_owned(),
            // A repo of any size has targets that will not build here. Indexing
            // the ones that do beats indexing none.
            "--keep_going".to_owned(),
            "--noshow_progress".to_owned(),
            format!("--define=java_home={}", config.java_home),
            format!("--define=scip_java_binary={}", config.scip_java),
        ]);

        let events = tempfile::NamedTempFile::new().map_err(AspectError::Install)?;
        args.push(format!("--build_event_json_file={}", events.path().display()));
        tracing::info!(targets = ?config.targets, "running the SCIP aspect");
        let output = self.run_once(&args)?;

        let code = output.status.code();
        let report = crate::BuildCoverage::read(
            std::io::BufReader::new(events.as_file()),
            &config.targets,
            code,
        );
        let persist = || -> std::io::Result<()> {
            let dir = paths::workspace::directory(
                std::path::Path::new(self.workspace_root.as_str()),
                ".jabar/index",
            )?;
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            serde_json::to_writer(&mut file, &report)?;
            file.persist(dir.join("coverage-v1.json"))?;
            Ok(())
        };
        if let Err(err) = persist() {
            tracing::warn!(%err,"could not persist build coverage");
        }
        // Exit 3 is `--keep_going`'s "finished, but something did not build",
        // which is the expected outcome on a repo with targets we cannot
        // compile. Anything else that failed is a real failure.
        if !output.status.success() && code != Some(3) {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AspectError::Bazel(BazelError::CommandFailed { args, code, stderr }));
        }
        if code == Some(3) {
            tracing::info!("some targets did not build; indexing what did");
        }
        Ok(bazel_bin)
    }

    /// Runs the aspect.
    fn run_once(&self, args: &[String]) -> Result<std::process::Output, AspectError> {
        Command::new(self.program)
            .args(args)
            .current_dir(self.workspace_root.as_str())
            .output()
            .map_err(|source| {
                AspectError::Bazel(BazelError::Spawn { program: self.program.to_owned(), source })
            })
    }
}

#[derive(Debug)]
pub enum AspectError {
    Install(std::io::Error),
    Bazel(BazelError),
}

impl std::fmt::Display for AspectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AspectError::Install(err) => write!(f, "could not write the aspect: {err}"),
            AspectError::Bazel(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for AspectError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(dir: &tempfile::TempDir) -> AbsPathBuf {
        AbsPathBuf::try_from(dir.path().to_str().expect("utf-8 temp path"))
            .expect("temp dirs are absolute")
    }

    #[test]
    fn installing_writes_the_aspect_and_its_build_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = root(&dir);
        let runner = AspectRunner::new(&root, "bazel", None);

        assert!(runner.install().expect("install"), "first install writes");
        let aspect = dir.path().join(".jabar/aspects/scip_java.bzl");
        assert!(aspect.exists());
        assert!(dir.path().join(".jabar/aspects/BUILD.bazel").exists());
        // The shipped source, not a stub.
        let written = std::fs::read_to_string(&aspect).expect("read");
        assert!(written.contains("scip_java_aspect"), "wrote the real aspect");
        assert!(written.contains("--aggregate.allow-empty-index"), "upstream aspect");
    }

    #[cfg(unix)]
    #[test]
    fn aspect_install_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = root(&dir);
        let runner = AspectRunner::new(&root, "bazel", None);
        let dest = dir.path().join("outside");
        std::fs::write(&dest, "keep").unwrap();
        std::fs::create_dir_all(dir.path().join(ASPECT_DIR)).unwrap();
        std::os::unix::fs::symlink(&dest, dir.path().join(ASPECT_DIR).join("scip_java.bzl"))
            .unwrap();
        assert!(runner.install().is_err());
        assert_eq!(std::fs::read_to_string(dest).unwrap(), "keep");
    }

    #[test]
    fn installing_twice_is_a_no_op() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = root(&dir);
        let runner = AspectRunner::new(&root, "bazel", None);
        assert!(runner.install().expect("install"));
        assert!(!runner.install().expect("install"), "unchanged, so not rewritten");
    }

    #[test]
    fn a_stale_aspect_is_replaced() {
        // Upgrading jabar must upgrade the aspect, or a new server runs an old
        // one and the mismatch is silent.
        let dir = tempfile::tempdir().expect("temp dir");
        let root = root(&dir);
        let runner = AspectRunner::new(&root, "bazel", None);
        runner.install().expect("install");

        let aspect = dir.path().join(".jabar/aspects/scip_java.bzl");
        std::fs::write(&aspect, "# an older version").expect("write");
        assert!(runner.install().expect("install"), "difference is rewritten");
        assert!(std::fs::read_to_string(&aspect).unwrap().contains("scip_java_aspect"));
    }

    #[test]
    fn a_never_built_workspace_can_run_the_aspect() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = root(&dir);
        let runner = AspectRunner::new(&root, "/usr/bin/true", None);
        let config = AspectConfig {
            targets: vec!["//...".to_owned()],
            scip_java: Utf8PathBuf::from("/usr/local/bin/scip-java"),
            java_home: Utf8PathBuf::from("/usr/lib/jvm"),
        };
        runner.run(&config).expect("no preexisting symlink is required");
        assert!(dir.path().join(".jabar/aspects/scip_java.bzl").exists());
    }
}
