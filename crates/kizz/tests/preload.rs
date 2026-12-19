// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of how `kizz build` reads `.kizz.json`: only the file of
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
const FILE_IGNORED: &str = "warning: `.kizz.json` is ignored: ";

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
                "\n\n```starlark ",
                name,
                " tags=[ci] runnable\n",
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

/// Build `ci` in a project of [`TASKS`] whose `.kizz.json` holds `content`,
/// and in the same project without the file, each with a new cache; assert that the
/// builds end alike, with the same output but for exactly one warning `warning`, also
/// in the records of `--json`, and that a second build leaves the same records.
fn assert_one_warning(
    content: &[u8],
    warning: &str,
) -> TestResult {
    let with = Project::new(&TASKS)?;
    with.write(".kizz.json", content)?;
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
        "`.kizz.json` is ignored: it is not valid JSON: key must be a string at line 1 \
         column 3",
    )
}

/// A file whose format is newer is ignored with one warning.
#[test]
fn a_file_of_a_newer_format_is_ignored_with_a_warning() -> TestResult {
    assert_one_warning(
        b"{\"$format\": 2, \"order\": {\"$format\": 1, \"edges\": []}}",
        "`.kizz.json` is ignored: its `$format` is 2, and this kizz reads format 1",
    )
}

/// A malformed `order` section is ignored with the section's warning.
#[test]
fn a_malformed_order_section_is_ignored_with_a_warning() -> TestResult {
    assert_one_warning(
        b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": [{\"after\": \"kizz.md#test\"}]}}",
        "the `order` section of `.kizz.json` is ignored: edge 1 is not an object with \
         the strings `after` and `before`",
    )
}

/// A file that cannot be read, here a directory of that name, is ignored with the
/// system's error.
#[test]
fn a_file_that_cannot_be_read_is_ignored_with_a_warning() -> TestResult {
    let project = Project::new(&TASKS)?;
    fs::create_dir(project.root.join(".kizz.json"))?;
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
        ".kizz.json",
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
    project.write("sub/.kizz.json", b"[]")?;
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

/// The unreleased old name `kizz.preload.json` is an ordinary file: a build that
/// succeeds neither reads, warns about, changes nor removes it.
#[test]
fn the_old_name_is_an_ordinary_file() -> TestResult {
    let project = Project::new(&[("top", "x = 1")])?;
    project.write("kizz.preload.json", b"[]")?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.warnings(), Vec::<&str>::new(), "{run:?}");
    assert!(!run.stdout.contains("kizz.preload.json"), "{run:?}");
    assert!(!run.stderr.contains("kizz.preload.json"), "{run:?}");
    assert_eq!(fs::read(project.root.join("kizz.preload.json"))?, b"[]");
    Ok(())
}

