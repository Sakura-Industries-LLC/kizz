// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz run`, which run the built binary with the real Linux
//! tracer on fixture projects, its observation report of `--output` included.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another. Every run gets an explicit environment that holds only
//! `KIZZ_CACHE_DIR`, set to that cache, and `PATH`, which the tasks inherit to find
//! their programs, apart from the task of a `run()` without `PATH`, and runs with
//! `--color never --no-banner`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, lock and print"
)]

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    io::{self, BufRead as _, BufReader, Lines, Write as _},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use kizz_store::{
    CacheLock, LOCK_FILE_NAME, LockDetails, NotCachedReason, RunReason, StepRecord, Store,
};
use serde_json::Value;
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The first line of every task's body but [`GREET`]'s, which writes it out, so
/// its commands find their programs.
const INHERIT_PATH: &str = "env.inherit(\"PATH\")";

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The one-line reason of a command that never ran.
const NEVER_RUN: &str = "never run: there is no record for this step";

/// A task named `greet`, whose first command prints its arguments and whose
/// second writes to standard error; its block opens on line 3.
const GREET: &str = "# Greet

```starlark greet runnable
env.inherit(\"PATH\")
run(\"echo\", \"args:\", *task.args)
run(\"sh\", \"-c\", \"echo to-error >&2\")
```
";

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

/// A project and a cache, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved, as `kizz` sees its
    /// working directory.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

