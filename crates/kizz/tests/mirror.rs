// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End to end, mirroring a tree with `fetch()`: the built `kizz` mirrors a
//! subdirectory of a local git repository through `git+file://` with a `match`,
//! and vendors one with `vendor=True` from a task that only `kizz run` runs.
//!
//! Every run of `kizz` and of `git` gets an explicit environment: the test's
//! `PATH`, a home of its own and no system git configuration, and `kizz` a cache in
//! a temporary directory. No test reaches the network.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

mod support;

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// A project, a cache, a home and an upstream repository, each in a temporary
/// directory.
struct Fixture {
    /// The temporary directory that holds them all.
    _temp: TempDir,
    /// The project directory, with every symbolic link resolved.
    project: PathBuf,
    /// The cache directory.
    cache: PathBuf,
    /// The home directory of `kizz` and `git`.
    home: PathBuf,
    /// The upstream repository's working tree, on branch `main`.
    upstream: PathBuf,
}

/// The environment of every child process: the test's `PATH`, a home of its own
/// and no system git configuration.
fn environment(home: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("HOME", home.display().to_string()),
        ("XDG_CONFIG_HOME", home.display().to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
    ]
}

impl Fixture {
    /// An empty project and cache, and an upstream repository with no commit
    /// whose `upload-pack` honours partial fetches.
    fn new() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let fixture = Self {
            project: root.join("project"),
            cache: root.join("cache"),
            home: root.join("home"),
            upstream: root.join("upstream"),
            _temp: temp,
        };
        for dir in [
            &fixture.project,
            &fixture.cache,
            &fixture.home,
            &fixture.upstream,
        ] {
            fs::create_dir_all(dir)?;
        }
        fixture.git(&["init", "--quiet", "--initial-branch=main"])?;
        fixture.git(&["config", "uploadpack.allowFilter", "true"])?;
        Ok(fixture)
    }

    /// Run `git` with `arguments` in `directory`, and return its standard output.
    fn git_in(
        &self,
        directory: &Path,
        arguments: &[&str],
    ) -> TestResult<String> {
        let output = Command::new("git")
            .args(arguments)
            .env_clear()
            .envs(environment(&self.home))
            .env("GIT_AUTHOR_NAME", "Kizz Test")
            .env("GIT_AUTHOR_EMAIL", "test@kizz.invalid")
            .env("GIT_COMMITTER_NAME", "Kizz Test")
            .env("GIT_COMMITTER_EMAIL", "test@kizz.invalid")
            .current_dir(directory)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Run `git` with `arguments` in the upstream repository.
    fn git(
        &self,
        arguments: &[&str],
    ) -> TestResult<String> {
        self.git_in(&self.upstream, arguments)
    }

    /// Write `content` to the upstream file `path`.
    fn write_upstream(
        &self,
        path: &str,
        content: &str,
    ) -> TestResult {
        let file = self.upstream.join(path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, content)?;
        Ok(())
    }

    /// Commit everything upstream.
    fn commit(
        &self,
        message: &str,
    ) -> TestResult {
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "-m", message])?;
        Ok(())
    }

    /// The blob ID of the upstream file `path` at `main`.
    fn blob(
        &self,
        path: &str,
    ) -> TestResult<String> {
        Ok(self
            .git(&["rev-parse", &format!("main:{path}")])?
            .trim()
            .to_owned())
    }

    /// The IDs of the blobs of the bare repository that the fetcher keeps in the
    /// cache.
    fn cached_blobs(&self) -> TestResult<BTreeSet<String>> {
        let mut repositories: Vec<PathBuf> = fs::read_dir(self.cache.join("fetch/git"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|path| path.extension().is_some_and(|extension| extension == "git"))
            .collect();
        let repository = repositories.pop().ok_or("no cached repository")?;
        if !repositories.is_empty() {
            return Err("more than one cached repository".into());
        }
        let listing = self.git_in(&repository, &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype) %(objectname)",
        ])?;
        Ok(listing
            .lines()
            .filter_map(|line| line.strip_prefix("blob "))
            .map(str::to_owned)
            .collect())
    }

    /// Run `kizz build ci` in the project, a build that reaches its end; assert
    /// that its final line is the last line of its standard output
    /// ([`support::final_line`]), and return its exit code and both output streams
    /// together.
    fn build(&self) -> TestResult<(Option<i32>, String)> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(["build", "ci"])
            .env_clear()
            .envs(environment(&self.home))
            .env("KIZZ_CACHE_DIR", &self.cache)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let _final = support::final_line(&stdout);
        Ok((
            output.status.code(),
            format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
        ))
    }

    /// Run `kizz` with `arguments` in the project, and return its exit code and
    /// both output streams together.
    fn kizz(
        &self,
        arguments: &[&str],
    ) -> TestResult<(Option<i32>, String)> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(arguments)
            .env_clear()
            .envs(environment(&self.home))
            .env("KIZZ_CACHE_DIR", &self.cache)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .output()?;
        Ok((
            output.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        ))
    }

    /// The files under the project directory `relative`, by their paths relative
    /// to it, sorted.
    fn files(
        &self,
        relative: &str,
    ) -> TestResult<Vec<String>> {
        let root = self.project.join(relative);
        let mut found = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    found.push(path.strip_prefix(&root)?.display().to_string());
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

/// A task mirrors `docs/` of a local repository with a `match`: the cached bare
/// repository holds the blobs of the matching files and none of a file that
/// `match` skips; a new upstream commit that adds, changes and removes files is
/// mirrored by the next build; an untracked file in the mirror fails the task with
/// exit status 1 and its path in the message, and once it is removed the build
/// succeeds.
#[test]
fn a_mirror_follows_a_local_repository() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write_upstream("docs/a.md", "a one\n")?;
    fixture.write_upstream("docs/sub/b.md", "b\n")?;
    fixture.write_upstream("docs/skipped.txt", "never downloaded\n")?;
    fixture.write_upstream("other/x.md", "outside the tree\n")?;
    fixture.commit("first")?;
    let url = format!("git+file://{}//docs/?ref=main", fixture.upstream.display());
    fs::write(
        fixture.project.join("kizz.md"),
        format!(
            "# Mirror\n\n```starlark task-1 tags=[ci]\nfetch(\"{url}\", \"mirror/\", match=[\"**/*.md\"])\n```\n"
        ),
    )?;

    let (status, output) = fixture.build()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.files("mirror")?, ["a.md", "sub/b.md"]);
    let blobs = fixture.cached_blobs()?;
    for kept in ["docs/a.md", "docs/sub/b.md"] {
        assert!(blobs.contains(&fixture.blob(kept)?), "{kept}: {blobs:?}");
    }
    for skipped in ["docs/skipped.txt", "other/x.md"] {
        assert!(
            !blobs.contains(&fixture.blob(skipped)?),
            "{skipped}: {blobs:?}"
        );
    }

    fixture.write_upstream("docs/a.md", "a two\n")?;
    fixture.write_upstream("docs/c.md", "c\n")?;
    fs::remove_file(fixture.upstream.join("docs/sub/b.md"))?;
    fixture.commit("second")?;
    let (status, output) = fixture.build()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.files("mirror")?, ["a.md", "c.md"]);
    assert_eq!(
        fs::read_to_string(fixture.project.join("mirror/a.md"))?,
        "a two\n"
    );
    assert!(!fixture.project.join("mirror/sub").exists());

    fs::write(fixture.project.join("mirror/stray.md"), "mine\n")?;
    let (status, output) = fixture.build()?;
    assert_eq!(status, Some(1), "{output}");
    assert!(
        output.contains("would delete files that no fetch wrote there: stray.md"),
        "{output}"
    );
    fs::remove_file(fixture.project.join("mirror/stray.md"))?;
    let (status, output) = fixture.build()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.files("mirror")?, ["a.md", "c.md"]);
    Ok(())
}