/// The other commands never read the file: an invalid one gives them no warning.
#[test]
fn other_commands_do_not_read_the_file() -> TestResult {
    let project = Project::new(&[("top", "x = 1")])?;
    project.write(".kizz.json", b"[]")?;
    for args in [&["run", "top"][..], &["list"], &["why", "kizz.md:3"]] {
        let run = project.run("", args)?;
        assert!(!run.stdout.contains(".kizz.json"), "{args:?}: {run:?}");
        assert!(!run.stderr.contains(".kizz.json"), "{args:?}: {run:?}");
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
            "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \
             \"preload test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ])?;
    let plain = project.run("", &["build", "--json", "ci"])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(last_pass_that_ran(&plain.stdout)?, 2, "{plain:?}");

    fs::remove_file(project.root.join("out.txt"))?;
    assert_eq!(project.preload()?.as_deref(), Some(LEARNED.as_bytes()));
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

/// Two tasks of target `ci`: `generate` writes `out.txt` and `test` reads it, so a
/// build learns that `test` runs after `generate`.
const LEARNING: [(&str, &str); 2] = [
    (
        "generate",
        "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \
         \"preload test: the shell script is the step under test or the simplest stand-in for one\")",
    ),
    ("test", "env.inherit(\"PATH\")\nrun(\"cat\", \"out.txt\")"),
];

/// The file that a successful build of [`LEARNING`] writes.
const LEARNED: &str = r#"{
  "$comment": "Generated by kizz to preload what it learns about this project, such as the build order. Do not edit: kizz rewrites this file. It is only a hint; delete it, or pass --no-preload, to start without it.",
  "$format": 1,
  "$schema": "https://sakura-industries-llc.github.io/kizz/schemas/kizz.schema.json",
  "order": {
    "$format": 2,
    "targets": {
      "ci": [
        "kizz.md#generate",
        "kizz.md#test"
      ]
    }
  }
}
"#;

/// A file that a build never rewrites to [`LEARNED`] unless it saves: valid, and
/// with no edge.
const NO_EDGE: &[u8] = b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": []}}";

impl Project {
    /// The bytes of the project's `.kizz.json`, `None` when there is none.
    fn preload(&self) -> TestResult<Option<Vec<u8>>> {
        match fs::read(self.root.join(".kizz.json")) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The names of the temporary files of `.kizz.json` that kizz left in the
    /// project directory, such as `..kizz.json.kizz-4242-0.tmp`.
    fn temporary_files(&self) -> TestResult<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("..kizz.json.") {
                names.push(name);
            }
        }
        Ok(names)
    }
}

/// A successful build that learned an edge writes the file, with exactly the
/// expected text, which holds no duration, no absolute path and not the host's
/// name; a second build leaves its bytes and its modification time untouched.
#[test]
fn a_successful_build_writes_the_learned_order() -> TestResult {
    let project = Project::new(&LEARNING)?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(first.warnings(), Vec::<&str>::new(), "{first:?}");
    let bytes = project.preload()?.ok_or("no file")?;
    assert_eq!(String::from_utf8(bytes.clone())?, LEARNED);
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains(&*project.root.to_string_lossy()), "{text}");
    assert!(
        !text.contains(&*project.cache.path().to_string_lossy()),
        "{text}"
    );
    if let Ok(host) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let host = host.trim();
        assert!(host.is_empty() || !text.contains(host), "{host}: {text}");
    }
    assert_eq!(project.temporary_files()?, Vec::<String>::new());

    let modified = fs::metadata(project.root.join(".kizz.json"))?.modified()?;
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(project.preload()?, Some(bytes));
    assert_eq!(
        fs::metadata(project.root.join(".kizz.json"))?.modified()?,
        modified
    );
    Ok(())
}

/// An absent input can keep a cached probe valid after cache cleanup removes
/// its last-writer record. The learned order and the preload retain that edge.
#[test]
fn cached_steps_keep_preload_edges_after_writer_cleanup() -> TestResult {
    let project = Project::new(&[
        (
            "generate",
            "env.inherit(\"PATH\")\nrun(\"rm\", \"-f\", \"out.txt\")",
        ),
        (
            "test",
            "env.inherit(\"PATH\")\nrun(\"test\", \"!\", \"-e\", \"out.txt\", expect=[0])",
        ),
    ])?;
    project.write("out.txt", b"ready")?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(project.preload()?.as_deref(), Some(LEARNED.as_bytes()));

    let cleaned = project.run("", &["cache", "clean"])?;
    assert_eq!(cleaned.status, Some(0), "{cleaned:?}");
    let store = Store::open(project.cache.path())?;
    assert!(
        store
            .read()?
            .get::<kizz_store::LastWriter>(&kizz_store::PathKey(project.root.join("out.txt")))?
            .is_none()
    );
    store.close()?;

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(second.stdout.contains("0 ran, 2 cached"), "{second:?}");
    assert_eq!(project.preload()?.as_deref(), Some(LEARNED.as_bytes()));
    Ok(())
}

