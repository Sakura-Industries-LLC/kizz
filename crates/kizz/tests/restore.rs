// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of output restoration from the local cache using the real Linux
//! tracer and the `kizz` binary.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: assertions and direct test helpers"
)]

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Command,
};

use kizz_store::OUTPUTS_DIR;
use tempfile::TempDir;

/// The result of a test or helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` passed to every `kizz` run.
const PATH: &str = "/usr/bin:/bin";

/// One captured run of `kizz`.
#[derive(Debug)]
struct Run {
    /// Exit status code.
    status: Option<i32>,
    /// Captured stdout.
    stdout: String,
    /// Captured stderr.
    stderr: String,
}

/// A temporary project directory paired with an isolated cache directory.
struct Project {
    /// Guard for the project directory.
    _dir: TempDir,
    /// Canonical project root.
    root: PathBuf,
    /// Guard for the cache directory.
    _cache_dir: TempDir,
    /// Canonical cache root.
    cache: PathBuf,
}

impl Project {
    /// Create a fresh project and cache directory.
    fn new() -> TestResult<Self> {
        let dir = TempDir::new()?;
        let root = fs::canonicalize(dir.path())?;
        let cache_dir = TempDir::new()?;
        let cache = fs::canonicalize(cache_dir.path())?;
        Ok(Self {
            _dir: dir,
            root,
            _cache_dir: cache_dir,
            cache,
        })
    }

    /// Write a file relative to the project root.
    fn write(
        &self,
        rel: &str,
        content: &str,
    ) -> TestResult {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Read a file relative to the project root as UTF-8.
    fn read(
        &self,
        rel: &str,
    ) -> TestResult<String> {
        Ok(fs::read_to_string(self.root.join(rel))?)
    }

    /// Run `kizz` in the project root with an isolated cache.
    fn kizz(
        &self,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .current_dir(&self.root)
            .env_clear()
            .env("KIZZ_CACHE_DIR", &self.cache)
            .env("PATH", PATH)
            .arg("--color")
            .arg("never")
            .args(args)
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Count how many output blobs currently exist under `<cache>/outputs/content/`.
    fn output_blob_count(&self) -> usize {
        count_files(&self.cache.join(OUTPUTS_DIR).join("content"))
    }
}

/// Recursively count regular files under `dir`.
fn count_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0_usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(count_files(&path));
        } else {
            total = total.saturating_add(1);
        }
    }
    total
}

#[test]
fn deleted_output_file_is_restored_without_rerunning() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "hello world\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; cat in.txt > out.sh; chmod 751 out.sh\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    assert_eq!(project.read("out.sh")?, "hello world\n");
    assert_eq!(
        fs::metadata(project.root.join("out.sh"))?
            .permissions()
            .mode()
            & 0o7777,
        0o751
    );

    // Delete the output file; the next build must restore it without re-running.
    fs::remove_file(project.root.join("out.sh"))?;
    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert!(
        second.stdout.contains("restored (1)"),
        "expected restored status in stdout:\n{}",
        second.stdout
    );
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    assert_eq!(project.read("out.sh")?, "hello world\n");
    assert_eq!(
        fs::metadata(project.root.join("out.sh"))?
            .permissions()
            .mode()
            & 0o7777,
        0o751
    );

    // `kizz why` explains that the output was restored from cache.
    let why = project.kizz(&["why"])?;
    assert_eq!(why.status, Some(0), "stderr: {}", why.stderr);
    assert!(
        why.stdout.contains("restored 1 output from cache"),
        "expected restored explanation in why output:\n{}",
        why.stdout
    );

    // A third build is a pure unchanged cache hit.
    let third = project.kizz(&["build", "build"])?;
    assert_eq!(third.status, Some(0), "stderr: {}", third.stderr);
    assert!(
        !third.stdout.contains("restored"),
        "expected pure cache hit:\n{}",
        third.stdout
    );
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    Ok(())
}

#[test]
fn modified_output_file_and_permissions_are_restored() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "original\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; cat in.txt > out.txt; chmod 644 out.txt\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("runs.log")?.lines().count(), 1);

    // Corrupt content and permissions of the output file.
    project.write("out.txt", "corrupted\n")?;
    fs::set_permissions(
        project.root.join("out.txt"),
        fs::Permissions::from_mode(0o600),
    )?;

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert!(
        second.stdout.contains("restored (1)"),
        "stdout:\n{}",
        second.stdout
    );
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    assert_eq!(project.read("out.txt")?, "original\n");
    assert_eq!(
        fs::metadata(project.root.join("out.txt"))?
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
    Ok(())
}

#[test]
fn deleted_output_directory_and_symlink_are_restored() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "payload\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; mkdir -p gen && cat in.txt > gen/data.txt && ln -s data.txt gen/latest\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("runs.log")?.lines().count(), 1);

    fs::remove_dir_all(project.root.join("gen"))?;

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert!(
        second.stdout.contains("restored"),
        "stdout:\n{}",
        second.stdout
    );
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    assert_eq!(project.read("gen/data.txt")?, "payload\n");
    assert_eq!(
        fs::read_link(project.root.join("gen/latest"))?,
        PathBuf::from("data.txt")
    );
    Ok(())
}

