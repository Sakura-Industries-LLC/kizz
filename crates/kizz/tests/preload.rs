// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of how `kizz build` reads `kizz.preload.json`: only the file of
//! the directory where it runs, as a hint whose problems are held warnings and never
//! change the outcome of the build, and whose edges order the tasks that the cache
//! does not know.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an explicit environment that holds only
//! `KIZZ_CACHE_DIR` and `PATH`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use kizz_store::{StepKey, StepRecord, Store, TaskId, TaskRecord};
use serde_json::Value;
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` every run of `kizz` gets.
const PATH: &str = "/usr/bin:/bin";

/// The start of the warning about a whole file that is ignored.
const FILE_IGNORED: &str = "warning: `kizz.preload.json` is ignored: ";

/// What one run of `kizz` produced.
#[derive(Debug)]
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output, with invalid UTF-8 replaced.
    stdout: String,
    /// Standard error, with invalid UTF-8 replaced.
    stderr: String,
}

impl Run {
    /// The lines of standard output that are warnings.
    fn warnings(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter(|line| line.starts_with("warning"))
            .collect()
    }
}

/// A project and a cache, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

impl Project {
    /// A project whose `kizz.md` holds the tasks of target `ci` given as `(name,
    /// body)`, and an empty cache.
    fn new(tasks: &[(&str, &str)]) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let project = Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        };
        project.kizz_md("", tasks)?;
        Ok(project)
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &[u8],
    ) -> TestResult {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Write the `kizz.md` of the directory `dir` with one task of target `ci` for
    /// each name and body of `tasks`.
    fn kizz_md(
        &self,
        dir: &str,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for &(name, body) in tasks {
            content.extend([
                "# ",
                name,
                "\n\n```starlark ci name=",
                name,
                "\n",
                body,
                "\n```\n\n",
            ]);
        }
        let file = if dir.is_empty() {
            "kizz.md".to_owned()
        } else {
            format!("{dir}/kizz.md")
        };
        self.write(&file, content.as_bytes())
    }

    /// Run `kizz --color never --no-banner` with `args` in the directory `dir` of the
    /// project, with the project's cache, `PATH`, and no other environment.
    fn run(
        &self,
        dir: &str,
        args: &[&str],
    ) -> TestResult<Run> {
        self.run_with(self.cache.path(), dir, args)
    }

    /// Run `kizz --color never --no-banner` with `args` in the directory `dir` of the
    /// project, with the cache `cache`, `PATH`, and no other environment.
    fn run_with(
        &self,
        cache: &Path,
        dir: &str,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner"])
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", cache)
            .env("PATH", PATH)
            .current_dir(self.root.join(dir))
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The tasks of the projects of these tests: one that writes a file, one that reads
/// it, and one that fails.
const TASKS: [(&str, &str); 3] = [
    ("generate", "fs.write(\"out.txt\", \"made\")"),
    ("test", "fs.read(\"out.txt\")"),
    ("broken", "fail(\"boom\")"),
];

/// The messages of the `warning` records of `stdout`, the output of `kizz build
/// --json`.
fn warning_messages(stdout: &str) -> TestResult<Vec<String>> {
    let mut messages = Vec::new();
    for record in support::untimed_records(stdout)? {
        if record.get("type") == Some(&Value::from("warning")) {
            for message in record
                .get("messages")
                .and_then(Value::as_array)
                .ok_or("a warning record without messages")?
            {
                messages.push(
                    message
                        .as_str()
                        .ok_or("a message that is no string")?
                        .to_owned(),
                );
            }
        }
    }
    Ok(messages)
}

/// Build `ci` in a project of [`TASKS`] whose `kizz.preload.json` holds `content`,
/// and in the same project without the file, each with a new cache; assert that the
/// builds end alike, with the same output but for exactly one warning `warning`, also
/// in the records of `--json`, and that a second build leaves the same records.
fn assert_one_warning(
    content: &[u8],
    warning: &str,
) -> TestResult {
    let with = Project::new(&TASKS)?;
    with.write("kizz.preload.json", content)?;
    let without = Project::new(&TASKS)?;
    let hinted = with.run("", &["build", "ci"])?;
    let plain = without.run("", &["build", "ci"])?;
    assert_eq!(plain.status, Some(1), "{plain:?}");
    assert_eq!(hinted.status, plain.status, "{hinted:?}");
    assert_eq!(
        hinted.warnings(),
        [format!("warning: {warning}")],
        "{hinted:?}"
    );
    assert_eq!(plain.warnings(), Vec::<&str>::new(), "{plain:?}");
    let shown = support::untimed(&hinted.stdout);
    let expected = support::untimed(&plain.stdout);
    let kept: Vec<&str> = shown
        .lines()
        .filter(|line| !line.starts_with("warning"))
        .collect();
    assert_eq!(kept, expected.lines().collect::<Vec<_>>());
    assert_eq!(hinted.stderr, plain.stderr);

    let hinted = with.run("", &["build", "--json", "ci"])?;
    let plain = without.run("", &["build", "--json", "ci"])?;
    assert_eq!(hinted.status, plain.status, "{hinted:?}");
    assert_eq!(warning_messages(&hinted.stdout)?, [warning.to_owned()]);
    assert_eq!(warning_messages(&plain.stdout)?, Vec::<String>::new());
    let records = |run: &Run| -> TestResult<Vec<Value>> {
        Ok(support::untimed_records(&run.stdout)?
            .into_iter()
            .filter(|record| record.get("type") != Some(&Value::from("warning")))
            .collect())
    };
    assert_eq!(records(&hinted)?, records(&plain)?);
    Ok(())
}

/// A file that is not JSON is ignored with one warning, and the build ends as it
/// does without it.
#[test]
fn a_file_that_is_not_json_is_ignored_with_a_warning() -> TestResult {
    assert_one_warning(
        b"{ not json",
        "`kizz.preload.json` is ignored: it is not valid JSON: key must be a string at line 1 \
         column 3",
    )
}

/// A file whose format is newer is ignored with one warning.
#[test]
fn a_file_of_a_newer_format_is_ignored_with_a_warning() -> TestResult {
    assert_one_warning(
        b"{\"$format\": 2, \"order\": {\"$format\": 1, \"edges\": []}}",
        "`kizz.preload.json` is ignored: its `$format` is 2, and this kizz reads format 1",
    )
}

/// A malformed `order` section is ignored with the section's warning.
#[test]
fn a_malformed_order_section_is_ignored_with_a_warning() -> TestResult {
    assert_one_warning(
        b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": [{\"after\": \"kizz.md#test\"}]}}",
        "the `order` section of `kizz.preload.json` is ignored: edge 1 is not an object with \
         the strings `after` and `before`",
    )
}

/// A file that cannot be read, here a directory of that name, is ignored with the
/// system's error.
#[test]
fn a_file_that_cannot_be_read_is_ignored_with_a_warning() -> TestResult {
    let project = Project::new(&TASKS)?;
    fs::create_dir(project.root.join("kizz.preload.json"))?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert_eq!(
        run.warnings(),
        [format!(
            "{FILE_IGNORED}it cannot be read: Is a directory (os error 21)"
        )],
        "{run:?}"
    );
    Ok(())
}

/// A valid file, with an edge to a task that does not exist and other keys, and an
/// absent file give no warning.
#[test]
fn a_valid_or_absent_file_gives_no_warning() -> TestResult {
    let project = Project::new(&TASKS)?;
    let absent = project.run("", &["build", "ci"])?;
    assert_eq!(absent.status, Some(1), "{absent:?}");
    assert_eq!(absent.warnings(), Vec::<&str>::new(), "{absent:?}");
    project.write(
        "kizz.preload.json",
        b"{\"$comment\": \"edited\", \"$format\": 1, \"$schema\": 4, \"later\": [], \"order\": \
          {\"$format\": 1, \"edges\": [{\"after\": \"kizz.md#test\", \"before\": \
          \"kizz.md#generate\"}, {\"after\": \"kizz.md#gone\", \"before\": \"kizz.md#test\"}]}}",
    )?;
    let valid = project.run("", &["build", "ci"])?;
    assert_eq!(valid.status, Some(1), "{valid:?}");
    assert_eq!(valid.warnings(), Vec::<&str>::new(), "{valid:?}");
    Ok(())
}

/// The file of a subdirectory that holds a `kizz.md` is never read by a build of
/// the directory above, and is read by a build run in that subdirectory.
#[test]
fn only_the_file_of_the_current_directory_is_read() -> TestResult {
    let project = Project::new(&[("top", "x = 1")])?;
    project.kizz_md("sub", &[("inner", "y = 1")])?;
    project.write("sub/kizz.preload.json", b"[]")?;
    let root = project.run("", &["build", "ci"])?;
    assert_eq!(root.status, Some(0), "{root:?}");
    assert_eq!(root.warnings(), Vec::<&str>::new(), "{root:?}");
    let sub = project.run("sub", &["build", "ci"])?;
    assert_eq!(sub.status, Some(0), "{sub:?}");
    assert_eq!(
        sub.warnings(),
        [format!("{FILE_IGNORED}its top level is not a JSON object")],
        "{sub:?}"
    );
    Ok(())
}

/// The other commands never read the file: an invalid one gives them no warning.
#[test]
fn other_commands_do_not_read_the_file() -> TestResult {
    let project = Project::new(&[("top", "x = 1")])?;
    project.write("kizz.preload.json", b"[]")?;
    for args in [&["run", "top"][..], &["list"], &["why", "kizz.md:3"]] {
        let run = project.run("", args)?;
        assert!(
            !run.stdout.contains("kizz.preload.json"),
            "{args:?}: {run:?}"
        );
        assert!(
            !run.stderr.contains("kizz.preload.json"),
            "{args:?}: {run:?}"
        );
    }
    Ok(())
}

/// The step keys and the program hashes of every task in a cache.
type KeysAndHashes = (BTreeSet<StepKey>, Vec<(TaskId, [u8; 32])>);

/// The step keys and the program hashes of every task in the cache `cache`.
fn keys_and_hashes(cache: &Path) -> TestResult<KeysAndHashes> {
    let store = Store::open(cache)?;
    let found = {
        let txn = store.read()?;
        let keys = txn
            .scan::<StepRecord>(&[])?
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let hashes = txn
            .scan::<TaskRecord>(&[])?
            .into_iter()
            .map(|(task, record)| (task, record.program_hash))
            .collect();
        (keys, hashes)
    };
    store.close()?;
    Ok(found)
}

/// The greatest pass of the `task` records of `stdout`, the output of `kizz build
/// --json`: the last pass in which a task ran.
fn last_pass_that_ran(stdout: &str) -> TestResult<u64> {
    let mut last = 0;
    for record in support::untimed_records(stdout)? {
        if record.get("type") == Some(&Value::from("task")) {
            let pass = record
                .get("pass")
                .and_then(Value::as_u64)
                .ok_or("a task record without a pass")?;
            last = last.max(pass);
        }
    }
    Ok(last)
}

/// A project whose first build with an empty cache takes two passes, because its
/// consumer comes before its producer, takes one with a committed file that says so
/// and a new empty cache; the step keys, the program hashes and the exit status of
/// the two builds are equal.
#[test]
fn a_committed_file_orders_a_build_with_an_empty_cache() -> TestResult {
    let project = Project::new(&[
        ("test", "env.inherit(\"PATH\")\nrun(\"cat\", \"out.txt\")"),
        (
            "generate",
            "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \"echo made > out.txt\")",
        ),
    ])?;
    let plain = project.run("", &["build", "--json", "ci"])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(last_pass_that_ran(&plain.stdout)?, 2, "{plain:?}");

    fs::remove_file(project.root.join("out.txt"))?;
    project.write(
        "kizz.preload.json",
        b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": [{\"after\": \"kizz.md#test\", \
          \"before\": \"kizz.md#generate\"}]}}",
    )?;
    let cache = tempfile::tempdir()?;
    let hinted = project.run_with(cache.path(), "", &["build", "--json", "ci"])?;
    assert_eq!(hinted.status, plain.status, "{hinted:?}");
    assert_eq!(last_pass_that_ran(&hinted.stdout)?, 1, "{hinted:?}");
    assert_eq!(warning_messages(&hinted.stdout)?, Vec::<String>::new());

    let (plain_keys, plain_hashes) = keys_and_hashes(project.cache.path())?;
    let (hinted_keys, hinted_hashes) = keys_and_hashes(cache.path())?;
    assert!(!plain_keys.is_empty());
    assert_eq!(hinted_keys, plain_keys);
    assert_eq!(hinted_hashes.len(), 2);
    assert_eq!(hinted_hashes, plain_hashes);
    Ok(())
}