/// The text of `lines`, each ended with a newline.
fn text(lines: &[&str]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The line `kizz run` prints for step `step`, whose command is `command`, as it
/// starts to run for `reason`.
fn run_line(
    command: &str,
    step: usize,
    reason: &str,
) -> String {
    format!("run `{command}` (step {step}): {reason}")
}

/// The line `kizz run` prints for step `step`, whose command is `command`, when it
/// comes from the cache.
fn cached_line(
    command: &str,
    step: usize,
) -> String {
    format!("cached `{command}` (step {step})")
}

impl Project {
    /// An empty project and an empty cache.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        })
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Write a `kizz.md` at `relative` with one task under the heading `heading`,
    /// whose info string is `starlark` and `info`, and whose body follows
    /// `env.inherit("PATH")`; the block opens on line 3.
    fn task(
        &self,
        relative: &str,
        heading: &str,
        info: &str,
        body: &str,
    ) -> TestResult {
        self.write(
            relative,
            &format!("# {heading}\n\n```starlark {info}\n{INHERIT_PATH}\n{body}\n```\n"),
        )
    }

    /// The command that runs `kizz --color never --no-banner` with `args` in the
    /// directory `dir` of the project, with the project's cache, `PATH`, and no other
    /// environment.
    fn command(
        &self,
        dir: &str,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .current_dir(self.root.join(dir))
            .stdin(Stdio::null());
        command
    }

    /// Run `kizz` with `args` in the directory `dir` of the project.
    fn run(
        &self,
        dir: &str,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = self.command(dir, args).output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Start `kizz` with `args` in the project, with piped output, and wait until
    /// its task's command prints `started`. Returns the process, the lines before
    /// `started`, and the rest of its standard output, which the caller keeps
    /// reading, so `kizz` can still write to it.
    fn start(
        &self,
        args: &[&str],
    ) -> TestResult<(Child, Vec<String>, Lines<BufReader<ChildStdout>>)> {
        let mut child = self
            .command("", args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        let mut lines = BufReader::new(stdout).lines();
        let mut before = Vec::new();
        loop {
            let line = lines
                .next()
                .ok_or("kizz ended before its command started")??;
            if line == "started" {
                break;
            }
            before.push(line);
        }
        Ok((child, before, lines))
    }

    /// Every step record in the cache, with the database closed again.
    fn step_records(&self) -> TestResult<Vec<StepRecord>> {
        let store = Store::open(self.cache.path())?;
        let records = {
            let txn = store.read()?;
            txn.scan::<StepRecord>(&[])?
        };
        store.close()?;
        Ok(records.into_iter().map(|(_, record)| record).collect())
    }

    /// Whether the lock file is in the cache.
    fn has_lock_file(&self) -> bool {
        self.cache.path().join(LOCK_FILE_NAME).exists()
    }
}

/// `kizz run NAME -- a b` prints each command's line before its output, live, and
/// the arguments reach the first command through the program's `task.args`; a
/// second run prints each command as cached and replays its stored output,
/// standard error on standard error; `--no-cache` runs every command again with
/// its reason, and `--explain` prints the full reasons, also of cached commands;
/// other arguments run the command that they change, with the changed words as its
/// reason, and leave the other one cached.
#[test]
fn run_shows_each_command_and_its_output_then_replays_it_from_the_cache() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", GREET)?;
    let echo = "echo args: a b";
    let error = "sh -c echo to-error >&2";

    let first = project.run("", &["run", "greet", "--", "a", "b"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        first.stdout,
        text(&[
            &run_line(echo, 1, NEVER_RUN),
            "args: a b",
            &run_line(error, 2, NEVER_RUN),
            "run succeeded: kizz.md:3 (Greet); 2 commands ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "to-error\n", "{first:?}");

    let second = project.run("", &["run", "greet", "--", "a", "b"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        second.stdout,
        text(&[
            &cached_line(echo, 1),
            "args: a b",
            &cached_line(error, 2),
            "run succeeded: kizz.md:3 (Greet); 0 commands ran, 2 cached",
        ])
    );
    assert_eq!(second.stderr, "to-error\n", "{second:?}");

    let forced = project.run("", &[
        "run",
        "--no-cache",
        "--explain",
        "greet",
        "--",
        "a",
        "b",
    ])?;
    assert_eq!(forced.status, Some(0), "{forced:?}");
    assert_eq!(
        forced.stdout,
        text(&[
            &format!("run `{echo}` (step 1)"),
            "  ran because:",
            "    `kizz run --no-cache` was given",
            "args: a b",
            &format!("run `{error}` (step 2)"),
            "  ran because:",
            "    `kizz run --no-cache` was given",
            "run succeeded: kizz.md:3 (Greet); 2 commands ran, 0 cached",
        ])
    );
    assert_eq!(forced.stderr, "to-error\n", "{forced:?}");
    let records = project.step_records()?;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(
        records
            .iter()
            .all(|record| record.reason == RunReason::RunNoCache && record.not_cached.is_none()),
        "{records:?}"
    );

    let explained = project.run("", &["run", "--explain", "greet", "--", "a", "b"])?;
    assert_eq!(explained.status, Some(0), "{explained:?}");
    assert_eq!(
        explained.stdout,
        text(&[
            &cached_line(echo, 1),
            "  cached: no recorded input changed",
            "args: a b",
            &cached_line(error, 2),
            "  cached: no recorded input changed",
            "run succeeded: kizz.md:3 (Greet); 0 commands ran, 2 cached",
        ])
    );

    let other = project.run("", &["run", "greet", "--", "c"])?;
    assert_eq!(other.status, Some(0), "{other:?}");
    assert_eq!(
        other.stdout,
        text(&[
            &run_line("echo args: c", 1, "the arguments changed (2 words)"),
            "args: c",
            &cached_line(error, 2),
            "run succeeded: kizz.md:3 (Greet); 1 command ran, 1 cached",
        ])
    );
    // The one-line reason counts the words; `--explain` names each, one to a line.
    let explained = project.run("", &["run", "--explain", "greet", "--", "d"])?;
    assert_eq!(explained.status, Some(0), "{explained:?}");
    assert!(
        explained.stdout.contains("  the arguments changed:\n")
            && explained.stdout.contains("  word 3: `c` became `d`\n"),
        "{explained:?}"
    );
    Ok(())
}

/// The task the fewest directory levels below the current directory wins, and
/// only the tasks under the current directory count; a task without targets is
/// never built, but `kizz run` runs it.
#[test]
fn the_nearest_task_of_the_name_runs() -> TestResult {
    let project = Project::new()?;
    project.task(
        "sub/kizz.md",
        "Near",
        "pick runnable",
        "run(\"echo\", \"near\")",
    )?;
    project.task(
        "sub/deeper/down/kizz.md",
        "Far",
        "pick runnable",
        "run(\"echo\", \"far\")",
    )?;

    let near = project.run("", &["run", "pick"])?;
    assert_eq!(near.status, Some(0), "{near:?}");
    assert_eq!(
        near.stdout,
        text(&[
            &run_line("echo near", 1, NEVER_RUN),
            "near",
            "run succeeded: sub/kizz.md:3 (Near); 1 command ran, 0 cached",
        ])
    );

    let far = project.run("sub/deeper", &["run", "pick"])?;
    assert_eq!(far.status, Some(0), "{far:?}");
    assert_eq!(
        far.stdout,
        text(&[
            &run_line("echo far", 1, NEVER_RUN),
            "far",
            "run succeeded: down/kizz.md:3 (Far); 1 command ran, 0 cached",
        ])
    );
    Ok(())
}

/// A task that fails exits with status 1; a word after the name without `--`, an
/// unknown name, a tie, and a configuration error elsewhere in the tree are usage
/// errors with status 2, which run nothing.
#[test]
fn exit_statuses_follow_kizz_build() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", GREET)?;
    project.task(
        "fail/kizz.md",
        "Fail",
        "fail runnable",
        "run(\"false\", expect = [0])",
    )?;
    project.task("a/kizz.md", "A", "dup runnable", "run(\"echo\", \"a\")")?;
    project.task("b/kizz.md", "B", "dup runnable", "run(\"echo\", \"b\")")?;

    let failed = project.run("", &["run", "fail"])?;
    assert_eq!(failed.status, Some(1), "{failed:?}");
    assert!(
        failed
            .stdout
            .ends_with("run failed: fail/kizz.md:3 (Fail); 1 command ran, 0 cached\n"),
        "{failed:?}"
    );
    assert!(
        failed
            .stderr
            .contains("error: fail/kizz.md:3 (Fail) failed:"),
        "{failed:?}"
    );

    let word = project.run("", &["run", "greet", "extra"])?;
    assert_eq!(word.status, Some(2), "{word:?}");
    assert!(word.stderr.contains("right side of"), "{word:?}");
    assert_eq!(word.stdout, "", "{word:?}");

    let unknown = project.run("", &["run", "nothing"])?;
    assert_eq!(unknown.status, Some(2), "{unknown:?}");
    assert!(
        unknown.stderr.contains(
            "error: no runnable task named `nothing` under `.`; the runnable tasks under `.` are: \
             dup, fail, greet"
        ),
        "{unknown:?}"
    );
    assert_eq!(unknown.stdout, "", "{unknown:?}");

    let tie = project.run("", &["run", "dup"])?;
    assert_eq!(tie.status, Some(2), "{tie:?}");
    assert!(
        tie.stderr.contains(
            "error: 2 tasks named `dup` are 1 directory level below `.`, so kizz cannot choose \
             one: a/kizz.md:3 (A), b/kizz.md:3 (B)"
        ),
        "{tie:?}"
    );
    assert_eq!(tie.stdout, "", "{tie:?}");

    project.task("broken/kizz.md", "Broken", "broken bogus=1", "x = 1")?;
    let broken = project.run("", &["run", "greet"])?;
    assert_eq!(broken.status, Some(2), "{broken:?}");
    assert!(
        broken.stderr.contains("unknown task attribute `bogus=1`"),
        "{broken:?}"
    );
    assert_eq!(broken.stdout, "", "{broken:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// `kizz run` of a task whose `run("true")` has no `PATH`, by its name, with or
/// without `--no-cache`, exits with 1, prints the task's error with the message of
/// `NoPathError` once and no line of the form "run `COMMAND` (step N): REASON", and
/// its summary counts no command.
#[test]
fn a_run_without_path_counts_no_command() -> TestResult {
    let project = Project::new()?;
    project.write(
        "kizz.md",
        "# Bare\n\n```starlark bare runnable\nrun(\"true\")\n```\n",
    )?;
    let message = "cannot run `true`: a program name without `/` is looked up in the task \
                   environment's PATH, but the task environment has no PATH; set it with \
                   env.set(\"PATH\", ...) or inherit it with env.inherit(\"PATH\")";

    for args in [&["run", "bare"][..], &["run", "--no-cache", "bare"][..]] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(1), "{args:?}: {run:?}");
        assert_eq!(
            run.stdout,
            text(&["run failed: kizz.md:3 (Bare); 0 commands ran, 0 cached"]),
            "{args:?}"
        );
        assert!(
            !run.stdout.lines().any(|line| line.starts_with("run `")),
            "{args:?}: {run:?}"
        );
        assert_eq!(run.stderr.matches(message).count(), 1, "{args:?}: {run:?}");
        assert!(
            run.stderr.contains("error: kizz.md:3 (Bare) failed:\n"),
            "{args:?}: {run:?}"
        );
        assert!(!run.stderr.contains("run(): run():"), "{args:?}: {run:?}");
    }
    assert!(!project.has_lock_file());
    Ok(())
}

/// A task that ignores the non-zero exit of `run("false")` runs with status 0 and
/// a warning that names `kizz run --fail-unchecked`; with `--fail-unchecked`, the
/// task fails and `kizz run` exits with status 1, and the task's failure, like the
/// warning, names `kizz run --fail-unchecked`, never `kizz build`.
#[test]
fn fail_unchecked_names_kizz_run_and_exits_with_1() -> TestResult {
    let project = Project::new()?;
    project.task("kizz.md", "Ignore", "ignore runnable", "run(\"false\")")?;

    let warned = project.run("", &["run", "ignore"])?;
    assert_eq!(warned.status, Some(0), "{warned:?}");
    assert!(
        warned
            .stderr
            .contains("; `kizz run --fail-unchecked` makes this fail the task\n"),
        "{warned:?}"
    );
    assert!(!warned.stderr.contains("kizz build"), "{warned:?}");

    for args in [
        &["run", "--fail-unchecked", "ignore"][..],
        &["run", "--no-cache", "--fail-unchecked", "ignore"][..],
    ] {
        let failed = project.run("", args)?;
        assert_eq!(failed.status, Some(1), "{args:?}: {failed:?}");
        for part in [
            "error: kizz.md:3 (Ignore) failed:\n  the task program left a non-zero exit \
             unchecked, and `kizz run --fail-unchecked` makes that fail the task\n  command \
             `false`: exit code 1, which the task program never checked: its `run()` has no \
             `expect`, and the program never read the result's `rc` or `signal`\n",
            "; the task fails because `kizz run --fail-unchecked` was given\n",
        ] {
            assert!(
                failed.stderr.contains(part),
                "{part:?} in {args:?}: {failed:?}"
            );
        }
        assert!(
            !failed.stderr.contains("kizz build"),
            "{args:?}: {failed:?}"
        );
        assert!(
            failed.stdout.contains("run failed: kizz.md:3 (Ignore); "),
            "{args:?}: {failed:?}"
        );
    }
    Ok(())
}

/// Ctrl-C stops the running command and the run: kizz exits with status 130,
/// leaves no lock file, and leaves no cache entry for the interrupted command, only
/// the marker that is never a cache hit.
#[test]
fn an_interrupted_run_exits_with_130_and_leaves_no_lock_file() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Wait",
        "wait runnable",
        "run(\"sh\", \"-c\", \"echo started; sleep 30\")",
    )?;
    let (child, before, lines) = project.start(&["run", "wait"])?;
    assert_eq!(before, [run_line(
        "sh -c echo started; sleep 30",
        1,
        NEVER_RUN
    )]);
    let pid = libc::pid_t::try_from(child.id())?;
    // SAFETY: `kill` only sends a signal, here to the `kizz` process this test started
    // and has not yet waited for, so the process ID still names it.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());

    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{rest:?} {stderr}");
    assert_eq!(rest, [
        "run interrupted: kizz.md:3 (Wait); 1 command ran, 0 cached"
    ]);
    assert!(
        stderr.contains("error: the run was interrupted"),
        "{stderr}"
    );
    assert!(!project.has_lock_file());

    let records = project.step_records()?;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = records.first().ok_or("no record")?;
    assert!(
        matches!(record.not_cached, Some(NotCachedReason::Interrupted { .. })),
        "{record:?}"
    );
    Ok(())
}

/// A build started while a run holds the cache lock waits, says at once what it
/// waits for, and runs once the run ends, finding the run's result in the cache.
#[test]
fn a_build_waits_for_a_run_and_says_what_it_waits_for() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Hold",
        "hold tags=[ci] runnable",
        "run(\"sh\", \"-c\", \"echo started; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep \
         0.1; i=$((i + 1)); done\")",
    )?;
    let (first, _, first_lines) = project.start(&["run", "hold"])?;

    let mut second = project
        .command("", &["build", "ci"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = second.stderr.take().ok_or("no standard error")?;
    let mut lines = BufReader::new(stderr).lines();
    let waiting = lines.next().ok_or("the build ended without waiting")??;
    assert!(
        waiting.starts_with(&format!(
            "waiting for the kizz cache, which is in use by process {} ",
            first.id()
        )),
        "{waiting}"
    );
    assert!(
        waiting.ends_with(" --color never --no-banner run hold"),
        "{waiting}"
    );

    project.write("go", "")?;
    let first_rest: Vec<String> = first_lines.collect::<Result<_, _>>()?;
    let first = first.wait_with_output()?;
    assert_eq!(first.status.code(), Some(0), "{first:?} {first_rest:?}");
    assert_eq!(
        first_rest.last().map(String::as_str),
        Some("run succeeded: kizz.md:3 (Hold); 1 command ran, 0 cached"),
        "{first_rest:?}"
    );
    let second = second.wait_with_output()?;
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    assert_eq!(second.status.code(), Some(0), "{second:?} {rest:?}");
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert_eq!(
        support::final_line(&stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached"
    );
    assert_eq!(
        support::untimed(&stdout),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert!(!project.has_lock_file());
    Ok(())
}

/// How long a run of `kizz` that must fail at once may take before the test kills
/// it and fails, so a usage error that waited for the cache lock cannot hang the
/// test.
const DEADLINE: Duration = Duration::from_secs(60);

/// A task named `report` whose program reads `in.txt` and checks whether
/// `missing.txt` exists, then runs `echo cached`, which a first run caches, and
/// `cat in.txt`, which runs on every run; its block opens on line 3.
const REPORT: &str = "# Report

```starlark report runnable
env.inherit(\"PATH\")
fs.read(\"in.txt\")
fs.exists(\"missing.txt\")
run(\"echo\", \"cached\")
run(\"cat\", \"in.txt\", always = True)
```
";

impl Project {
    /// Run `kizz` with `args` in the project and wait at most [`DEADLINE`] for it to
    /// end; a run that takes longer is killed and fails the test.
    fn run_within(
        &self,
        args: &[&str],
    ) -> TestResult<Run> {
        let mut child = self
            .command("", args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let started = Instant::now();
        while child.try_wait()?.is_none() {
            if started.elapsed() > DEADLINE {
                child.kill()?;
                let output = child.wait_with_output()?;
                return Err(format!(
                    "kizz {args:?} did not end within {DEADLINE:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                )
                .into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The JSON `null`, which [`at`] gives for a pointer that names nothing.
static NULL: Value = Value::Null;

/// The value at `pointer` in `value`, or `null` when it names nothing.
fn at<'v>(
    value: &'v Value,
    pointer: &str,
) -> &'v Value {
    value.pointer(pointer).unwrap_or(&NULL)
}

/// The elements of the JSON array at `pointer` in `value`, none when there is no
/// array there.
fn elements<'v>(
    value: &'v Value,
    pointer: &str,
) -> impl Iterator<Item = &'v Value> + use<'v> {
    at(value, pointer).as_array().into_iter().flatten()
}

/// The outcomes of `kind` for `path` among the JSON observations `observations`,
/// empty when it has none.
fn outcomes(
    observations: &Value,
    path: &Path,
    kind: &str,
) -> BTreeSet<String> {
    let path = path.to_string_lossy();
    elements(observations, "")
        .filter(|observation| at(observation, "/path") == path.as_ref())
        .flat_map(|observation| elements(observation, &format!("/access/{kind}")))
        .filter_map(|outcome| outcome.as_str().map(str::to_owned))
        .collect()
}

/// The outcomes of `kind` for `path` in every program of every process of the
/// command `command` of a hierarchical JSON report.
fn command_outcomes(
    command: &Value,
    path: &Path,
    kind: &str,
) -> BTreeSet<String> {
    elements(command, "/processes")
        .flat_map(|process| elements(process, "/programs"))
        .flat_map(|program| outcomes(at(program, "/observations"), path, kind))
        .collect()
}

/// The set of `names`.
fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// `kizz run --output` writes each of the four renderings of a run with a cached
/// and a running command: the cached command is listed as cached, with `complete`
/// set to `null` and no process, the running one is the root of its own traced
/// process tree, and the task program's own accesses, a read and a missing file's
/// probe with `ENOENT`, are an entry of their own, named as output names the task.
#[test]
fn run_output_writes_each_rendering_with_a_cached_and_a_running_command() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", REPORT)?;
    project.write("in.txt", "input\n")?;
    let first = project.run("", &["run", "report"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(!project.root.join("hierarchical.txt").exists());

    let mut reports = Vec::new();
    for (flags, name) in [
        (&[][..], "hierarchical.txt"),
        (&["--compact"][..], "compact.txt"),
        (&["--json"][..], "hierarchical.json"),
        (&["--json", "--compact"][..], "compact.json"),
    ] {
        let output = format!("--output={name}");
        let args: Vec<&str> = ["run"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain([output.as_str(), "report"])
            .collect();
        let run = project.run("", &args)?;
        assert_eq!(run.status, Some(0), "{name}: {run:?}");
        assert!(
            run.stdout
                .starts_with(&text(&[&cached_line("echo cached", 1), "cached"])),
            "{name}: {run:?}"
        );
        assert!(
            run.stdout.contains("\nrun `cat in.txt` (step 2): "),
            "{name}: {run:?}"
        );
        assert!(
            run.stdout
                .ends_with("input\nrun succeeded: kizz.md:3 (Report); 1 command ran, 1 cached\n"),
            "{name}: {run:?}"
        );
        reports.push(fs::read_to_string(project.root.join(name))?);
    }
    let [
        hierarchical_text,
        compact_text,
        hierarchical_json,
        compact_json,
    ] = reports.as_slice()
    else {
        return Err("expected four reports".into());
    };
    let in_file = project.root.join("in.txt");
    let missing = project.root.join("missing.txt");
    check_text_reports(hierarchical_text, compact_text, &in_file, &missing);
    check_json_reports(hierarchical_json, compact_json, &in_file, &missing)
}

/// Check the text reports of
/// [`run_output_writes_each_rendering_with_a_cached_and_a_running_command`]: the
/// hierarchical one, `hierarchical_text`, lists the cached command, the running one
/// with its process, and the task program's read of `in_file` and probe of
/// `missing`; the compact one, `compact_text`, has no process and combines them.
fn check_text_reports(
    hierarchical_text: &str,
    compact_text: &str,
    in_file: &Path,
    missing: &Path,
) {
    assert!(
        hierarchical_text
            .starts_with("kizz observation report, version 1, hierarchical\ntrace: complete\n"),
        "{hierarchical_text}"
    );
    for part in [
        "\ncommand 1: echo cached\n".to_owned(),
        "\n  trace: cached, not traced\n".to_owned(),
        "\ncommand 2: cat in.txt\n".to_owned(),
        "\n  trace: complete\n".to_owned(),
        "\n  process 1, pid ".to_owned(),
        "\ntask program: kizz.md:3 (Report)\n".to_owned(),
        format!("\n    {}: ok\n", in_file.display()),
        format!("\n    {}: ENOENT\n", missing.display()),
    ] {
        assert!(
            hierarchical_text.contains(&part),
            "{part:?} in {hierarchical_text}"
        );
    }
    assert!(
        compact_text.starts_with("kizz observation report, version 1, compact\ntrace: complete\n"),
        "{compact_text}"
    );
    assert!(!compact_text.contains("\n  process 1"), "{compact_text}");
    for part in [
        "\ntask program: kizz.md:3 (Report)\n".to_owned(),
        format!("\n  {}: ok\n", in_file.display()),
        format!("\n  {}: ENOENT\n", missing.display()),
    ] {
        assert!(compact_text.contains(&part), "{part:?} in {compact_text}");
    }
}

/// Check the JSON reports of
/// [`run_output_writes_each_rendering_with_a_cached_and_a_running_command`]: in
/// both, `hierarchical_json` and `compact_json`, the format, the completeness, the
/// totals, the cached command with `complete` set to `null`, the running command
/// and the task program; in the hierarchical one, the running command's process
/// with its read of `in_file` and the task program's read of `in_file` and probe of
/// `missing`; and in the compact one, no process and the combined observations.
fn check_json_reports(
    hierarchical_json: &str,
    compact_json: &str,
    in_file: &Path,
    missing: &Path,
) -> TestResult {
    let hierarchical: Value = serde_json::from_str(hierarchical_json)?;
    let compact: Value = serde_json::from_str(compact_json)?;
    for (report, mode) in [(&hierarchical, "hierarchical"), (&compact, "compact")] {
        for (pointer, expected) in [
            ("/format", Value::from("kizz-execute")),
            ("/version", Value::from(1)),
            ("/mode", Value::from(mode)),
            ("/complete", Value::Bool(true)),
            ("/totals/commands", Value::from(2)),
            ("/totals/cached", Value::from(1)),
            ("/commands/0/argv", serde_json::json!(["echo", "cached"])),
            ("/commands/0/cached", Value::Bool(true)),
            ("/commands/0/complete", Value::Null),
            ("/commands/1/argv", serde_json::json!(["cat", "in.txt"])),
            ("/commands/1/cached", Value::Bool(false)),
            ("/commands/1/complete", Value::Bool(true)),
            ("/commands/1/outcome/kind", Value::from("exited")),
            ("/task_program/task", Value::from("kizz.md:3 (Report)")),
            ("/commands/0/changed_inputs", serde_json::json!([])),
            ("/commands/1/changed_inputs", serde_json::json!([])),
        ] {
            assert_eq!(at(report, pointer), &expected, "{pointer} in {report}");
        }
    }
    assert_eq!(
        hierarchical.pointer("/commands/0/processes"),
        Some(&Value::Array(Vec::new()))
    );
    let ran = at(&hierarchical, "/commands/1");
    assert_eq!(at(ran, "/processes/0/id"), &Value::from(1), "{ran}");
    assert!(at(ran, "/processes/0/pid").is_u64(), "{ran}");
    assert_eq!(
        command_outcomes(ran, in_file, "read"),
        set(&["ok"]),
        "{ran}"
    );
    let task_program = at(&hierarchical, "/task_program/observations");
    assert_eq!(outcomes(task_program, in_file, "read"), set(&["ok"]));
    assert_eq!(outcomes(task_program, missing, "probe"), set(&["ENOENT"]));
    assert!(
        elements(&compact, "/commands").all(|command| command.get("processes").is_none()),
        "{compact}"
    );
    assert_eq!(compact.pointer("/task_program/observations"), None);
    let combined = at(&compact, "/observations");
    assert_eq!(outcomes(combined, in_file, "read"), set(&["ok"]));
    assert_eq!(outcomes(combined, missing, "probe"), set(&["ENOENT"]));
    Ok(())
}

/// A task named `changed` that runs `echo cached`, which stays cached, and then
/// `cat in.txt`, which runs again when `in.txt` changes; its block opens on line 3.
const CHANGED: &str = "# Changed

```starlark changed runnable
env.inherit(\"PATH\")
run(\"echo\", \"cached\")
run(\"cat\", \"in.txt\")
```
";

/// `kizz run --output` with `--json`, in both modes, gives a command that ran
/// because an input changed its `changed_inputs`, each with the members of the
/// `input` records of `kizz build --json`, the kind and the change text those of
/// the one-line reason that `kizz run` prints; a cached command has an empty
/// list. The text report lists the input under its command, as an explanation
/// shows it.
#[test]
fn run_output_lists_the_changed_inputs_of_a_command() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", CHANGED)?;
    project.write("in.txt", "aaa\n")?;
    let first = project.run("", &["run", "changed"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    let in_file = project.root.join("in.txt");
    let expected = serde_json::json!([{
        "path": in_file.to_string_lossy(),
        "kind": "read",
        "kinds": ["read"],
        "change": "content",
        "detail": "content changed (hash differs)",
        "fields": [],
        "added": [],
        "removed": [],
        "retyped": [],
        "writer": "something outside kizz",
        "self_inflicted": false,
    }]);
    for (content, flags, name) in [
        ("bbb\n", &["--json"][..], "hierarchical.json"),
        ("ccc\n", &["--json", "--compact"][..], "compact.json"),
    ] {
        project.write("in.txt", content)?;
        let output = format!("--output={name}");
        let args: Vec<&str> = ["run"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain([output.as_str(), "changed"])
            .collect();
        let run = project.run("", &args)?;
        assert_eq!(run.status, Some(0), "{name}: {run:?}");
        assert!(
            run.stdout.contains(
                "\nrun `cat in.txt` (step 2): read `in.txt`: content changed (hash differs)"
            ),
            "{name}: {run:?}"
        );
        let report: Value = serde_json::from_str(&fs::read_to_string(project.root.join(name))?)?;
        assert_eq!(at(&report, "/commands/0/cached"), &Value::Bool(true));
        assert_eq!(
            at(&report, "/commands/0/changed_inputs"),
            &serde_json::json!([])
        );
        assert_eq!(
            at(&report, "/commands/1/changed_inputs"),
            &expected,
            "{name}"
        );
    }
    project.write("in.txt", "ddd\n")?;
    let run = project.run("", &["run", "--output=report.txt", "changed"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let text = fs::read_to_string(project.root.join("report.txt"))?;
    let entry = format!(
        "\n  trace: complete\n  1 input changed:\n    read  `{}`: content changed (hash differs); last \
         written by something outside kizz\n",
        in_file.display()
    );
    assert!(text.contains(&entry), "{entry:?} in {text}");
    Ok(())
}

/// `kizz run --output` of a task whose command connects to a loopback listener
/// with `network` unset fails the run and still writes the report: with
/// `--json`, in both modes, the report's one command, the next step never having
/// run, holds the denial with the loopback address and port, the protocol `tcp`
/// and the reason `not_allowed`; the text report shows the same on one line under
/// the command. The listener accepts nothing.
#[test]
fn run_output_of_a_denied_command_holds_the_denial() -> TestResult {
    let project = Project::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    project.task(
        "kizz.md",
        "Connect",
        "connect runnable",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", expect = [0])\nrun(\"sh\", \
             \"-c\", \"echo made > marker.txt\")"
        ),
    )?;
    for (flags, name) in [
        (&["--json"][..], "hierarchical.json"),
        (&["--json", "--compact"][..], "compact.json"),
    ] {
        let output = format!("--output={name}");
        let args: Vec<&str> = ["run"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain([output.as_str(), "connect"])
            .collect();
        let run = project.run("", &args)?;
        assert_eq!(run.status, Some(1), "{name}: {run:?}");
        let report: Value = serde_json::from_str(&fs::read_to_string(project.root.join(name))?)?;
        assert_eq!(
            elements(&report, "/commands").count(),
            1,
            "{name}: {report}"
        );
        let denial = at(&report, "/commands/0/denial");
        assert_eq!(at(denial, "/system_call"), "connect", "{name}: {denial}");
        assert_eq!(at(denial, "/protocol"), "tcp", "{name}: {denial}");
        assert_eq!(at(denial, "/address"), "127.0.0.1", "{name}: {denial}");
        assert_eq!(at(denial, "/port"), &Value::from(port), "{name}: {denial}");
        assert_eq!(
            at(denial, "/peer_address"),
            &Value::Null,
            "{name}: {denial}"
        );
        assert_eq!(at(denial, "/reason"), "not_allowed", "{name}: {denial}");
        assert!(
            at(denial, "/program")
                .as_str()
                .is_some_and(|program| program.starts_with('/')),
            "{name}: {denial}"
        );
        assert!(at(denial, "/pid").is_u64(), "{name}: {denial}");
        assert_eq!(
            at(denial, "/process").is_u64(),
            name == "hierarchical.json",
            "{name}: {denial}"
        );
    }
    let run = project.run("", &["run", "--output=report.txt", "connect"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let text = fs::read_to_string(project.root.join("report.txt"))?;
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("  denied"))
        .collect();
    let [line] = lines.as_slice() else {
        return Err(format!("expected one denial line in {text}").into());
    };
    assert!(
        line.starts_with("  denied, process ")
            && line.contains(&format!(": connect to TCP 127.0.0.1:{port} by /"))
            && line.ends_with("): not allowed"),
        "{text}"
    );
    assert!(!project.root.join("marker.txt").exists());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "the listener accepted a connection"
    );
    Ok(())
}

/// The connections of the JSON report `report`: in a hierarchical report those of
/// every program of every process of every command, in a compact one its
/// top-level `connections`.
fn report_connections(report: &Value) -> Vec<&Value> {
    if at(report, "/mode") == "compact" {
        return elements(report, "/connections").collect();
    }
    elements(report, "/commands")
        .flat_map(|command| elements(command, "/processes"))
        .flat_map(|process| elements(process, "/programs"))
        .flat_map(|program| elements(program, "/connections"))
        .collect()
}

/// Whether a run that failed with `report`, the JSON observation report, failed
/// only because the tracer could not inspect the socket, as when a seccomp filter
/// installed before kizz's own refuses `pidfd_getfd`, and
/// `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, which then skips the test with a
/// notice.
fn skipped_uninspectable(report: &Value) -> TestResult<bool> {
    let skip =
        std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
    let uninspectable = elements(report, "/commands")
        .any(|command| at(command, "/denial/reason") == "uninspectable_socket");
    if skip && uninspectable {
        writeln!(
            io::stderr(),
            "NOTICE: the tracer could not inspect the socket, as when a seccomp filter \
             installed before kizz's own refuses `pidfd_getfd`, so \
             KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1 skipped the test"
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// `kizz run --output --json` of a task whose list allows its TCP connect to a
/// loopback listener shows the allowed connection with the protocol `tcp`, in
/// both modes, since the tracer learned the protocol when it checked the call;
/// `kizz execute --json` of the same command, which allows every call unchecked,
/// shows the connection with a `null` protocol. The protocol is live data only:
/// the report has it, the stored record never does. The runs with a list get
/// `KIZZ_TEST_RESOLV_CONF`, naming a `resolv.conf` of the test with only the
/// loopback nameserver `127.0.0.1` at port 1, where nothing listens, so the list
/// never reads the machine's resolver configuration.
#[test]
fn reports_show_the_protocol_of_a_checked_connection_only() -> TestResult {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let port = address.port();
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    let resolver = tempfile::tempdir()?;
    let resolv_conf = resolver.path().join("resolv.conf");
    fs::write(&resolv_conf, "nameserver 127.0.0.1\n")?;
    let resolv_conf = format!("1:{}", resolv_conf.display());
    // Each mode runs in a fresh project and cache, so its step runs instead of
    // coming from the cache, where a report has no connection.
    let connecting = || -> TestResult<Project> {
        let project = Project::new()?;
        project.task(
            "kizz.md",
            "Connect",
            "connect runnable",
            &format!("run(\"bash\", \"-c\", \"{script}\", network = [\"TCP:127.0.0.1:{port}\"])"),
        )?;
        Ok(project)
    };
    for (flags, name) in [
        (&["--json"][..], "hierarchical.json"),
        (&["--json", "--compact"][..], "compact.json"),
    ] {
        let project = connecting()?;
        let output = format!("--output={name}");
        let args: Vec<&str> = ["run"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain([output.as_str(), "connect"])
            .collect();
        let output = project
            .command("", &args)
            .env("KIZZ_TEST_RESOLV_CONF", &resolv_conf)
            .output()?;
        let run = Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        let report: Value = serde_json::from_str(&fs::read_to_string(project.root.join(name))?)?;
        if run.status != Some(0) && skipped_uninspectable(&report)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{name}: {run:?}");
        let connections = report_connections(&report);
        let expected = serde_json::json!({
            "kind": "ip",
            "address": address.to_string(),
            "protocol": "tcp",
        });
        assert!(
            connections.contains(&&expected),
            "{name}: {expected} in {report}"
        );
    }
    let project = Project::new()?;
    let run = project.run("", &[
        "execute",
        "--json",
        "--compact",
        "--output=execute.json",
        "--",
        "bash",
        "-c",
        &script,
    ])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let report: Value =
        serde_json::from_str(&fs::read_to_string(project.root.join("execute.json"))?)?;
    let expected = serde_json::json!({
        "kind": "ip",
        "address": address.to_string(),
        "protocol": null,
    });
    assert!(
        report_connections(&report).contains(&&expected),
        "{expected} in {report}"
    );
    Ok(())
}

/// `--compact` or `--json` without `--output`, a missing directory for `--output`
/// and an `--output` that names a directory are usage errors, with status 2, that
/// run nothing and never wait for the cache lock, also while another process holds
/// it.
#[test]
fn report_usage_errors_exit_with_2_also_while_the_cache_is_locked() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", GREET)?;
    let needs_output =
        "error: --compact and --json shape the report that --output writes, so they need --output";
    let cases = [
        (&["run", "--compact", "greet"][..], needs_output),
        (&["run", "--json", "greet"][..], needs_output),
        (&["run", "--json", "--compact", "greet"][..], needs_output),
        (
            &["run", "--output=missing/report.txt", "greet"][..],
            "error: the directory of --output does not exist: ",
        ),
        (
            &["run", "--output=.", "greet"][..],
            "error: --output names a directory: .",
        ),
    ];
    for locked in [false, true] {
        let lock = if locked {
            Some(CacheLock::acquire(
                project.cache.path(),
                &LockDetails::current(),
                |_| {},
            )?)
        } else {
            None
        };
        for (args, message) in cases {
            let run = project.run_within(args)?;
            assert_eq!(run.status, Some(2), "{args:?}, locked {locked}: {run:?}");
            assert!(
                run.stderr.contains(message),
                "{args:?}, locked {locked}: {run:?}"
            );
            assert!(
                !run.stderr.contains("waiting for the kizz cache"),
                "{args:?}, locked {locked}: {run:?}"
            );
            assert_eq!(run.stdout, "", "{args:?}, locked {locked}: {run:?}");
        }
        if let Some(lock) = lock {
            lock.release()?;
        }
    }
    assert!(!project.root.join("missing").exists());
    assert_eq!(project.step_records()?.len(), 0);
    Ok(())
}

/// A report that cannot be written, because the run's own command removed the
/// directory of `--output`, is an error: a run that otherwise succeeded exits with
/// status 2, and a run that failed keeps its status 1.
#[test]
fn a_report_that_cannot_be_written_makes_a_successful_run_exit_with_2() -> TestResult {
    let project = Project::new()?;
    let report = project.root.join("out/report.txt");
    project.task(
        "kizz.md",
        "Gone",
        "gone runnable",
        "run(\"rmdir\", \"out\")",
    )?;
    fs::create_dir(project.root.join("out"))?;
    let gone = project.run("", &["run", "--output=out/report.txt", "gone"])?;
    assert_eq!(gone.status, Some(2), "{gone:?}");
    assert!(
        gone.stderr.contains(&format!(
            "error: cannot write the report to {}: ",
            report.display()
        )),
        "{gone:?}"
    );
    assert!(
        gone.stdout
            .ends_with("run succeeded: kizz.md:3 (Gone); 1 command ran, 0 cached\n"),
        "{gone:?}"
    );
    assert!(!project.root.join("out").exists());

    project.task(
        "kizz.md",
        "Fail",
        "fail runnable",
        "run(\"sh\", \"-c\", \"rmdir out; exit 3\", expect = [0])",
    )?;
    fs::create_dir(project.root.join("out"))?;
    let failed = project.run("", &["run", "--output=out/report.txt", "fail"])?;
    assert_eq!(failed.status, Some(1), "{failed:?}");
    assert!(
        failed.stderr.contains("error: cannot write the report to "),
        "{failed:?}"
    );
    Ok(())
}

/// An optional argument held in a variable that is `[]` unless `task.args` asks for
/// it: `kizz run` without the switch prints the command without the argument, and
/// the command's output shows that it was not given; with the switch, both show it;
/// and a run without the switch again finds the first command in the cache.
#[test]
fn an_optional_argument_in_a_variable_is_switched_on_and_off() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Greet",
        "greet runnable",
        "loud = [\"loudly\"] if \"loud\" in task.args else []\nrun(\"echo\", \"hello\", loud)",
    )?;

    let plain = project.run("", &["run", "greet"])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(
        plain.stdout,
        text(&[
            &run_line("echo hello", 1, NEVER_RUN),
            "hello",
            "run succeeded: kizz.md:3 (Greet); 1 command ran, 0 cached",
        ])
    );

    let loud = project.run("", &["run", "greet", "--", "loud"])?;
    assert_eq!(loud.status, Some(0), "{loud:?}");
    let lines: Vec<&str> = loud.stdout.lines().collect();
    assert!(
        lines
            .first()
            .is_some_and(|line| line.starts_with("run `echo hello loudly` (step 1): ")),
        "{loud:?}"
    );
    assert_eq!(
        lines.get(1..),
        Some(
            &[
                "hello loudly",
                "run succeeded: kizz.md:3 (Greet); 1 command ran, 0 cached",
            ][..]
        )
    );

    let again = project.run("", &["run", "greet"])?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert_eq!(
        again.stdout,
        text(&[
            &cached_line("echo hello", 1),
            "hello",
            "run succeeded: kizz.md:3 (Greet); 0 commands ran, 1 cached",
        ])
    );
    Ok(())
}

/// `run("echo", ["this", "is", "test"])` and `run(["echo", "this"], "is", "test")`
/// are one step: a task that chooses between them by its `task.args`, which are not
/// part of the task program hash, runs the first form, and a second `kizz run` with
/// the other form prints the command as cached, with one record in the cache.
#[test]
fn equivalent_forms_share_one_cache_record() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Same",
        "same runnable",
        "if \"joined\" in task.args:\n    run([\"echo\", \"this\"], \"is\", \"test\")\nelse:\n    \
         run(\"echo\", [\"this\", \"is\", \"test\"])",
    )?;
    let echo = "echo this is test";

    let first = project.run("", &["run", "same"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        first.stdout,
        text(&[
            &run_line(echo, 1, NEVER_RUN),
            "this is test",
            "run succeeded: kizz.md:3 (Same); 1 command ran, 0 cached",
        ])
    );

    let second = project.run("", &["run", "same", "--", "joined"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        second.stdout,
        text(&[
            &cached_line(echo, 1),
            "this is test",
            "run succeeded: kizz.md:3 (Same); 0 commands ran, 1 cached",
        ])
    );
    let records = project.step_records()?;
    assert_eq!(records.len(), 1, "{records:?}");
    Ok(())
}

/// Explicit untraced commands execute once in each build, including builds with
/// later passes, and retain their nonzero exit, split output and incomplete record.
#[test]
fn untraced_commands_run_once_per_build_and_never_reuse_an_earlier_build() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Untraced",
        "untraced tags=[ci] runnable",
        r#"
result = run("sh", "-c", "printf x >> counter; cat; printf error >&2; exit 7",
    stdin = "input", untraced = True, expect = [7])
if result.stdout != "input" or result.stderr != "error" or result.rc != 7:
    fail("untraced result lost its streams or status")
"#,
    )?;
    for expected in ["x", "xx"] {
        let run = project.run("", &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(fs::read_to_string(project.root.join("counter"))?, expected);
        assert!(!run.stderr.contains("traced incompletely"), "{run:?}");
    }
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err("expected one untraced step record".into());
    };
    assert!(record.spec.untraced);
    assert_eq!(record.reason, RunReason::Untraced);
    assert!(record.not_cached.is_some());
    Ok(())
}

/// The explicit escape hatch allows a nested kizz to trace its own child, while
/// the outer observation report honestly records that it did not observe accesses.
#[test]
fn an_untraced_command_can_use_ptrace_and_reports_incomplete_observation() -> TestResult {
    let project = Project::new()?;
    let nested_cache = tempfile::tempdir()?;
    project.write("input", "nested tracing works\n")?;
    project.task(
        "kizz.md",
        "Nested",
        "nested runnable",
        &format!(
            "run({}, \"execute\", \"--output=nested.txt\", \"--\", \"/bin/cat\", \"input\", \
         env = {{\"KIZZ_CACHE_DIR\": {}}}, untraced = True, expect = [0])",
            serde_json::to_string(env!("CARGO_BIN_EXE_kizz"))?,
            serde_json::to_string(&nested_cache.path())?,
        ),
    )?;
    let run = project.run("", &["run", "--json", "--output=outer.json", "nested"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains("nested tracing works"), "{run:?}");
    let nested = fs::read_to_string(project.root.join("nested.txt"))?;
    assert!(nested.contains("trace: complete"), "{nested}");
    let outer: Value = serde_json::from_str(&fs::read_to_string(project.root.join("outer.json"))?)?;
    assert_eq!(outer["complete"], false, "{outer}");
    assert!(
        outer
            .to_string()
            .contains("dependency tracing explicitly disabled")
    );
    Ok(())
}

/// `kizz run` prints a `print(..., debug=True)` line on standard error, with the
/// task, the line of the call and `pass 1`, and still prints a plain `print()` line
/// at once, on standard output.
#[test]
fn run_prints_a_debug_line_on_standard_error_with_pass_1() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Debug",
        "dbg runnable",
        "print(\"plain\")\nprint(\"here\", debug = True)",
    )?;
    let run = project.run("", &["run", "dbg"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "dbg  kizz.md:6  pass 1: here\n", "{run:?}");
    assert!(
        run.stdout.lines().any(|line| line == "dbg: plain"),
        "{run:?}"
    );
    assert!(!run.stdout.contains("here"), "{run:?}");
    Ok(())
}

/// The standard output of `kizz run --quiet`, which reached its end, with its
/// time fields removed ([`support::untimed`]), after asserting that its final line
/// is its last line ([`support::final_line`]).
fn untimed(run: &Run) -> String {
    let _final = support::final_line(&run.stdout);
    support::untimed(&run.stdout)
}

/// A task named `hello` whose one command prints a line; its block opens on line
/// 3.
const HELLO: &str = "# Hello

```starlark hello runnable
env.inherit(\"PATH\")
run(\"echo\", \"hello-from-echo\")
```
";

/// `kizz run --quiet NAME` prints what a build prints: the task line and the step
/// line, without the command's output, and the final line of a run; a second run
/// prints the `ok:` line and the final line, and replays no stored output;
/// `--no-cache` shows the status `always`.
#[test]
fn run_quiet_prints_the_build_format() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", HELLO)?;

    let first = project.run("", &["run", "--quiet", "hello"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            "hello  kizz.md:3  new  OK",
            "  step 1  echo hello-from-echo  OK",
            "run succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["run", "--quiet", "hello"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 1 task unchanged",
            "run succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    let forced = project.run("", &["run", "--quiet", "--no-cache", "hello"])?;
    assert_eq!(forced.status, Some(0), "{forced:?}");
    assert_eq!(
        untimed(&forced),
        text(&[
            "hello  kizz.md:3  always  OK",
            "  step 1  echo hello-from-echo  OK",
            "run succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(forced.stderr, "", "{forced:?}");
    Ok(())
}

/// `kizz run NAME` (without `--quiet`) prints live output.
#[test]
fn the_global_quiet_keeps_the_live_output_of_run() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", HELLO)?;
    let live = project.run("", &["run", "hello"])?;
    assert_eq!(live.status, Some(0), "{live:?}");
    assert_eq!(
        live.stdout,
        text(&[
            &run_line("echo hello-from-echo", 1, NEVER_RUN),
            "hello-from-echo",
            "run succeeded: kizz.md:3 (Hello); 1 command ran, 0 cached",
        ])
    );
    Ok(())
}

/// A failing task under `kizz run --quiet` prints its failure block after its
/// lines, then `run failed: …`, and exits with status 1, with nothing on standard
/// error.
#[test]
fn run_quiet_holds_the_failure_block() -> TestResult {
    let project = Project::new()?;
    project.task(
        "kizz.md",
        "Fail",
        "fail runnable",
        "run(\"false\", expect = [0])",
    )?;
    let failed = project.run("", &["run", "--quiet", "fail"])?;
    assert_eq!(failed.status, Some(1), "{failed:?}");
    // The paths that looking up `false` did not find depend on the machine: the
    // missing-path line, its count or each path on its own indented line.
    let whole = untimed(&failed);
    let shown: Vec<&str> = whole
        .lines()
        .filter(|line| {
            !line.starts_with("looked for and did not find:") && !line.starts_with("  `")
        })
        .collect();
    assert_eq!(
        text(&shown),
        text(&[
            "fail  kizz.md:3  new  FAIL",
            "  step 1  false  FAIL",
            "━━ FAIL fail  kizz.md:3  step 1 ━━",
            "command: false",
            "cwd: .",
            "exit: 1 (expect accepts 0)",
            "stdout: none",
            "stderr: none",
            "error: run(): command `false`: exit code 1, which `expect` does not accept",
            "   --> kizz.md:5:1",
            "    |",
            "  5 | run(\"false\", expect = [0])",
            "    | ^^^^^^^^^^^^^^^^^^^^^^^^^^",
            "    |",
            "  Traceback (most recent call last):",
            "    * kizz.md:5, in <module>",
            "        run(\"false\", expect = [0])",
            "run failed: 1 task, 1 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(failed.stderr, "", "{failed:?}");
    Ok(())
}

/// An unchecked non-zero exit under `kizz run --quiet` gives one warning line of
/// its kind, before the final line.
#[test]
fn run_quiet_holds_an_unchecked_exit_as_one_warning_line() -> TestResult {
    let project = Project::new()?;
    project.task("kizz.md", "Ignore", "ignore runnable", "run(\"false\")")?;
    let run = project.run("", &["run", "--quiet", "ignore"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            "ignore  kizz.md:3  new  OK",
            "  step 1  false  OK",
            "warning: 1 unchecked non-zero exit (--fail-unchecked fails it); first: kizz.md:3; \
             details: kizz why kizz.md:3",
            "run succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// The exit statuses of [`exit_statuses_follow_kizz_build`] hold under `kizz run
/// --quiet`: 1 for a task that fails, and 2, with nothing run, for a word after the
/// name without `--`, an unknown name and a tie.
#[test]
fn exit_statuses_hold_with_run_quiet() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", GREET)?;
    project.task(
        "fail/kizz.md",
        "Fail",
        "fail runnable",
        "run(\"false\", expect = [0])",
    )?;
    project.task("a/kizz.md", "A", "dup runnable", "run(\"echo\", \"a\")")?;
    project.task("b/kizz.md", "B", "dup runnable", "run(\"echo\", \"b\")")?;
    let failed = project.run("", &["run", "--quiet", "fail"])?;
    assert_eq!(failed.status, Some(1), "{failed:?}");
    assert_eq!(
        support::final_line(&failed.stdout),
        "run failed: 1 task, 1 failed, 1 ran, 0 cached"
    );
    for args in [
        &["run", "--quiet", "greet", "extra"][..],
        &["run", "--quiet", "nothing"][..],
        &["run", "--quiet", "dup"][..],
    ] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert_eq!(run.stdout, "", "{args:?}: {run:?}");
    }
    assert!(!project.has_lock_file());
    Ok(())
}