/// A target that matches no tasks leaves the preload alone, even when the cache
/// knows a different order for the tasks in the file.
#[test]
fn an_unmatched_target_keeps_the_preload() -> TestResult {
    let project = Project::new(&[("generate", "x = 1"), ("test", "x = 2")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    project.write(".kizz.json", NO_EDGE)?;

    let empty = project.run("", &["build", "fix-ci"])?;
    assert_eq!(empty.status, Some(0), "{empty:?}");
    assert!(empty.stdout.contains("selects no task"), "{empty:?}");
    assert_eq!(project.preload()?.as_deref(), Some(NO_EDGE));
    Ok(())
}

/// Build `ci` in a project of `tasks`, without a file and then with [`NO_EDGE`],
/// each with a new cache, and assert that the build ends with `status` and writes
/// nothing.
fn assert_no_write(
    tasks: &[(&str, &str)],
    status: Option<i32>,
) -> TestResult {
    let without = Project::new(tasks)?;
    let run = without.run("", &["build", "ci"])?;
    assert_eq!(run.status, status, "{run:?}");
    assert_eq!(without.preload()?, None, "{run:?}");
    let with = Project::new(tasks)?;
    with.write(".kizz.json", NO_EDGE)?;
    let run = with.run("", &["build", "ci"])?;
    assert_eq!(run.status, status, "{run:?}");
    assert_eq!(with.preload()?.as_deref(), Some(NO_EDGE), "{run:?}");
    assert_eq!(with.temporary_files()?, Vec::<String>::new());
    Ok(())
}

/// A failed build writes nothing, also when a file exists.
#[test]
fn a_failed_build_writes_nothing() -> TestResult {
    let [generate, test] = LEARNING;
    assert_no_write(&[generate, test, ("broken", "fail(\"boom\")")], Some(1))
}

/// A build that does not settle writes nothing, also when a file exists.
#[test]
fn a_build_that_does_not_settle_writes_nothing() -> TestResult {
    assert_no_write(
        &[
            (
                "ping",
                "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \"cat b.txt; date +%s%N > a.txt\", \
                 inline_shell_reason = \"preload test: the shell script is the step under test or the \
                 simplest stand-in for one\")",
            ),
            (
                "pong",
                "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \"cat a.txt; date +%s%N > b.txt\", \
                 inline_shell_reason = \"preload test: the shell script is the step under test or the \
                 simplest stand-in for one\")",
            ),
        ],
        Some(1),
    )
}

/// An interrupted build writes nothing, also when a file exists. Each variant first
/// builds [`LEARNING`] successfully in the same cache, so the cache knows that
/// `test` runs after `generate`, then adds the task `wait` and either removes the
/// file that build wrote or replaces it with one that holds a different pair. A
/// save would then change the file, so only the guard on a successful build keeps
/// it as it is. The build is interrupted while `wait` runs.
#[test]
fn an_interrupted_build_writes_nothing() -> TestResult {
    let [generate, test] = LEARNING;
    let tasks = [
        generate,
        test,
        (
            "wait",
            "env.inherit(\"PATH\")\nrun(\"sh\", \"-c\", \": > started; sleep 30\", inline_shell_reason = \
             \"preload test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ];
    let other: &[u8] = b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": [{\"after\": \
          \"kizz.md#gone\", \"before\": \"kizz.md#generate\"}]}}";
    for content in [None, Some(other)] {
        let project = Project::new(&LEARNING)?;
        let first = project.run("", &["build", "ci"])?;
        assert_eq!(first.status, Some(0), "{first:?}");
        assert_eq!(project.preload()?.as_deref(), Some(LEARNED.as_bytes()));
        project.kizz_md("", &tasks)?;
        match content {
            Some(content) => project.write(".kizz.json", content)?,
            None => fs::remove_file(project.root.join(".kizz.json"))?,
        }
        let child = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner", "build", "ci"])
            .env_clear()
            .env("KIZZ_CACHE_DIR", project.cache.path())
            .env("PATH", PATH)
            .current_dir(&project.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let started = project.root.join("started");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pid = libc::pid_t::try_from(child.id())?;
        // SAFETY: `kill` only sends a signal, here to the `kizz` process this test
        // started and has not yet waited for, so the process ID still names it.
        let sent = unsafe { libc::kill(pid, libc::SIGINT) };
        assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
        let output = child.wait_with_output()?;
        assert_eq!(output.status.code(), Some(130), "{output:?}");
        assert_eq!(project.preload()?.as_deref(), content, "{output:?}");
        assert_eq!(project.temporary_files()?, Vec::<String>::new());
    }
    Ok(())
}

/// Shared tasks can learn opposite orders in different target expressions.
/// A later build of one expression keeps every other saved sequence.
#[test]
fn each_target_expression_learns_and_keeps_its_own_order() -> TestResult {
    let project = Project::new(&[])?;
    project.write(
        "kizz.md",
        br#"
# A
```starlark a tags=[fix,ci] runnable
fs.write("a.txt", "a")
if "fix" in task.selected:
    fs.read("b.txt")
```

# B
```starlark b tags=[fix,ci] runnable
fs.write("b.txt", "b")
if "fix" not in task.selected:
    fs.read("a.txt")
```

# Check
```starlark check tags=[ci] runnable
x = 1
```
"#,
    )?;
    for args in [
        &["build", "ci"][..],
        &["build", "fix"][..],
        &["build", "fix", "ci"][..],
        &["build", "ci"][..],
    ] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(0), "{run:?}");
    }
    let bytes = project.preload()?.ok_or("no file")?;
    let preload = kizz_core::preload::parse(&bytes).map_err(|error| error.to_string())?;
    assert_eq!(preload.task_order("ci"), [
        "kizz.md#a",
        "kizz.md#b",
        "kizz.md#check"
    ]);
    assert_eq!(preload.task_order("fix"), ["kizz.md#b", "kizz.md#a"]);
    assert_eq!(preload.task_order("fix ci"), [
        "kizz.md#b",
        "kizz.md#a",
        "kizz.md#check"
    ]);
    assert_eq!(preload.task_order("ci fix"), Vec::<String>::new());
    Ok(())
}

/// A file with an unknown section and an unknown plain key keeps both through a
/// save, and loses its other `$` keys.
#[test]
fn unknown_keys_survive_a_save() -> TestResult {
    let project = Project::new(&LEARNING)?;
    project.write(
        ".kizz.json",
        b"{\"$format\": 1, \"$extra\": 1, \"later\": {\"$format\": 3, \"data\": [1, 2]}, \
          \"note\": \"kept\", \"order\": {\"$format\": 1, \"edges\": []}}",
    )?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let value: Value = serde_json::from_slice(&project.preload()?.ok_or("no file")?)?;
    let mut expected: Value = serde_json::from_str(LEARNED)?;
    let object = expected.as_object_mut().ok_or("not an object")?;
    object.insert(
        "later".to_owned(),
        serde_json::json!({"$format": 3, "data": [1, 2]}),
    );
    object.insert("note".to_owned(), Value::from("kept"));
    assert_eq!(value, expected);
    Ok(())
}

/// A file with a top-level `$format` of 2 is never changed by a successful build.
#[test]
fn a_file_of_a_newer_format_is_never_changed() -> TestResult {
    let project = Project::new(&LEARNING)?;
    let newer = b"{\"$format\": 2, \"order\": {\"$format\": 1, \"edges\": []}}";
    project.write(".kizz.json", newer)?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(project.preload()?.as_deref(), Some(&newer[..]));
    Ok(())
}

/// A write that fails, here because a directory stands at the file's path, which
/// stops the rename also for root, holds the "was not saved" warning, leaves the
/// exit status of a successful build at 0, and leaves no temporary file.
#[test]
fn a_failed_write_is_a_warning() -> TestResult {
    let project = Project::new(&LEARNING)?;
    fs::create_dir(project.root.join(".kizz.json"))?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.warnings(),
        [
            format!("{FILE_IGNORED}it cannot be read: Is a directory (os error 21)"),
            "warning: `.kizz.json` was not saved: Is a directory (os error 21)".to_owned(),
        ],
        "{run:?}"
    );
    assert!(project.root.join(".kizz.json").is_dir());
    assert_eq!(project.temporary_files()?, Vec::<String>::new());
    Ok(())
}

/// `kizz run` of a task that learns an edge writes no file.
#[test]
fn kizz_run_writes_no_file() -> TestResult {
    let project = Project::new(&LEARNING)?;
    for name in ["generate", "test"] {
        let run = project.run("", &["run", name])?;
        assert_eq!(run.status, Some(0), "{run:?}");
    }
    assert_eq!(project.preload()?, None);
    Ok(())
}

/// With `--no-preload`, a file whose edge would put the producer first does not
/// order a build with an empty cache, which takes the two passes of the default
/// order and reports nothing about the file; the save then replaces the file's
/// edges with what the cache learned, dropping one of a task that does not exist.
/// An invalid file gives no warning and is replaced silently.
#[test]
fn no_preload_does_not_read_the_file_and_still_saves() -> TestResult {
    let [generate, test] = LEARNING;
    let hint: &[u8] = b"{\"$format\": 1, \"order\": {\"$format\": 1, \"edges\": [{\"after\": \
          \"kizz.md#gone\", \"before\": \"kizz.md#generate\"}, {\"after\": \"kizz.md#test\", \
          \"before\": \"kizz.md#generate\"}]}}";
    for content in [hint, &b"{ not json"[..]] {
        let project = Project::new(&[test, generate])?;
        project.write(".kizz.json", content)?;
        let run = project.run("", &["build", "--no-preload", "--json", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(last_pass_that_ran(&run.stdout)?, 2, "{run:?}");
        assert_eq!(warning_messages(&run.stdout)?, Vec::<String>::new());
        assert_eq!(project.preload()?.as_deref(), Some(LEARNED.as_bytes()));
        assert_eq!(project.temporary_files()?, Vec::<String>::new());
    }
    Ok(())
}

/// With `--no-preload`, an unknown section and an unknown plain key survive the
/// save.
#[test]
fn no_preload_keeps_unknown_sections() -> TestResult {
    let project = Project::new(&LEARNING)?;
    project.write(
        ".kizz.json",
        b"{\"$format\": 1, \"later\": {\"$format\": 3, \"data\": [1, 2]}, \"note\": \"kept\", \
          \"order\": {\"$format\": 1, \"edges\": []}}",
    )?;
    let run = project.run("", &["build", "--no-preload", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.warnings(), Vec::<&str>::new(), "{run:?}");
    let value: Value = serde_json::from_slice(&project.preload()?.ok_or("no file")?)?;
    let mut expected: Value = serde_json::from_str(LEARNED)?;
    let object = expected.as_object_mut().ok_or("not an object")?;
    object.insert(
        "later".to_owned(),
        serde_json::json!({"$format": 3, "data": [1, 2]}),
    );
    object.insert("note".to_owned(), Value::from("kept"));
    assert_eq!(value, expected);
    Ok(())
}

/// With `--no-save-preload`, a successful build that learned a new edge leaves an
/// existing file's bytes and modification time untouched, and creates no file
/// where none was.
#[test]
fn no_save_preload_never_writes() -> TestResult {
    let with = Project::new(&LEARNING)?;
    with.write(".kizz.json", NO_EDGE)?;
    let path = with.root.join(".kizz.json");
    let modified = fs::metadata(&path)?.modified()?;
    let run = with.run("", &["build", "--no-save-preload", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(with.preload()?.as_deref(), Some(NO_EDGE));
    assert_eq!(fs::metadata(&path)?.modified()?, modified);
    assert_eq!(with.temporary_files()?, Vec::<String>::new());

    let without = Project::new(&LEARNING)?;
    let run = without.run("", &["build", "--no-save-preload", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(without.preload()?, None, "{run:?}");
    Ok(())
}

/// With `--no-save-preload`, the file is still read: an invalid one gives its
/// warning. With both options, it gives no warning and stays as it is.
#[test]
fn both_options_leave_an_invalid_file_alone() -> TestResult {
    let invalid: &[u8] = b"{ not json";
    let project = Project::new(&LEARNING)?;
    project.write(".kizz.json", invalid)?;
    let read = project.run("", &["build", "--no-save-preload", "ci"])?;
    assert_eq!(read.status, Some(0), "{read:?}");
    assert_eq!(read.warnings().len(), 1, "{read:?}");
    assert!(read.warnings()[0].starts_with(FILE_IGNORED), "{read:?}");
    assert_eq!(project.preload()?.as_deref(), Some(invalid));

    let project = Project::new(&LEARNING)?;
    project.write(".kizz.json", invalid)?;
    let run = project.run("", &["build", "--no-preload", "--no-save-preload", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.warnings(), Vec::<&str>::new(), "{run:?}");
    assert_eq!(project.preload()?.as_deref(), Some(invalid));
    Ok(())
}

/// The JSON Schema of `.kizz.json`, as the site publishes it.
const SCHEMA_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/static/schemas/kizz.schema.json"
);

/// The address of the 2020-12 dialect of JSON Schema.
const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// The file that the specification gives as its example: a task of `docs/kizz.md`
/// and the root task `test` both consume what `generate` writes.
const EXAMPLE: &str = r#"{
  "$comment": "Generated by kizz to preload what it learns about this project, such as the build order. Do not edit: kizz rewrites this file. It is only a hint; delete it, or pass --no-preload, to start without it.",
  "$format": 1,
  "$schema": "https://sakura-industries-llc.github.io/kizz/schemas/kizz.schema.json",
  "order": {
    "$format": 2,
    "targets": {
      "ci": [
        "kizz.md#generate",
        "docs/kizz.md#site",
        "kizz.md#test"
      ]
    }
  }
}
"#;

/// The committed schema, parsed.
fn schema() -> TestResult<Value> {
    Ok(serde_json::from_slice(&fs::read(SCHEMA_FILE)?)?)
}

/// The errors of validating `instance` against the committed schema, each as text.
fn schema_errors(instance: &Value) -> TestResult<Vec<String>> {
    let validator = jsonschema::draft202012::new(&schema()?).map_err(|error| error.to_string())?;
    Ok(validator
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect())
}

/// The schema is valid against the 2020-12 metaschema, declares that dialect, and
/// its `$id` is the address that kizz writes as the file's `$schema`.
#[test]
fn the_schema_is_valid_and_names_its_address() -> TestResult {
    let schema = schema()?;
    jsonschema::draft202012::meta::validate(&schema).map_err(|error| error.to_string())?;
    assert_eq!(schema.get("$schema"), Some(&Value::from(DIALECT)));
    assert_eq!(
        schema.get("$id"),
        Some(&Value::from(kizz_core::PRELOAD_SCHEMA))
    );
    Ok(())
}

/// The schema includes itself: its top-level properties declare `$schema`,
/// `$comment` and `$format`, read-only with a title and a description; `$schema`
/// is a URI whose example is the `$id`; `$format` is required at the top level and
/// in `order`, which declares it.
#[test]
fn the_schema_declares_its_own_metadata_keys() -> TestResult {
    let schema = schema()?;
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("no top-level properties")?;
    for key in ["$schema", "$comment", "$format"] {
        let property = properties.get(key).ok_or(key)?;
        assert_eq!(property.get("readOnly"), Some(&Value::Bool(true)), "{key}");
        assert!(property.get("title").is_some_and(Value::is_string), "{key}");
        assert!(
            property.get("description").is_some_and(Value::is_string),
            "{key}"
        );
    }
    let address = properties.get("$schema").ok_or("$schema")?;
    assert_eq!(address.get("format"), Some(&Value::from("uri")));
    let id = schema.get("$id").ok_or("no $id")?;
    assert!(
        address
            .get("examples")
            .and_then(Value::as_array)
            .is_some_and(|examples| examples.contains(id)),
        "{address}"
    );
    let format = Value::from("$format");
    for required in [
        schema.pointer("/required"),
        schema.pointer("/properties/order/required"),
    ] {
        assert!(
            required
                .and_then(Value::as_array)
                .is_some_and(|keys| keys.contains(&format)),
            "{required:?}"
        );
    }
    assert!(
        schema
            .pointer("/properties/order/properties/$format")
            .is_some()
    );
    Ok(())
}

/// Every property of the schema and the target lists and their entries is
/// read-only and has a title and a description.
#[test]
fn every_property_is_read_only_and_documented() -> TestResult {
    let schema = schema()?;
    let mut pending = vec![(String::new(), &schema)];
    let mut checked = 0_usize;
    while let Some((path, node)) = pending.pop() {
        if let Some(properties) = node.get("properties").and_then(Value::as_object) {
            for (key, property) in properties {
                pending.push((format!("{path}/properties/{key}"), property));
            }
        }
        if let Some(value) = node.get("additionalProperties") {
            pending.push((format!("{path}/additionalProperties"), value));
        }
        if let Some(items) = node.get("items") {
            pending.push((format!("{path}/items"), items));
        }
        assert_eq!(node.get("readOnly"), Some(&Value::Bool(true)), "{path}");
        assert!(node.get("title").is_some_and(Value::is_string), "{path}");
        assert!(
            node.get("description").is_some_and(Value::is_string),
            "{path}"
        );
        checked = checked.saturating_add(1);
    }
    assert_eq!(checked, 9, "the walk did not reach every property");
    Ok(())
}

/// The schema file is in the format of kizz's stable JSON writer, indent 2.
#[test]
fn the_schema_is_stable_json() -> TestResult {
    let text = fs::read_to_string(SCHEMA_FILE)?;
    assert_eq!(kizz_core::stable_json(&schema()?, 2)?, text);
    Ok(())
}

/// The exact bytes a successful build writes validate against the schema with no
/// error, `$schema` included, and their `$schema` is the schema's `$id`; so does
/// the example of the specification.
#[test]
fn the_file_kizz_writes_validates() -> TestResult {
    let project = Project::new(&LEARNING)?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let bytes = project.preload()?.ok_or("no file")?;
    let written: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(schema_errors(&written)?, Vec::<String>::new());
    assert_eq!(written.get("$schema"), schema()?.get("$id"));
    let example: Value = serde_json::from_str(EXAMPLE)?;
    assert_eq!(schema_errors(&example)?, Vec::<String>::new());
    Ok(())
}

/// The schema accepts a newer file: an unknown section, an unknown `$` key and
/// `$format` beyond the current version at both levels.
#[test]
fn the_schema_accepts_newer_files() -> TestResult {
    let newer = serde_json::json!({
        "$format": 2,
        "$later": true,
        "durations": {"$format": 1, "tasks": []},
        "order": {"$format": 3, "later": []},
    });
    assert_eq!(schema_errors(&newer)?, Vec::<String>::new());
    Ok(())
}

/// The schema rejects missing metadata and invalid task lists.
#[test]
fn the_schema_rejects_missing_required_keys() -> TestResult {
    let invalid = [
        serde_json::json!({"order": {"$format": 1, "edges": []}}),
        serde_json::json!({"$format": 1, "order": {"$format": 2}}),
        serde_json::json!({
            "$format": 1,
            "order": {"$format": 2, "targets": {"ci": ["kizz.md#test", 1]}},
        }),
    ];
    for file in invalid {
        assert!(!schema_errors(&file)?.is_empty(), "{file}");
    }
    Ok(())
}