/// Vendoring end to end: `kizz run vendor-docs`, a task with a name and no
/// targets, vendors `docs/` of a local repository with `vendor=True` and writes
/// `.kizz.vendor`; after upstream changes, `kizz build ci` of another task does not
/// run it and rewrites nothing; the next `kizz run vendor-docs` takes the change.
#[test]
fn a_vendoring_task_runs_only_by_its_name() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write_upstream("docs/a.md", "a one\n")?;
    fixture.write_upstream("docs/sub/b.md", "b\n")?;
    fixture.commit("first")?;
    let url = format!("git+file://{}//docs/?ref=main", fixture.upstream.display());
    fs::write(
        fixture.project.join("kizz.md"),
        format!(
            "# Project\n\n## Vendor the docs\n\n```starlark vendor-docs runnable\nfetch(\"{url}\", \
             \"vendored/\", vendor=True)\n```\n\n## Build\n\n```starlark task-2 tags=[ci]\nfs.write(\"out.txt\", \
             \"built\\n\")\n```\n"
        ),
    )?;

    let (status, output) = fixture.kizz(&["run", "vendor-docs"])?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.files("vendored")?, [
        ".kizz.vendor",
        "a.md",
        "sub/b.md"
    ]);
    let record = fixture.project.join("vendored/.kizz.vendor");
    let listed = fs::read_to_string(&record)?;
    let paths: Vec<&str> = listed
        .lines()
        .filter_map(|line| line.split_once("  ").map(|(_, path)| path))
        .collect();
    assert_eq!(paths, ["a.md", "sub/b.md"], "{listed}");
    let modified = fs::metadata(&record)?.modified()?;

    fixture.write_upstream("docs/a.md", "a two\n")?;
    fixture.commit("second")?;
    let (status, output) = fixture.build()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(
        fs::read_to_string(fixture.project.join("out.txt"))?,
        "built\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.project.join("vendored/a.md"))?,
        "a one\n"
    );
    assert_eq!(fs::read_to_string(&record)?, listed);
    assert_eq!(fs::metadata(&record)?.modified()?, modified);

    let (status, output) = fixture.kizz(&["run", "vendor-docs"])?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(
        fs::read_to_string(fixture.project.join("vendored/a.md"))?,
        "a two\n"
    );
    assert_ne!(fs::read_to_string(&record)?, listed);
    Ok(())
}