#[test]
fn changed_input_with_deleted_output_reruns_command() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "v1\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; cat in.txt > out.txt\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("out.txt")?, "v1\n");

    // Change the input AND delete the output: must re-run, never restore v1.
    project.write("in.txt", "v2\n")?;
    fs::remove_file(project.root.join("out.txt"))?;

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert_eq!(project.read("runs.log")?.lines().count(), 2);
    assert_eq!(project.read("out.txt")?, "v2\n");
    Ok(())
}

/// A deleted output whose blob is gone from `<cache>/outputs/`, as `kizz cache
/// clean` may leave it, is a miss and not an error: the step runs again and
/// succeeds, and its explanation is a normal one, of the changed output.
#[test]
fn a_deleted_output_whose_blob_is_gone_reruns_the_step() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "hello\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; cat in.txt > out.txt\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert!(project.output_blob_count() > 0);

    fs::remove_file(project.root.join("out.txt"))?;
    fs::remove_dir_all(project.cache.join(OUTPUTS_DIR).join("content"))?;
    assert_eq!(project.output_blob_count(), 0);

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert!(
        !second.stdout.contains("restored"),
        "expected a run, not a restore:\n{}",
        second.stdout
    );
    assert!(
        !second.stderr.contains("error"),
        "expected no error:\n{}",
        second.stderr
    );
    assert_eq!(project.read("runs.log")?.lines().count(), 2);
    assert_eq!(project.read("out.txt")?, "hello\n");

    let why = project.kizz(&["why"])?;
    assert_eq!(why.status, Some(0), "stderr: {}", why.stderr);
    assert!(
        why.stdout.contains("out.txt") && !why.stdout.contains("from cache"),
        "expected the changed output as the reason:\n{}",
        why.stdout
    );
    assert!(why.stdout.contains("    ran because:\n"), "{}", why.stdout);
    Ok(())
}

#[test]
fn read_write_file_is_never_clobbered_by_restore() -> TestResult {
    let project = Project::new()?;
    project.write("doc.txt", "hello\n")?;
    project.write(
        "kizz.md",
        "\
# Format

```starlark fmt tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; tr a-z A-Z < doc.txt > doc.tmp && mv doc.tmp doc.txt\",
    ignore=[\"runs.log\", \"doc.tmp\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("doc.txt")?, "HELLO\n");

    // User edits doc.txt; because the command read AND wrote doc.txt, it must NOT
    // restore the old HELLO\n, it must re-run on the user's new content.
    project.write("doc.txt", "world\n")?;
    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert_eq!(project.read("doc.txt")?, "WORLD\n");
    Ok(())
}

#[test]
fn downstream_consumer_stays_cached_when_upstream_output_is_restored() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "seed\n")?;
    project.write(
        "kizz.md",
        "\
# Pipeline

```starlark produce tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo a >> runs_a.log; cat in.txt > mid.txt\",
    ignore=[\"runs_a.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```

```starlark consume tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo b >> runs_b.log; cat mid.txt > final.txt\",
    ignore=[\"runs_b.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.read("runs_a.log")?.lines().count(), 1);
    assert_eq!(project.read("runs_b.log")?.lines().count(), 1);
    assert_eq!(project.read("final.txt")?, "seed\n");

    // Delete intermediate output mid.txt.
    fs::remove_file(project.root.join("mid.txt"))?;

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert_eq!(project.read("mid.txt")?, "seed\n");
    assert_eq!(project.read("final.txt")?, "seed\n");
    // Neither producer nor consumer needed to re-run.
    assert_eq!(project.read("runs_a.log")?.lines().count(), 1);
    assert_eq!(project.read("runs_b.log")?.lines().count(), 1);
    Ok(())
}

#[test]
fn cache_clean_keeps_restorable_outputs_and_gc_removes_unreferenced_blobs() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "blob-data\n")?;
    project.write(
        "kizz.md",
        "\
# Build

```starlark gen tags=[build]
env.inherit(\"PATH\")
run(
    \"sh\", \"-c\",
    \"echo ran >> runs.log; cat in.txt > out.txt\",
    ignore=[\"runs.log\"],
    expect=[0],
    inline_shell_reason=\"restore test: a shell script stands in for a build tool\",
)
```
",
    )?;

    let first = project.kizz(&["build", "build"])?;
    assert_eq!(first.status, Some(0), "stderr: {}", first.stderr);
    assert_eq!(project.output_blob_count(), 1);

    // Deleting the pure output and running `kizz cache clean` keeps the step record
    // and its output blob so the next build can still restore it.
    fs::remove_file(project.root.join("out.txt"))?;
    let clean_keep = project.kizz(&["cache", "clean"])?;
    assert_eq!(clean_keep.status, Some(0), "stderr: {}", clean_keep.stderr);
    assert_eq!(project.output_blob_count(), 1);

    let second = project.kizz(&["build", "build"])?;
    assert_eq!(second.status, Some(0), "stderr: {}", second.stderr);
    assert_eq!(project.read("runs.log")?.lines().count(), 1);
    assert_eq!(project.read("out.txt")?, "blob-data\n");

    // Deleting the input file and running `kizz cache clean` evicts the step record
    // and garbage-collects the now-unreferenced output blob.
    fs::remove_file(project.root.join("in.txt"))?;
    let clean_gc = project.kizz(&["cache", "clean"])?;
    assert_eq!(clean_gc.status, Some(0), "stderr: {}", clean_gc.stderr);
    assert_eq!(project.output_blob_count(), 0);
    Ok(())
}
