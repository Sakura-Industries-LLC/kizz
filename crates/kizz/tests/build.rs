// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz build`, which run the built binary with the real Linux
//! tracer on fixture projects.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another. Every run gets an explicit environment that holds only
//! `KIZZ_CACHE_DIR`, set to that cache, and `PATH`, which the tasks inherit to find
//! their programs. The golden tests run with `--color never --no-banner`.
//!
//! Every task block in these projects starts with `env.inherit("PATH")`, so with a
//! one-line body, the blocks of a `kizz.md` open on lines 3, 10, 17, and so on;
//! only the tests of a `run()` without `PATH` write a block that inherits nothing.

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
    ffi::CString,
    fs,
    io::{self, BufRead as _, BufReader, Lines},
    net::{Ipv4Addr, TcpListener},
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, PermissionsExt as _, symlink},
        net::UnixListener,
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    time::SystemTime,
};

use kizz_core::records::fields_of;
use kizz_store::{
    CacheLock, Change, ChangedRead, Connection, LOCK_FILE_NAME, LockDetails, NotCachedReason,
    PathState, StepRecord, Store, Times,
};
use serde_json::{Value, json};
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The start of every terminal escape sequence.
const ESCAPE: &str = "\u{1b}[";

/// The status of a step or a task that never ran before.
const NEW: &str = "new";

/// The full reason of a command that never ran, as `--explain` gives it.
const NEVER_RUN: &str = "never run: there is no record for this step";

/// The variable that makes [`helper_process`] act as a helper program, which a
/// task runs, instead of doing nothing.
const HELPER_VARIABLE: &str = "KIZZ_BUILD_TEST_HELPER";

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

/// `lines`, owned.
fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// The text of `lines`, each ended with a newline.
fn owned_text(lines: &[String]) -> String {
    let borrowed: Vec<&str> = lines.iter().map(String::as_str).collect();
    text(&borrowed)
}

/// The `error:` lines of a failure block for the Starlark error `message` of the
/// call `source`, a whole statement on line `line` of `kizz.md`: the message, then
/// where it is, then the Starlark stack, as Starlark shows them, indented by two
/// spaces. The stack shows a source longer than 80 characters as its first 77
/// and `...`.
fn starlark_error(
    message: &str,
    line: usize,
    source: &str,
) -> Vec<String> {
    let width = line.to_string().len();
    let margin = " ".repeat(width.saturating_add(1));
    let carets = "^".repeat(source.chars().count());
    let frame = if source.chars().count() > 80 {
        format!("{}...", source.chars().take(77).collect::<String>())
    } else {
        source.to_owned()
    };
    vec![
        format!("error: {message}"),
        format!("  {}--> kizz.md:{line}:1", " ".repeat(width)),
        format!("  {margin}|"),
        format!("  {line} | {source}"),
        format!("  {margin}| {carets}"),
        format!("  {margin}|"),
        "  Traceback (most recent call last):".to_owned(),
        format!("    * kizz.md:{line}, in <module>"),
        format!("        {frame}"),
    ]
}

/// The line `kizz build` prints for a run of a task, without its time field:
/// `name  file:line  [pass N]  status  OK|FAIL`, with the pass field from pass 2 on.
fn task(
    name: &str,
    file_line: &str,
    pass: usize,
    status: &str,
    ok: &str,
) -> String {
    if pass >= 2 {
        format!("{name}  {file_line}  pass {pass}  {status}  {ok}")
    } else {
        format!("{name}  {file_line}  {status}  {ok}")
    }
}

/// The line `kizz build` prints for step `number` of a task, without its time
/// field: `  step N  command  status  OK|FAIL`.
fn step(
    number: usize,
    command: &str,
    status: &str,
    ok: &str,
) -> String {
    format!("  step {number}  {command}  {status}  {ok}")
}

/// The line `kizz build` prints for step `number` of a task whose one step line
/// has the task's status, without its time field: `  step N  command  OK|FAIL`,
/// with no status, which the task line carries.
fn bare_step(
    number: usize,
    command: &str,
    ok: &str,
) -> String {
    format!("  step {number}  {command}  {ok}")
}

/// `command` as a step line shows it: as it is up to 72 characters, and cut in its
/// middle when it is longer, to its first 36, `…` and its last 35.
fn cut(command: &str) -> String {
    let length = command.chars().count();
    if length <= 72 {
        return command.to_owned();
    }
    let mut cut: String = command.chars().take(36).collect();
    cut.push('…');
    cut.extend(command.chars().skip(length.saturating_sub(35)));
    cut
}

/// The line of a kind of warning: `warning: <counted>; first: <at>; details: kizz
/// why <at>`, where `counted` is the count with the kind's text and `at` the
/// `file:line` of the first task of the kind.
fn warning_kind(
    counted: &str,
    at: &str,
) -> String {
    format!("warning: {counted}; first: {at}; details: kizz why {at}")
}

/// The standard output of the build `run`, which reached its end, with its time
/// fields removed ([`support::untimed`]) and only the project's paths in the
/// missing-path lines of its failure blocks ([`project_paths_only`]), after
/// asserting that its final line is its last line ([`support::final_line`]).
fn untimed(run: &Run) -> String {
    let _final = support::final_line(&run.stdout);
    project_paths_only(&support::untimed(&run.stdout))
}

/// The line that starts the missing-path list of a failure block; each path
/// follows on its own line, indented by two spaces.
const LOOKED_FOR: &str = "looked for and did not find:";

/// `output` with the absolute paths left out of each missing-path list, and a
/// list left with none left out whole: the paths a command's loader or shell
/// looks for outside the project, such as `/etc/ld.so.preload`, depend on the
/// machine, while the paths in the project, which the list shows relative to it,
/// do not.
fn project_paths_only(output: &str) -> String {
    let mut kept = String::new();
    let mut list: Option<Vec<&str>> = None;
    for line in output.lines() {
        if let Some(paths) = list.as_mut() {
            if let Some(path) = line.strip_prefix("  `") {
                if !path.starts_with('/') {
                    paths.push(line);
                }
                continue;
            }
            flush_paths(&mut kept, list.take());
        }
        if line == LOOKED_FOR {
            list = Some(Vec::new());
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    flush_paths(&mut kept, list);
    kept
}

/// Append the missing-path list `paths` to `kept` under its line, unless it is
/// absent or empty.
fn flush_paths(
    kept: &mut String,
    paths: Option<Vec<&str>>,
) {
    if let Some(paths) = paths
        && !paths.is_empty()
    {
        kept.push_str(LOOKED_FOR);
        kept.push('\n');
        for path in paths {
            kept.push_str(path);
            kept.push('\n');
        }
    }
}

/// The line `kizz build --explain` prints when pass `pass` begins.
fn pass(pass: usize) -> String {
    format!(
        "pass {pass}: a command ran in pass {}, so every selected task is checked again",
        pass.saturating_sub(1)
    )
}

/// Write `content` to the file `path` through a short child process, `/bin/sh`,
/// and give it the mode `mode`. The test process never holds the file open for
/// writing, so no child that another test starts can hold a copy of a write
/// handle on it when `kizz` executes the file, which would fail with "Text file
/// busy" (`ETXTBSY`).
fn write_through_child(
    path: &Path,
    content: &str,
    mode: u32,
) -> TestResult {
    let status = Command::new("/bin/sh")
        .env_clear()
        .args(["-c", "printf '%s' \"$2\" > \"$1\"", "sh"])
        .arg(path)
        .arg(content)
        .status()?;
    if !status.success() {
        return Err(format!("writing {} failed: {status}", path.display()).into());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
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

    /// Write the `kizz.md` of the directory `dir` with one task of target `ci` for
    /// each heading and body of `tasks`, in order; each body follows
    /// `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        dir: &str,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for (index, (heading, body)) in tasks.iter().enumerate() {
            let name: String = heading
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let name = if name.is_empty() {
                format!("task-{index}")
            } else {
                name
            };
            content.push_str("# ");
            content.push_str(heading);
            content.push_str("\n\n```starlark ");
            content.push_str(&name);
            content.push_str(" tags=[ci]\n");
            content.push_str("env.inherit(\"PATH\")\n");
            content.push_str(body);
            content.push_str("\n```\n\n");
        }
        let file = if dir.is_empty() {
            "kizz.md".to_owned()
        } else {
            format!("{dir}/kizz.md")
        };
        self.write(&file, &content)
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

    /// Start `kizz build ci` in the project, with piped output, and wait until its
    /// task's command creates the file `started` ([`support::wait_for_file`]): a
    /// build echoes no command output live. Returns the process and its standard
    /// output, which the caller keeps reading, so `kizz` can still write to it.
    fn start_build(&self) -> TestResult<(Child, Lines<BufReader<ChildStdout>>)> {
        self.start(self.command("", &["build", "ci"]))
    }

    /// Start `command`, a run of `kizz build`, as [`Self::start_build`] does.
    fn start(
        &self,
        mut command: Command,
    ) -> TestResult<(Child, Lines<BufReader<ChildStdout>>)> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        support::wait_for_file(&self.root.join("started"))?;
        Ok((child, BufReader::new(stdout).lines()))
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

/// Two tasks in the wrong order: the first build prints the line of each task that
/// ran, with its step, and `Use` again in pass 2, whose input `Make` created; the
/// final pass, which runs nothing, prints nothing. The second build runs nothing,
/// so it counts the fully cached tasks; with `--verbose`, it prints the line of
/// each, in the learned order, in place of the count.
#[test]
fn two_tasks_in_the_wrong_order_settle_in_two_passes_then_one() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Use", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "cat out.txt", "OK"),
            &task("Make", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, "sh -c echo made > out.txt", "OK"),
            &task("Use", "kizz.md:3", 2, "changed (1 missing)", "OK"),
            &bare_step(1, "cat out.txt", "OK"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 2 tasks unchanged",
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    let verbose = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(
        untimed(&verbose),
        text(&[
            "Make  kizz.md:10  unchanged  OK",
            "Use  kizz.md:3  unchanged  OK",
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached",
        ])
    );
    assert_eq!(verbose.stderr, "", "{verbose:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// `--explain` narrates the passes and prints the full reasons under the line of
/// every step that ran and of every cached step the first time the build reaches
/// it; the same build without it prints no line that starts with `pass`.
#[test]
fn explain_prints_the_full_reason_for_every_command() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;

    let first = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Use", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "cat out.txt", "OK"),
            "    ran because:",
            &format!("      {NEVER_RUN}"),
            &task("Make", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, "sh -c echo made > out.txt", "OK"),
            "    ran because:",
            &format!("      {NEVER_RUN}"),
            &pass(2),
            &task("Use", "kizz.md:3", 2, "changed (1 missing)", "OK"),
            &bare_step(1, "cat out.txt", "OK"),
            "    ran because:",
            "      1 input changed:",
            "        missing  `out.txt`: looked for and not found, now appeared; last written by \
             step 1 of kizz.md:10 (Make) in this build",
            &pass(3),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );

    let second = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "Make  kizz.md:10  unchanged  OK",
            &step(1, "sh -c echo made > out.txt", "cached", "OK"),
            "    cached: no recorded input changed",
            "Use  kizz.md:3  unchanged  OK",
            &step(1, "cat out.txt", "cached", "OK"),
            "    cached: no recorded input changed",
            "ok: 2 tasks unchanged",
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    // The same project in a fresh cache takes two passes again, without `--explain`.
    let fresh = Project::new()?;
    fresh.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;
    let plain = fresh.run("", &["build", "ci"])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert!(
        plain.stdout.contains("  pass 2  "),
        "the build did not take two passes: {plain:?}"
    );
    assert!(
        !plain.stdout.lines().any(|line| line.starts_with("pass")),
        "{plain:?}"
    );
    let _final = support::final_line(&plain.stdout);
    assert_eq!(second.stderr, "", "{second:?}");
    Ok(())
}

/// The `kizz.md` of [`a_cache_never_task_runs_in_every_build`]: a task marked
/// `cache=never` that reads `in.txt`, and a named task without targets that would
/// write `deployed.txt`.
const CACHE_NEVER_AND_NAMED: &str = "# Fresh

```starlark Fresh tags=[ci] cache=never
env.inherit(\"PATH\")
run(\"cat\", \"in.txt\")
```

# Deploy

```starlark deploy runnable
env.inherit(\"PATH\")
run(\"sh\", \"-c\", \"echo deployed > deployed.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")
```
";

/// With the real tracer, a task marked `cache=never` runs its command in two
/// consecutive builds, whose inputs are unchanged, and `--explain` and `kizz why`
/// give the task option as the reason; `kizz build` never runs a named task without
/// targets, which draws no warning.
#[test]
fn a_cache_never_task_runs_in_every_build() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "input\n")?;
    project.write("kizz.md", CACHE_NEVER_AND_NAMED)?;
    let first = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(
        untimed(&first).starts_with(&text(&[
            &task("Fresh", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "cat in.txt", "OK"),
            "    ran because:",
            &format!("      {NEVER_RUN}"),
        ])),
        "{first:?}"
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let always = text(&[
        &task("Fresh", "kizz.md:3", 1, "always", "OK"),
        &bare_step(1, "cat in.txt", "OK"),
    ]);
    for build in 2..=3 {
        let again = project.run("", &["build", "--explain", "ci"])?;
        assert_eq!(again.status, Some(0), "{build}: {again:?}");
        let again_text = untimed(&again);
        assert!(
            again_text.starts_with(&format!(
                "{always}    ran because:\n      its task is marked `cache=never`\n"
            )),
            "{build}: {again:?}"
        );
        assert_eq!(
            again_text.matches("  step 1  cat in.txt  ").count(),
            1,
            "{build}: {again:?}"
        );
        assert_eq!(again.stderr, "", "{build}: {again:?}");

        let why = project.run("", &["why"])?;
        assert_eq!(why.status, Some(0), "{why:?}");
        assert!(
            support::untimed_why(&why.stdout).contains(&format!(
                "  step 1: `cat in.txt`\n    exit: 0\n    ran {build} times, last at TIME taking \
                 TIME, TIME in total, TIME on average\n    ran because:\n      its task is \
                 marked `cache=never`\n"
            )),
            "{why:?}"
        );
    }
    let plain = project.run("", &["build", "ci"])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(
        untimed(&plain),
        format!("{always}build succeeded: 1 task, 0 failed, 1 ran, 0 cached\n")
    );
    let records = project.step_records()?;
    assert_eq!(records.len(), 1, "{records:?}");
    let commands: Vec<&[String]> = records
        .iter()
        .map(|record| record.spec.argv.as_slice())
        .collect();
    assert_eq!(commands, [
        ["cat".to_owned(), "in.txt".to_owned()].as_slice()
    ]);
    assert_eq!(
        records.first().map(|record| &record.reason),
        Some(&kizz_store::RunReason::TaskCacheNever)
    );
    assert!(!project.root.join("deployed.txt").exists());
    Ok(())
}

/// A later task's program that changes a cached command's input is work: pass 2
/// starts with a line that says a task program changed a file in pass 1, runs
/// `cat` again, and names the program as the input's last writer; the summary
/// reports the passes, and the next build, in the learned order, settles in one.
#[test]
fn a_task_program_that_changes_an_input_runs_the_command_again() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "old\n")?;
    project.kizz_md("", &[("Use", "run(\"cat\", \"in.txt\")")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Use", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "cat in.txt", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );

    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"in.txt\")"),
        ("Update", "fs.write(\"in.txt\", \"newer text\\n\")"),
    ])?;
    let second = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "Use  kizz.md:3  unchanged  OK",
            &step(1, "cat in.txt", "cached", "OK"),
            "    cached: no recorded input changed",
            &task("Update", "kizz.md:10", 1, "program changed", "OK"),
            "pass 2: a task program changed a file in pass 1, so every selected task is checked \
             again",
            &task("Use", "kizz.md:3", 2, "changed (1 read)", "OK"),
            &bare_step(1, "cat in.txt", "OK"),
            "    ran because:",
            "      1 input changed:",
            "        read  `in.txt`: size changed from 4 to 11 bytes; last written by the program of \
             kizz.md:10 (Update) in this build",
            &pass(3),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    let third = project.run("", &["build", "ci"])?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert_eq!(
        untimed(&third),
        text(&[
            "ok: 2 tasks unchanged",
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached",
        ])
    );
    assert_eq!(third.stderr, "", "{third:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// Building in a subdirectory and then in its parent directory reuses the
/// subdirectory's results.
#[test]
fn building_in_a_subdirectory_then_its_parent_reuses_the_results() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("sub", &[(
        "Sub",
        "run(\"sh\", \"-c\", \"echo sub > sub.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    project.kizz_md("", &[("Top", "run(\"cat\", \"sub/sub.txt\")")])?;

    let sub = project.run("sub", &["build", "ci"])?;
    assert_eq!(sub.status, Some(0), "{sub:?}");
    assert_eq!(
        untimed(&sub),
        text(&[
            &task("Sub", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "sh -c echo sub > sub.txt", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );

    let parent = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(parent.status, Some(0), "{parent:?}");
    assert_eq!(
        untimed(&parent),
        text(&[
            "Top  step 1  cat sub/sub.txt  started",
            &bare_step(1, "cat sub/sub.txt", "OK"),
            "Top: sub",
            &task("Top", "kizz.md:3", 1, NEW, "OK"),
            "  ran because:",
            &format!("    {NEVER_RUN}"),
            "Sub  sub/kizz.md:3  unchanged  OK",
            "build succeeded: 2 tasks, 0 failed, 1 ran, 1 cached",
        ])
    );
    assert_eq!(parent.stderr, "", "{parent:?}");
    Ok(())
}

/// Ctrl-C stops the running command and the build: kizz exits with status 130,
/// leaves no lock file, and leaves no cache entry for the interrupted command, only
/// the marker that is never a cache hit.
#[test]
fn an_interrupted_build_leaves_no_lock_file_and_no_cache_entry() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Wait",
        "run(\"sh\", \"-c\", \": > started; sleep 30\", stream = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let (child, lines) = project.start_build()?;
    let pid = libc::pid_t::try_from(child.id())?;
    // SAFETY: `kill` only sends a signal, here to the `kizz` process this test started
    // and has not yet waited for, so the process ID still names it.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());

    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{rest:?} {stderr}");
    let rest: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    assert_eq!(rest, [
        task("Wait", "kizz.md:3", 1, NEW, "OK").as_str(),
        bare_step(1, "sh -c : > started; sleep 30", "OK").as_str(),
        "build interrupted: 1 task, 0 failed, 1 ran, 0 cached",
    ]);
    assert!(
        stderr.contains("error: the build was interrupted"),
        "{stderr}"
    );
    assert!(!project.has_lock_file());

    let records = project.step_records()?;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = records.first().ok_or("no record")?;
    assert_eq!(record.spec.argv, ["sh", "-c", ": > started; sleep 30"]);
    assert!(
        matches!(record.not_cached, Some(NotCachedReason::Interrupted { .. })),
        "{record:?}"
    );
    Ok(())
}

/// Where the test sends the `SIGINT` of an interruption.
#[derive(Debug, Clone, Copy)]
enum Interrupt {
    /// To the `kizz` process only.
    Process,
    /// To the whole process group of `kizz`, as a terminal sends Ctrl-C; `kizz` runs
    /// in a new process group that it leads, so the signal never reaches the test.
    Group,
}

/// The command of a task that handles `SIGINT`: each `SIGINT` whose handler runs
/// adds a line to `interrupts`, and the handler then takes a few tenths of a second
/// and exits with code 3. Without an interrupt the command runs until the file
/// `stop` exists.
const HANDLES_INTERRUPTS: &str = "trap 'echo interrupt >> interrupts; sleep 0.3; exit 3' INT; : > \
                                  started; while [ ! -e stop ]; do sleep 0.05; done";

/// Interrupt a build whose running command handles `SIGINT`, sending the signal as
/// `interrupt` says: the command receives exactly one `SIGINT`, kizz exits with
/// status 130 and leaves no lock file, and the step's only record is the
/// interrupted marker, with the exit code the command chose.
fn interrupt_a_command_that_handles_it(interrupt: Interrupt) -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Trap",
        &format!("run(\"sh\", \"-c\", \"{HANDLES_INTERRUPTS}\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let mut command = project.command("", &["build", "ci"]);
    if matches!(interrupt, Interrupt::Group) {
        command.process_group(0);
    }
    let (child, lines) = project.start(command)?;
    let pid = libc::pid_t::try_from(child.id())?;
    let target = match interrupt {
        Interrupt::Process => pid,
        Interrupt::Group => pid.checked_neg().ok_or("no process group")?,
    };
    // SAFETY: `kill` only sends a signal, here to the `kizz` process this test
    // started and has not yet waited for, or to the process group it leads, so the
    // process ID still names it.
    let sent = unsafe { libc::kill(target, libc::SIGINT) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());

    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{rest:?} {stderr}");
    let rest: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    assert_eq!(rest, [
        task("Trap", "kizz.md:3", 1, NEW, "OK").as_str(),
        bare_step(1, &cut(&format!("sh -c {HANDLES_INTERRUPTS}")), "OK").as_str(),
        "build interrupted: 1 task, 0 failed, 1 ran, 0 cached",
    ]);
    assert_eq!(
        fs::read_to_string(project.root.join("interrupts"))?,
        "interrupt\n"
    );
    assert!(!project.has_lock_file());

    let records = project.step_records()?;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = records.first().ok_or("no record")?;
    assert_eq!(record.spec.argv, ["sh", "-c", HANDLES_INTERRUPTS]);
    assert_eq!(
        record.not_cached,
        Some(NotCachedReason::InterruptedExited { code: 3 })
    );

    // Once `stop` exists the command ends at once, and the next build runs it again,
    // saying why.
    project.write("stop", "")?;
    let next = project.run("", &["build", "ci"])?;
    assert_eq!(next.status, Some(0), "{next:?}");
    let status = "uncacheable";
    assert_eq!(
        untimed(&next),
        text(&[
            // A build echoes nothing of the command's output live.
            &task("Trap", "kizz.md:3", 1, status, "OK"),
            &bare_step(1, &cut(&format!("sh -c {HANDLES_INTERRUPTS}")), "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ]),
        "{next:?}"
    );
    assert_eq!(
        fs::read_to_string(project.root.join("interrupts"))?,
        "interrupt\n"
    );
    Ok(())
}

/// Ctrl-C sent to the `kizz` process only reaches the running command exactly once.
#[test]
fn the_running_command_receives_an_interrupt_sent_to_kizz_exactly_once() -> TestResult {
    interrupt_a_command_that_handles_it(Interrupt::Process)
}

/// Ctrl-C sent to the whole process group of `kizz`, as a terminal sends it, reaches
/// the running command exactly once.
#[test]
fn the_running_command_receives_an_interrupt_sent_to_the_group_exactly_once() -> TestResult {
    interrupt_a_command_that_handles_it(Interrupt::Group)
}

/// A task that fails because a file it looks for does not exist yet runs again,
/// and succeeds, once a later task creates the file: its failure shows only as
/// `FAIL` on its lines and as an intermediate failure on the final line, with no
/// block, nothing on standard error, and exit status 0.
#[test]
fn a_task_that_fails_for_a_missing_file_runs_again_once_a_later_task_creates_it() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Check", "run(\"cat\", \"gen.txt\", expect = [0])"),
        ("Gen", "run(\"sh\", \"-c\", \"echo gen > gen.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;

    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Check", "kizz.md:3", 1, NEW, "FAIL"),
            &bare_step(1, "cat gen.txt", "FAIL"),
            &task("Gen", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, "sh -c echo gen > gen.txt", "OK"),
            &task("Check", "kizz.md:3", 2, "changed (1 missing)", "OK"),
            &bare_step(1, "cat gen.txt", "OK"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached; intermediate failures: 1",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// A task whose program a later task builds fails, then runs again, and succeeds,
/// once the program exists.
#[test]
fn a_task_whose_program_a_later_task_builds_runs_again_once_it_exists() -> TestResult {
    let project = Project::new()?;
    project.write("gen.sh", "#!/bin/sh\necho generated\n")?;
    fs::set_permissions(
        project.root.join("gen.sh"),
        fs::Permissions::from_mode(0o755),
    )?;
    fs::create_dir_all(project.root.join("bin"))?;
    // The first block has a two-line body, so the second opens on line 11.
    project.kizz_md("", &[
        (
            "Use",
            "env.set(\"PATH\", task.dir + \"/bin\")\nrun(\"gen\")",
        ),
        ("Compile", "run(\"cp\", \"gen.sh\", \"bin/gen\")"),
    ])?;

    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Use", "kizz.md:3", 1, NEW, "FAIL"),
            &bare_step(1, "gen", "FAIL"),
            &task("Compile", "kizz.md:11", 1, NEW, "OK"),
            &bare_step(1, "cp gen.sh bin/gen", "OK"),
            &task("Use", "kizz.md:3", 2, "changed (1 missing)", "OK"),
            &bare_step(1, "gen", "OK"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached; intermediate failures: 1",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// A task that keeps failing with unchanged inputs runs once, then fails from the
/// cache; the build stops with exit status 1 after a pass that runs nothing. Its
/// block, with the path it looked for and did not find, is printed once, after the
/// progress lines, and a second build, which fails from the cache, prints it once
/// again; nothing goes to standard error.
#[test]
fn a_task_that_keeps_failing_runs_once_then_fails_from_the_cache() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Check", "run(\"cat\", \"never.txt\", expect = [0])"),
        ("Fine", "run(\"true\")"),
    ])?;
    let mut block = lines(&[
        "━━ FAIL Check  kizz.md:3  step 1 ━━",
        "command: cat never.txt",
        "cwd: .",
        "exit: 1 (expect accepts 0)",
        "looked for and did not find:",
        "  `never.txt`",
        "stdout: none",
        "stderr:",
        "  cat: never.txt: No such file or directory",
    ]);
    block.extend(starlark_error(
        "run(): command `cat never.txt`: exit code 1, which `expect` does not accept",
        5,
        "run(\"cat\", \"never.txt\", expect = [0])",
    ));

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(1), "{first:?}");
    let mut expected = vec![
        task("Check", "kizz.md:3", 1, NEW, "FAIL"),
        bare_step(1, "cat never.txt", "FAIL"),
        task("Fine", "kizz.md:10", 1, NEW, "OK"),
        bare_step(1, "true", "OK"),
    ];
    expected.extend(block.iter().cloned());
    expected.push("build failed: 2 tasks, 1 failed, 2 ran, 0 cached".to_owned());
    assert_eq!(untimed(&first), owned_text(&expected));
    assert_eq!(first.stderr, "", "{first:?}");

    // A second build has nothing new to try: it fails from the cache at once.
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(1), "{second:?}");
    let mut expected = vec![
        task("Check", "kizz.md:3", 1, "failed before", "FAIL"),
        "ok: 1 task unchanged".to_owned(),
    ];
    expected.extend(block);
    expected.push("build failed: 2 tasks, 1 failed, 1 ran, 1 cached".to_owned());
    assert_eq!(untimed(&second), owned_text(&expected));
    assert_eq!(second.stderr, "", "{second:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// A task that runs `./tool.sh`, an executable script, is cached until
/// `chmod a-x tool.sh` leaves its bytes as they were: the next build runs the step
/// again, its reason names the permission change, and the task fails because the
/// program is not executable: its block names the step and its command, which never
/// started, so it has no `cwd:`, `exit:` or `output:` line.
#[test]
fn a_script_that_loses_its_execute_bits_runs_again_and_fails() -> TestResult {
    let project = Project::new()?;
    let tool = project.root.join("tool.sh");
    write_through_child(&tool, "#!/bin/sh\necho tool\n", 0o755)?;
    project.kizz_md("", &[("Tool", "run(\"./tool.sh\", expect = [0])")])?;

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Tool", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "./tool.sh", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );

    // `chmod a-x`: the mode loses every execute bit, and the bytes stay the same.
    let mode = fs::metadata(&tool)?.permissions().mode();
    fs::set_permissions(&tool, fs::Permissions::from_mode(mode & !0o111))?;
    let third = project.run("", &["build", "ci"])?;
    assert_eq!(third.status, Some(1), "{third:?}");
    let mut expected = lines(&[
        &task("Tool", "kizz.md:3", 1, "changed (1 read)", "FAIL"),
        &bare_step(1, "./tool.sh", "FAIL"),
        "━━ FAIL Tool  kizz.md:3  step 1 ━━",
        "command: ./tool.sh",
    ]);
    expected.extend(starlark_error(
        &format!(
            "run(): program is not executable: {}: Permission denied (os error 13)",
            tool.display()
        ),
        5,
        "run(\"./tool.sh\", expect = [0])",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&third), owned_text(&expected));
    assert_eq!(third.stderr, "", "{third:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// The message of a `run("true")` whose task environment has no `PATH`, which
/// `NoPathError` gives.
const NO_PATH: &str = "cannot run `true`: a program name without `/` is looked up in the task \
                       environment's PATH, but the task environment has no PATH; set it with \
                       env.set(\"PATH\", ...) or inherit it with env.inherit(\"PATH\")";

/// The task `Bare` of target `ci`, whose `run("true")` has no `PATH`, because its
/// program inherits nothing; its block opens on line 3.
const BARE: &str = "# Bare\n\n```starlark bare tags=[ci] runnable\nrun(\"true\")\n```\n";

/// `kizz build` of a task whose `run("true")` has no `PATH` fails before kizz
/// starts anything: it exits with 1, prints the task's line with no step line, then
/// its block, with the Starlark location and the message of `NoPathError` once and
/// no `command:`, `cwd:`, `exit:` or `output:` line, and no "did not settle".
#[test]
fn a_build_whose_run_has_no_path_fails_after_one_pass() -> TestResult {
    let project = Project::new()?;
    project.write("kizz.md", BARE)?;

    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let mut expected = lines(&[
        &task("bare", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL bare  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error(
        &format!("run(): {NO_PATH}"),
        4,
        "run(\"true\")",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stdout.matches(NO_PATH).count(), 1, "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert!(!run.stdout.contains("run(): run():"), "{run:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// With a second task whose command writes a file, the build of a task whose
/// `run("true")` has no `PATH` ends after a second pass that runs nothing: it exits
/// with 1, prints the error once, the task's line once and the lines of the second
/// task, and no "did not settle".
#[test]
fn a_run_without_path_does_not_keep_the_build_from_settling() -> TestResult {
    let project = Project::new()?;
    let make = [
        "# Make",
        "",
        "```starlark Make tags=[ci]",
        "env.inherit(\"PATH\")",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        "```",
    ];
    project.write("kizz.md", &format!("{BARE}\n{}", text(&make)))?;

    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let mut expected = lines(&[
        &task("bare", "kizz.md:3", 1, "program changed", "FAIL"),
        &task("Make", "kizz.md:9", 1, NEW, "OK"),
        &bare_step(1, "sh -c echo made > out.txt", "OK"),
        "━━ FAIL bare  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error(
        &format!("run(): {NO_PATH}"),
        4,
        "run(\"true\")",
    ));
    expected.push("build failed: 2 tasks, 1 failed, 2 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stdout.matches(NO_PATH).count(), 1, "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    for output in [&run.stdout, &run.stderr] {
        assert!(!output.contains("did not settle"), "{run:?}");
        assert!(!output.contains("run(): run():"), "{run:?}");
    }
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "made\n");
    assert!(!project.has_lock_file());
    Ok(())
}

/// A pattern that starts with `~/`, with no `HOME` in kizz's environment, fails its
/// task with the Starlark error of `run()`, which its block shows with its location
/// and the prefix `run(): ` once, and no `command:` line; no output holds
/// `run(): run():`.
#[test]
fn a_pattern_error_has_one_run_prefix() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Home", "run(\"true\", ignore = [\"~/x\"])")])?;

    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let message = "run(): pattern `~/x` starts with `~/`, but the caller environment has no HOME";
    let mut expected = lines(&[
        &task("Home", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL Home  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error(
        message,
        5,
        "run(\"true\", ignore = [\"~/x\"])",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stdout.matches(message).count(), 1, "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert!(!run.stdout.contains("run(): run():"), "{run:?}");
    Ok(())
}

/// The modification and change times of `path`.
fn times(path: &Path) -> TestResult<Times> {
    let metadata = fs::metadata(path)?;
    let nanos = |seconds: i64, nanoseconds: i64| {
        seconds
            .checked_mul(1_000_000_000)
            .and_then(|value| value.checked_add(nanoseconds))
            .ok_or("time out of range")
    };
    Ok(Times {
        mtime_nanos: nanos(metadata.mtime(), metadata.mtime_nsec())?,
        ctime_nanos: nanos(metadata.ctime(), metadata.ctime_nsec())?,
    })
}

/// Give `path` the current time as its modification time, as `touch` does.
fn touch(path: &Path) -> TestResult {
    fs::File::open(path)?.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))?;
    Ok(())
}

/// `run("sh", "-c", "cat in.txt > out.txt", timestamps = True)` runs again after
/// `touch in.txt`, with the old and new times of `in.txt` as its reason, and the
/// same task without the option stays cached. Disable preload saves so changes
/// to the run directory timestamps do not interfere with touching the input.
#[test]
fn a_command_run_with_timestamps_runs_again_after_touch() -> TestResult {
    let copy = "sh -c cat in.txt > out.txt";
    for timestamps in [true, false] {
        let project = Project::new()?;
        project.write("in.txt", "input\n")?;
        let option = if timestamps {
            ", timestamps = True"
        } else {
            ""
        };
        project.kizz_md("", &[(
            "Copy",
            &format!("run(\"sh\", \"-c\", \"cat in.txt > out.txt\"{option}, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
        )])?;
        let first = project.run("", &["build", "--no-save-preload", "ci"])?;
        assert_eq!(first.status, Some(0), "{first:?}");
        assert_eq!(
            untimed(&first),
            text(&[
                &task("Copy", "kizz.md:3", 1, NEW, "OK"),
                &bare_step(1, copy, "OK"),
                "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
            ])
        );
        let cached = text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ]);
        let second = project.run("", &["build", "--no-save-preload", "ci"])?;
        assert_eq!(
            (second.status, untimed(&second)),
            (Some(0), cached.clone()),
            "{second:?}"
        );

        let input = project.root.join("in.txt");
        let old = times(&input)?;
        touch(&input)?;
        let new = times(&input)?;
        assert_ne!(old, new);
        let third = project.run("", &["build", "--no-save-preload", "ci"])?;
        assert_eq!(third.status, Some(0), "{third:?}");
        if timestamps {
            let change = Change::Timestamps { old, new };
            assert_eq!(
                untimed(&third),
                text(&[
                    &task("Copy", "kizz.md:3", 1, "changed (1 read)", "OK"),
                    &bare_step(1, copy, "OK"),
                    "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
                ])
            );
            assert!(change.to_string().starts_with("timestamps changed: "));
        } else {
            assert_eq!(untimed(&third), cached, "{third:?}");
        }
        assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "input\n");
        let fourth = project.run("", &["build", "--no-save-preload", "ci"])?;
        assert_eq!(
            (fourth.status, untimed(&fourth)),
            (Some(0), cached),
            "{fourth:?}"
        );
        assert!(!project.has_lock_file());
    }
    Ok(())
}

/// `kizz build` without a target lists the available targets and exits with
/// status 2, and says so when there is no task.
#[test]
fn build_without_a_target_lists_the_available_targets() -> TestResult {
    let project = Project::new()?;
    project.write(
        "kizz.md",
        "# One\n\n```starlark task-4 tags=[ci,check]\nx = 1\n```\n\n# Two\n\n```starlark task-5 tags=[lint]\nx = 1\n```\n",
    )?;
    let run = project.run("", &["build"])?;
    assert_eq!(run.status, Some(2), "{run:?}");
    assert_eq!(run.stdout, "", "{run:?}");
    assert_eq!(
        run.stderr,
        "error: no tag given; give one or more tags, such as `kizz build fix ci`; the available \
         tags are: check, ci, lint\n"
    );
    assert!(!project.has_lock_file());

    let empty = Project::new()?;
    let run = empty.run("", &["build"])?;
    assert_eq!(run.status, Some(2), "{run:?}");
    assert_eq!(
        run.stderr,
        "error: no tag given; give one or more tags, such as `kizz build fix ci`; there is no \
         build task under `.`\n"
    );
    Ok(())
}

/// A malformed target expression is a usage error with status 2.
#[test]
fn a_malformed_target_expression_is_a_usage_error() -> TestResult {
    let project = Project::new()?;
    let run = project.run("", &["build", "ci+"])?;
    assert_eq!(run.status, Some(2), "{run:?}");
    assert!(
        run.stderr
            .starts_with("error: invalid tag expression `ci+`"),
        "{run:?}"
    );
    Ok(())
}

/// A discovery warning belongs to no task, so it is held and printed whole on
/// standard output, after the `ok:` line and before the final line, once; nothing
/// goes to standard error. With `--color always`, it is colored.
#[test]
fn a_discovery_warning_is_held_and_printed_whole_once() -> TestResult {
    let project = Project::new()?;
    project.write(
        "kizz.md",
        "# Untagged\n\n```starlark orphan\nx = 1\n```\n\n# Task\n\n```starlark task-6 tags=[ci]\nx = 1\n```\n",
    )?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let message = "warning: kizz.md:3 (Untagged): this named starlark block has neither tags nor \
                   `runnable`, so nothing can run it";
    assert_eq!(
        untimed(&run),
        text(&[
            "ok: 1 task unchanged",
            message,
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");

    // The same build with `--color always`, and otherwise the same environment.
    let styled = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(["--color", "always", "--no-banner", "build", "ci"])
        .env_clear()
        .env("KIZZ_CACHE_DIR", project.cache.path())
        .env("PATH", PATH)
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&styled.stdout);
    assert_eq!(styled.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains(ESCAPE), "{stdout}");
    assert!(stdout.contains(message), "{stdout}");
    Ok(())
}

/// `OK` in green, as a styled progress line shows it.
const STYLED_OK: &str = "\u{1b}[32mOK\u{1b}[0m";

/// A line of the banner that no other output contains.
const BANNER_MARKER: &str = "Copyright (c) 2026, Sakura Industries LLC";

/// Run `kizz` with exactly the global options and arguments `args`, with piped
/// output, in a project whose one task sleeps, with the project's cache, `PATH`
/// and the variables `env`.
fn piped_sleep(
    project: &Project,
    args: &[&str],
    env: &[(&str, &str)],
) -> TestResult<Run> {
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", project.cache.path())
        .env("PATH", PATH)
        .envs(env.iter().copied())
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    Ok(Run {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Piped with `--color auto` and without `--no-banner`, a build whose command
/// sleeps prints no banner, starts with its progress line, and holds no carriage
/// return and no escape character: no color and no live status line.
#[test]
fn piped_build_output_has_no_banner_color_or_status_line() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Sleep", "run(\"sleep\", \"0.3\")")])?;
    let run = piped_sleep(&project, &["--color", "auto", "build", "ci"], &[])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains(BANNER_MARKER), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Sleep", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "sleep 0.3", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    for stream in [&run.stdout, &run.stderr] {
        assert!(!stream.contains('\r'), "{run:?}");
        assert!(!stream.contains('\u{1b}'), "{run:?}");
    }
    let again = piped_sleep(&project, &["build", "ci"], &[])?;
    assert!(
        again.stdout.starts_with("ok: 1 task unchanged  "),
        "{again:?}"
    );
    Ok(())
}

/// Piped with `--color always`, a build styles `OK` and prints neither the banner
/// nor the live status line; `NO_COLOR` does not turn `--color always` off, and
/// keeps `--color auto` plain.
#[test]
fn color_always_styles_a_piped_build_without_banner_or_status_line() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Sleep", "run(\"sleep\", \"0.3\")")])?;
    let run = piped_sleep(&project, &["--color", "always", "build", "ci"], &[])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains(STYLED_OK), "{run:?}");
    assert!(!run.stdout.contains(BANNER_MARKER), "{run:?}");
    assert!(!run.stdout.contains('\r'), "{run:?}");
    assert!(!run.stdout.contains("running "), "{run:?}");

    project.kizz_md("", &[("Sleep", "run(\"sleep\", \"0.2\")")])?;
    let plain = piped_sleep(&project, &["--color", "auto", "build", "ci"], &[(
        "NO_COLOR", "1",
    )])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert!(plain.stdout.contains("  OK  "), "{plain:?}");
    assert!(!plain.stdout.contains(ESCAPE), "{plain:?}");

    project.kizz_md("", &[("Sleep", "run(\"sleep\", \"0.1\")")])?;
    let forced = piped_sleep(&project, &["--color", "always", "build", "ci"], &[(
        "NO_COLOR", "1",
    )])?;
    assert_eq!(forced.status, Some(0), "{forced:?}");
    assert!(forced.stdout.contains(STYLED_OK), "{forced:?}");
    Ok(())
}

/// A target expression that selects no task builds nothing, and its warning, which
/// lists the available targets, is printed whole before the final line.
#[test]
fn a_target_that_selects_no_task_warns() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Task", "x = 1")])?;
    let run = project.run("", &["build", "nothing"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            "warning: `nothing` selects no task under `.`; the available tags are: ci",
            "build succeeded: 0 tasks, 0 failed, 0 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// A command whose argument vector changed shows `args changed`: the program
/// reads its argument from `word.txt`, so its text stays the same.
#[test]
fn a_changed_argument_shows_args_changed() -> TestResult {
    let project = Project::new()?;
    project.write("word.txt", "one")?;
    project.kizz_md("", &[("Say", "run(\"echo\", fs.read(\"word.txt\"))")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Say", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "echo one", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    project.write("word.txt", "two")?;
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            &task("Say", "kizz.md:3", 1, "args changed", "OK"),
            &bare_step(1, "echo two", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    Ok(())
}

/// A command whose environment changed shows `env changed (1 variable)`, never the
/// name or the value of the variable on its progress lines; `--verbose` prints the
/// detail under the task line, the name with its old and new values.
#[test]
fn a_changed_environment_shows_its_name_without_the_value() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Token", "env.inherit(\"TOKEN\")\nrun(\"true\")")])?;
    let build = |token: &str, verbose: bool| -> TestResult<Run> {
        let mut args = Vec::new();
        if verbose {
            args.push("--verbose");
        }
        args.extend(["build", "ci"]);
        let output = project.command("", &args).env("TOKEN", token).output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    };
    let first = build("secret-one", false)?;
    assert_eq!(first.status, Some(0), "{first:?}");
    let status = "env changed (1 variable)";
    let changed = text(&[
        &task("Token", "kizz.md:3", 1, status, "OK"),
        &bare_step(1, "true", "OK"),
        "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
    ]);
    let run = build("secret-two", false)?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(untimed(&run), changed, "{run:?}");
    assert!(!run.stdout.contains("secret"), "{run:?}");
    assert!(!run.stdout.contains("TOKEN"), "{run:?}");
    // With `--verbose`, the step's `started` line and its line come first, and the
    // detail follows the task line, which carries the status.
    let run = build("secret-three", true)?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            "Token  step 1  true  started",
            &bare_step(1, "true", "OK"),
            &task("Token", "kizz.md:3", 1, status, "OK"),
            "  ran because:",
            "    the environment changed:",
            "      changed TOKEN from `secret-two` to `secret-three`",
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ]),
        "{run:?}"
    );
    Ok(())
}

/// Act as a helper program when [`HELPER_VARIABLE`] says so, and do nothing
/// otherwise. In mode `x32`, make one system call through the x32 interface, which
/// the tracer cannot decode. In mode `xattr`, read the file `input.txt` and its
/// extended attribute `user.kizz`, and print both.
#[test]
fn helper_process() {
    let mode = std::env::var_os(HELPER_VARIABLE);
    if mode.as_ref().is_some_and(|mode| mode == "x32") {
        // SAFETY: `getpid` takes no arguments; the kernel either runs it or rejects
        // the x32 number with `ENOSYS`.
        let ret = unsafe { libc::syscall(0x4000_0000 | libc::SYS_getpid) };
        eprintln!("x32 getpid returned {ret}");
    }
    if mode.as_ref().is_some_and(|mode| mode == "xattr") {
        let content = fs::read_to_string("input.txt").unwrap();
        let path = CString::new("input.txt").unwrap();
        let name = CString::new("user.kizz").unwrap();
        let mut value = [0_u8; 64];
        // SAFETY: `path` and `name` are NUL-terminated strings, and `value` has room
        // for `value.len()` bytes, which is all the kernel writes.
        let size = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        let size = usize::try_from(size).unwrap();
        println!(
            "{} {}",
            content.trim_end(),
            String::from_utf8_lossy(&value[..size])
        );
    }
}

/// Set the extended attribute `name` of the file at `path` to `value`, as the test
/// itself, outside any build.
fn set_attribute(
    path: &Path,
    name: &str,
    value: &[u8],
) -> TestResult {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let name = CString::new(name)?;
    // SAFETY: `path` and `name` are NUL-terminated strings, and `value` holds
    // `value.len()` bytes, which the kernel only reads.
    let ret = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// With the real tracer, a command that read a file and one of its extended
/// attributes stays cached while nothing changes, runs again when only that
/// attribute's value changes, with the reason naming the attribute, and is cached
/// again afterwards.
#[test]
fn a_command_that_read_an_extended_attribute_runs_again_when_it_changes() -> TestResult {
    let project = Project::new()?;
    project.write("input.txt", "input\n")?;
    let input = project.root.join("input.txt");
    set_attribute(&input, "user.kizz", b"one")?;
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    project.kizz_md("", &[(
        "Attr",
        &format!(
            "run(\"{helper}\", \"helper_process\", \"--exact\", \"--test-threads=1\", env = \
             {{\"{HELPER_VARIABLE}\": \"xattr\"}})"
        ),
    )])?;
    let command = format!("{helper} helper_process --exact --test-threads=1");
    let cached = text(&[
        "ok: 1 task unchanged",
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
    ]);

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(
        untimed(&first).starts_with(&text(&[
            &task("Attr", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, &cut(&command), "OK"),
        ])),
        "{first:?}"
    );
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(untimed(&second), cached, "{second:?}");

    set_attribute(&input, "user.kizz", b"two")?;
    let third = project.run("", &["build", "ci"])?;
    assert_eq!(third.status, Some(0), "{third:?}");
    let changed = "changed (1 read)";
    assert!(
        untimed(&third).starts_with(&text(&[
            &task("Attr", "kizz.md:3", 1, changed, "OK"),
            &bare_step(1, &cut(&command), "OK"),
        ])),
        "{third:?}"
    );
    let fourth = project.run("", &["build", "ci"])?;
    assert_eq!(untimed(&fourth), cached, "{fourth:?}");
    Ok(())
}

/// A command that the tracer traces incompletely gets one warning line, held until
/// the build ends; its result is not cached, so the next build runs it again, says
/// why, and warns again, and with `--verbose` the whole warning follows the line.
#[test]
fn an_incompletely_traced_command_is_a_loud_warning() -> TestResult {
    let project = Project::new()?;
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    project.kizz_md("", &[(
        "Odd",
        &format!(
            "run(\"{helper}\", \"helper_process\", \"--exact\", \"--test-threads=1\", env = \
             {{\"{HELPER_VARIABLE}\": \"x32\"}})"
        ),
    )])?;
    let command = format!("{helper} helper_process --exact --test-threads=1");
    let kind = warning_kind("1 command traced incompletely", "kizz.md:3");

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Odd", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, &cut(&command), "OK"),
            &kind,
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ]),
        "{first:?}"
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    let shown = untimed(&second);
    // The step's `started` line, its line, its output, then the task line.
    assert!(
        shown.starts_with(&format!("Odd  step 1  {}  started\n", cut(&command))),
        "{second:?}"
    );
    assert!(
        shown
            .lines()
            .any(|line| line == "Odd  kizz.md:3  uncacheable  OK"),
        "{second:?}"
    );
    // The detail of the status follows the task line, under `--verbose` only.
    assert!(
        shown.lines().any(|line| {
            line.starts_with("    the previous run could not be cached: incompletely traced: ")
        }),
        "{second:?}"
    );
    assert!(
        !untimed(&first).contains("incompletely traced"),
        "{first:?}"
    );
    let tail: Vec<&str> = shown.lines().rev().take(3).collect();
    let [last, message, line] = tail.as_slice() else {
        return Err(format!("too few lines: {second:?}").into());
    };
    assert_eq!(
        *last, "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        "{second:?}"
    );
    assert_eq!(*line, kind, "{second:?}");
    assert!(
        message.starts_with(&format!(
            "  `{command}` in . was traced incompletely, so its result was not cached and it \
             runs again on the next build: a system call used a non-native interface: "
        )),
        "{message}"
    );
    assert!(message.contains("x32 interface"), "{message}");
    assert_eq!(second.stderr, "", "{second:?}");
    Ok(())
}

/// Tasks that keep changing each other's inputs work in every pass, so pass 3 leaves
/// the same tasks unsettled as pass 2 and the build stops by the early stop, which
/// it names and not the limit; the build names the inputs that kept changing and
/// who writes them on standard output, where failures are, before the final line,
/// and exits with status 1, with nothing on standard error.
#[test]
fn a_build_that_does_not_settle_names_the_changing_inputs() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        (
            "Ping",
            "run(\"sh\", \"-c\", \"cat b.txt; date +%s%N > a.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
        (
            "Pong",
            "run(\"sh\", \"-c\", \"cat a.txt; date +%s%N > b.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let ping = "sh -c cat b.txt; date +%s%N > a.txt";
    let reply = "sh -c cat a.txt; date +%s%N > b.txt";
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Ping", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, ping, "OK"),
            &task("Pong", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, reply, "OK"),
            &task("Ping", "kizz.md:3", 2, "changed (1 missing)", "OK"),
            &bare_step(1, ping, "OK"),
            &task("Pong", "kizz.md:10", 2, "changed (1 read)", "OK"),
            &bare_step(1, reply, "OK"),
            &task("Ping", "kizz.md:3", 3, "changed (1 read)", "OK"),
            &bare_step(1, ping, "OK"),
            &task("Pong", "kizz.md:10", 3, "changed (1 read)", "OK"),
            &bare_step(1, reply, "OK"),
            "the build did not settle: pass 3 left the same tasks unsettled as pass 2",
            "  these inputs kept changing:",
            "  `a.txt`, read by step 1 of kizz.md:10 (Pong), last written by step 1 of kizz.md:3 \
             (Ping) in this build",
            "  `b.txt`, read by step 1 of kizz.md:3 (Ping), last written by step 1 of kizz.md:10 \
             (Pong) in this build",
            "build did not settle: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// One task whose program changes its own input on every run works in every pass,
/// so the build stops by the early stop at the end of pass 3, names the task and the
/// path it keeps changing, and does not mention the limit.
#[test]
fn a_task_that_changes_its_own_input_stops_by_the_early_stop() -> TestResult {
    let project = Project::new()?;
    project.write("count.txt", "")?;
    project.kizz_md("", &[(
        "Count",
        "fs.write(\"count.txt\", fs.read(\"count.txt\") + \"+\")",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let output = untimed(&run);
    let tail: Vec<&str> = output.lines().rev().take(4).collect();
    let [last, file, heading, first] = tail.as_slice() else {
        return Err(format!("too few lines: {run:?}").into());
    };
    assert!(
        last.starts_with("build did not settle: 1 task, "),
        "{run:?}"
    );
    assert_eq!(
        [*first, *heading, *file],
        [
            "the build did not settle: pass 3 left the same tasks unsettled as pass 2",
            "  task programs kept changing these files:",
            "  `count.txt`, written by the program of kizz.md:3 (Count)",
        ],
        "{run:?}"
    );
    assert!(!output.contains("limit"), "{run:?}");
    assert!(!output.contains("pass 4"), "{run:?}");
    assert_eq!(fs::read_to_string(project.root.join("count.txt"))?, "+++");
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// Write the tasks `Reader`, which reads `m.txt` with a command, and `Osc`, whose
/// program appends to `b.txt` on every run and changes `m.txt` on every second run,
/// so `Reader` works in every second pass only and the early stop never applies.
fn oscillation(project: &Project) -> TestResult {
    project.write("b.txt", "")?;
    project.kizz_md("", &[
        (
            "Reader",
            "run(\"sh\", \"-c\", \"cat m.txt 2>/dev/null; true\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
        (
            "Osc",
            "b = fs.read(\"b.txt\")\nfs.write(\"b.txt\", b + \"+\")\nfs.write(\"m.txt\", \
             str(len(b) // 2))",
        ),
    ])
}

/// An oscillation whose working tasks differ from pass to pass stops at the limit
/// that `--max-passes=4` sets, after pass 4, and names the rule, the tasks and the
/// paths.
#[test]
fn an_oscillation_stops_at_the_limit_of_max_passes() -> TestResult {
    let project = Project::new()?;
    oscillation(&project)?;
    let run = project.run("", &["build", "--max-passes=4", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let output = untimed(&run);
    assert!(
        output.lines().any(|line| {
            line == "the build did not settle: it reached the limit of 4 passes \
                     (--max-passes), and pass 4 still ran a command, and a task program \
                     still changed a file"
        }),
        "{run:?}"
    );
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("  `m.txt`, read by step 1 of kizz.md:3 (Reader)")),
        "{run:?}"
    );
    assert!(
        output
            .lines()
            .any(|line| line == "  `b.txt`, written by the program of kizz.md:10 (Osc)"),
        "{run:?}"
    );
    assert!(!output.contains("pass 5"), "{run:?}");
    assert!(!output.contains("left the same tasks"), "{run:?}");
    assert_eq!(fs::read_to_string(project.root.join("b.txt"))?, "++++");
    Ok(())
}

/// `--max-passes=0`, `-1` and `x` are usage errors that run nothing; with
/// `--max-passes=1`, a build that runs a command fails by the limit, and the next
/// build, which runs nothing, succeeds.
#[test]
fn max_passes_is_checked_and_one_pass_allows_only_a_build_that_runs_nothing() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Touch", "run(\"touch\", \"ran.txt\")")])?;
    for value in ["0", "-1", "x"] {
        let option = format!("--max-passes={value}");
        let run = project.run("", &["build", &option, "ci"])?;
        assert_eq!(run.status, Some(2), "{option}: {run:?}");
        assert!(!project.root.join("ran.txt").exists(), "{option}");
    }
    let first = project.run("", &["build", "--max-passes=1", "ci"])?;
    assert_eq!(first.status, Some(1), "{first:?}");
    assert!(
        untimed(&first).lines().any(|line| {
            line == "the build did not settle: it reached the limit of 1 pass (--max-passes), \
                     and pass 1 still ran a command"
        }),
        "{first:?}"
    );
    let second = project.run("", &["build", "--max-passes=1", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    Ok(())
}

/// A command that reads `/dev/stdin` and `/dev/fd/3`, which lead into `/proc/self`,
/// is cached on the next build: only the `/proc` objects they reach are untracked,
/// not the state of whatever `kizz` itself has open under those numbers, and the
/// links `/dev/stdin` and `/dev/fd` are recorded with their targets.
#[test]
fn a_command_that_reads_dev_fd_paths_is_cached_on_the_next_build() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Descriptors",
        "run(\"sh\", \"-c\", \"cat /dev/stdin; exec 3</dev/null; cat /dev/fd/3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let command = "sh -c cat /dev/stdin; exec 3</dev/null; cat /dev/fd/3";

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Descriptors", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, command, "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err(format!("expected one step record: {records:?}").into());
    };
    let state = |path: &str| {
        record
            .observations
            .iter()
            .find(|observation| observation.path == Path::new(path))
            .map(|observation| observation.state.clone())
            .ok_or_else(|| format!("no observation of {path}: {record:?}"))
    };
    let link_into_proc = |link: &str| -> TestResult<PathState> {
        Ok(PathState::Symlink {
            target: fs::read_link(link)?,
            pointee: Box::new(PathState::Untracked),
        })
    };
    assert_eq!(state("/dev/fd/3")?, PathState::Untracked);
    assert_eq!(state("/dev/fd")?, link_into_proc("/dev/fd")?);
    assert_eq!(state("/dev/stdin")?, link_into_proc("/dev/stdin")?);

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert!(!project.has_lock_file());
    Ok(())
}

/// Run `kizz build ci` twice in `project`, whose one task runs `command`: the first
/// build must run it again, with the status `status`, and the second must be a
/// cache hit.
fn reruns_then_hits(
    project: &Project,
    command: &str,
    status: &str,
) -> TestResult {
    let rerun = project.run("", &["build", "ci"])?;
    assert_eq!(rerun.status, Some(0), "{rerun:?}");
    assert_eq!(
        untimed(&rerun),
        text(&[
            &task("Links", "kizz.md:3", 1, status, "OK"),
            &bare_step(1, &cut(command), "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    let hit = project.run("", &["build", "ci"])?;
    assert_eq!(hit.status, Some(0), "{hit:?}");
    assert_eq!(
        untimed(&hit),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    Ok(())
}

/// Replace the symbolic link `link` with one to `target`.
fn relink(
    target: &str,
    link: &Path,
) -> TestResult {
    fs::remove_file(link)?;
    symlink(target, link)?;
    Ok(())
}

/// Links that lead into `/proc` stay ordinary dependencies with the real tracer: a
/// command that reads through a final link and a directory link into `/proc` is a
/// cache hit while they are unchanged, and it runs again when the final link is
/// retargeted to a regular file, retargeted back, or replaced by a regular file, and
/// when the directory link is retargeted to a regular directory. The links live
/// outside the project, because discovery follows directory links and would walk
/// all of `/proc`.
#[test]
fn retargeting_or_replacing_a_link_into_proc_runs_the_command_again() -> TestResult {
    let project = Project::new()?;
    let links_dir = tempfile::tempdir()?;
    let links = links_dir.path().canonicalize()?;
    let file_link = links.join("version-link");
    let dir_link = links.join("proc-link");
    fs::write(links.join("input.txt"), "regular input\n")?;
    fs::create_dir(links.join("inputs"))?;
    fs::write(links.join("inputs/version"), "regular version\n")?;
    symlink("/proc/version", &file_link)?;
    symlink("/proc", &dir_link)?;
    let read_file = file_link.display().to_string();
    let read_dir = dir_link.join("version").display().to_string();
    project.kizz_md("", &[(
        "Links",
        &format!("run(\"cat\", \"{read_file}\", \"{read_dir}\")"),
    )])?;
    let command = format!("cat {read_file} {read_dir}");

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Links", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, &cut(&command), "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    let unchanged = project.run("", &["build", "ci"])?;
    assert_eq!(unchanged.status, Some(0), "{unchanged:?}");
    assert_eq!(
        untimed(&unchanged),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );

    let file_changed = "changed (1 read)";
    relink("input.txt", &file_link)?;
    reruns_then_hits(&project, &command, file_changed)?;
    relink("/proc/version", &file_link)?;
    reruns_then_hits(&project, &command, file_changed)?;
    fs::remove_file(&file_link)?;
    fs::write(file_link, "replaced\n")?;
    reruns_then_hits(&project, &command, file_changed)?;
    // The directory link is only followed on the way to `version`, never read.
    relink("inputs", &dir_link)?;
    reruns_then_hits(&project, &command, "changed (1 probe)")?;
    assert!(!project.has_lock_file());
    Ok(())
}

/// The `kizz.md` body of a task that reads `input` and rewrites it with `new`, a
/// command that changes its input once and then leaves it as it is.
const REWRITE_INPUT: &str = "run(\"sh\", \"-c\", \"cat input > output; printf 'new\\\\n' > \
                             input\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")";

/// The command of [`REWRITE_INPUT`] as a step line shows it.
const REWRITE_COMMAND: &str = "sh -c cat input > output; printf 'new\\n' > input";

/// The review's example: a command that reads `input` and then rewrites it with
/// other content. Its result is cached, without a warning and with no status
/// `uncacheable`, and the build runs it again in pass 2, with a reason that names
/// `input` as rewritten by this command; that run writes the same content, so the
/// build settles in two passes and succeeds, and the next build is a cache hit
/// that runs nothing. A second task, which runs once, keeps the build's pass limit
/// above two.
#[test]
fn a_command_that_rewrites_a_file_it_read_settles_in_two_passes() -> TestResult {
    let project = Project::new()?;
    project.write("input", "the old input\n")?;
    project.kizz_md("", &[
        ("Rewrite", REWRITE_INPUT),
        ("Other", "run(\"true\")"),
    ])?;

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Rewrite", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, REWRITE_COMMAND, "OK"),
            &task("Other", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, "true", "OK"),
            &task("Rewrite", "kizz.md:3", 2, "changed (1 read)", "OK"),
            &bare_step(1, REWRITE_COMMAND, "OK"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");
    assert_eq!(fs::read_to_string(project.root.join("output"))?, "new\n");
    assert_eq!(fs::read_to_string(project.root.join("input"))?, "new\n");
    for record in project.step_records()? {
        assert_eq!(record.not_cached, None, "{record:?}");
        assert!(
            record
                .rewritten
                .iter()
                .all(|file| file.content == Some(false)),
            "{record:?}"
        );
    }

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 2 tasks unchanged",
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// `--explain` lists what a step rewrote of its own inputs under the run that
/// rewrote them, `rewrote N of its own inputs:`, each file saying that its content
/// changed and that the step runs again next pass, and the run in pass 2 names each
/// file as rewritten by this command, last written by this command, and its status
/// counts them by kind; `--verbose` prints the same lists under the task lines,
/// pass 2's run listing both files as rewritten with the same content, `kizz why`
/// the reasons of the last run, and no status reads `uncacheable`.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one golden test of the three outputs that show the same lists"
)]
fn a_step_that_rewrites_files_it_read_lists_them_and_runs_again() -> TestResult {
    let body = "run(\"sh\", \"-c\", \"cat a.txt b.txt > output; echo new > a.txt; echo new > \
                b.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")";
    let command = "sh -c cat a.txt b.txt > output; echo new > a.txt; echo new > b.txt";
    let start = || -> TestResult<Project> {
        let project = Project::new()?;
        project.write("a.txt", "old a\n")?;
        project.write("b.txt", "old b\n")?;
        project.kizz_md("", &[("Rewrite", body), ("Other", "run(\"true\")")])?;
        Ok(project)
    };
    let rewrote = |indent: &str| {
        [
            format!("{indent}rewrote 2 of its own inputs:"),
            format!(
                "{indent}  read+write  `a.txt`: rewritten by this command, content changed; runs \
                 again next pass"
            ),
            format!(
                "{indent}  read+write  `b.txt`: rewritten by this command, content changed; runs \
                 again next pass"
            ),
        ]
        .join("\n")
    };
    let rewrote_same = |indent: &str| {
        [
            format!("{indent}rewrote 2 of its own inputs:"),
            format!(
                "{indent}  read+write  `a.txt`: rewritten by this command with the same content"
            ),
            format!(
                "{indent}  read+write  `b.txt`: rewritten by this command with the same content"
            ),
        ]
        .join("\n")
    };
    let ran_again = |indent: &str| {
        let reason = |file: &str| {
            [
                format!(
                    "{indent}    read+write  `{file}`: rewritten by this command, content \
                     changed; last written by this command on its previous run"
                ),
                format!(
                    "{indent}      re-ran because `{file}` changed; this command writes that \
                     file and also reads it"
                ),
            ]
            .join("\n")
        };
        format!(
            "{indent}ran because:\n{indent}  2 inputs changed:\n{}\n{}",
            reason("a.txt"),
            reason("b.txt")
        )
    };

    let plain = start()?;
    let built = plain.run("", &["build", "ci"])?;
    assert_eq!(built.status, Some(0), "{built:?}");
    let shown = untimed(&built);
    assert!(
        shown.contains(&format!(
            "{}\n{}\n",
            task("Rewrite", "kizz.md:3", 2, "changed (2 read)", "OK"),
            bare_step(1, command, "OK")
        )),
        "{built:?}"
    );
    for hidden in [
        "`a.txt`",
        "`b.txt`",
        "rewrote",
        "ran because",
        "uncacheable",
    ] {
        assert!(!shown.contains(hidden), "{hidden} in {built:?}");
    }
    let why = plain.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(why.stdout.contains(&ran_again("    ")), "{why:?}");
    for line in why.stdout.lines() {
        assert!(line.matches('`').count() <= 2, "two paths on {line:?}");
    }

    let explained = start()?.run("", &["build", "--explain", "ci"])?;
    assert_eq!(explained.status, Some(0), "{explained:?}");
    let shown = untimed(&explained);
    assert!(
        shown.contains(&format!(
            "{}\n    ran because:\n      {NEVER_RUN}\n{}\n",
            bare_step(1, command, "OK"),
            rewrote("    ")
        )),
        "{explained:?}"
    );
    assert!(
        shown.contains(&format!(
            "{}\n{}\n{}\n",
            task("Rewrite", "kizz.md:3", 2, "changed (2 read)", "OK"),
            bare_step(1, command, "OK"),
            ran_again("    ")
        )),
        "{explained:?}"
    );
    assert!(!shown.contains("uncacheable"), "{explained:?}");

    let verbose = start()?.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    let shown = untimed(&verbose);
    assert!(
        shown.contains(&format!(
            "{}\n  ran because:\n    {NEVER_RUN}\n{}\n",
            task("Rewrite", "kizz.md:3", 1, NEW, "OK"),
            rewrote("  ")
        )),
        "{verbose:?}"
    );
    assert!(
        shown.contains(&format!(
            "{}\n{}\n{}\n",
            task("Rewrite", "kizz.md:3", 2, "changed (2 read)", "OK"),
            ran_again("  "),
            rewrote_same("  ")
        )),
        "{verbose:?}"
    );
    assert!(!shown.contains("uncacheable"), "{verbose:?}");
    Ok(())
}

/// A command that reads files and then rewrites one with the same bytes, opens
/// another for writing without writing, and only sets the time of a third, takes
/// one pass: its result is cached, its record lists the files with the same
/// content, and the next build is a cache hit.
#[test]
fn a_rewrite_with_the_same_bytes_an_open_for_writing_or_a_new_time_takes_one_pass() -> TestResult {
    let project = Project::new()?;
    project.write("a", "same\n")?;
    project.write("b", "kept\n")?;
    project.write("c", "timed\n")?;
    let script = "cat a b c > /dev/null; printf 'same\\\\n' > a; : >> b; touch -t 200001010000 c";
    project.kizz_md("", &[(
        "Same",
        &format!("run(\"sh\", \"-c\", \"{script}\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let command = "sh -c cat a b c > /dev/null; printf 'same\\n' > a; : >> b; touch -t \
                   200001010000 c";

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Same", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, &cut(command), "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err(format!("expected one record, found {records:?}").into());
    };
    assert_eq!(record.not_cached, None, "{record:?}");
    assert!(
        record
            .rewritten
            .iter()
            .all(|file| file.written && file.content == Some(false)),
        "{record:?}"
    );
    assert!(
        record.rewritten.contains(&ChangedRead {
            path: project.root.join("c"),
            written: true,
            content: Some(false),
        }),
        "{record:?}"
    );

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    Ok(())
}

/// A step that changed its own input in a run that no pass of its build followed,
/// here `kizz run`, runs again in the next build, for that input, rewritten by
/// this command.
#[test]
fn a_step_whose_rewrite_no_pass_followed_runs_again_in_the_next_build() -> TestResult {
    let project = Project::new()?;
    project.write("input", "the old input\n")?;
    project.write(
        "kizz.md",
        &format!(
            "# Rewrite\n\n```starlark rewrite tags=[ci] runnable\nenv.inherit(\"PATH\")\n{REWRITE_INPUT}\n\
             ```\n"
        ),
    )?;
    let ran = project.run("", &["run", "rewrite"])?;
    assert_eq!(ran.status, Some(0), "{ran:?}");
    assert_eq!(fs::read_to_string(project.root.join("input"))?, "new\n");

    let built = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(built.status, Some(0), "{built:?}");
    let shown = untimed(&built);
    assert!(
        shown.starts_with(&text(&[
            &task("rewrite", "kizz.md:3", 1, "changed (1 read)", "OK"),
            &bare_step(1, REWRITE_COMMAND, "OK"),
            "    ran because:",
            "      1 input changed:",
            "        read+write  `input`: rewritten by this command, content changed; last \
             written by this command on its previous run",
        ])),
        "{built:?}"
    );
    assert!(
        shown.ends_with("build succeeded: 1 task, 0 failed, 1 ran, 0 cached\n"),
        "{built:?}"
    );
    Ok(())
}

/// Make a FIFO at `path`.
fn make_fifo(path: &Path) -> TestResult {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: `path` is a NUL-terminated string.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// A command that reads a file and then waits on a FIFO, which the test opens only
/// after it has rewritten that file, so the edit falls inside the run: the result
/// is not cached, and the build ends with one warning line for it, before the
/// final line, with nothing on standard error.
#[test]
fn a_file_changed_by_something_else_during_a_run_is_a_loud_warning() -> TestResult {
    let project = Project::new()?;
    project.write("input", "the old input\n")?;
    make_fifo(&project.root.join("fifo"))?;
    let script = "cat input > copy; : > started; cat fifo";
    project.kizz_md("", &[(
        "Wait",
        &format!("run(\"sh\", \"-c\", \"{script}\", stream = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let (child, lines) = project.start_build()?;
    // The command has read `input`: edit it, then let the command finish.
    project.write("input", "edited while the command ran\n")?;
    {
        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(project.root.join("fifo"))?;
        io::Write::write_all(&mut fifo, b"done\n")?;
    }
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{rest:?} {stderr}");
    let shown: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    let command = format!("sh -c {script}");
    let kind = warning_kind("1 file changed by something else during a run", "kizz.md:3");
    assert_eq!(
        shown,
        [
            task("Wait", "kizz.md:3", 1, NEW, "OK").as_str(),
            bare_step(1, &command, "OK").as_str(),
            kind.as_str(),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ],
        "{rest:?}"
    );
    assert_eq!(stderr, "", "{rest:?}");
    let records = project.step_records()?;
    let record = records.first().ok_or("no record")?;
    assert_eq!(
        record.not_cached,
        Some(NotCachedReason::ChangedAfterRead {
            files: vec![ChangedRead {
                path: project.root.join("input"),
                written: false,
                content: None,
            }],
        }),
        "{record:?}"
    );
    assert!(!project.has_lock_file());
    Ok(())
}

/// A command that reads a file, waits on a FIFO, and then rewrites the file
/// itself; the test edits the file while the command waits, between the command's
/// read and its own write. That is a change by something else: the result is not
/// cached, the build ends with the same warning line as for any such change, and
/// the record names the file as changed by something else.
#[test]
fn a_file_changed_between_the_read_and_the_commands_own_write_is_a_loud_warning() -> TestResult {
    let project = Project::new()?;
    project.write("input", "the old input\n")?;
    make_fifo(&project.root.join("fifo"))?;
    let script = "cat input > copy; : > started; cat fifo; echo mine > input";
    project.kizz_md("", &[(
        "Wait",
        &format!("run(\"sh\", \"-c\", \"{script}\", stream = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let (child, lines) = project.start_build()?;
    project.write("input", "edited while the command ran\n")?;
    {
        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(project.root.join("fifo"))?;
        io::Write::write_all(&mut fifo, b"done\n")?;
    }
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{rest:?} {stderr}");
    let shown: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    let kind = warning_kind("1 file changed by something else during a run", "kizz.md:3");
    assert!(shown.contains(&kind.as_str()), "{rest:?}");
    assert_eq!(fs::read_to_string(project.root.join("input"))?, "mine\n");
    let records = project.step_records()?;
    let record = records.first().ok_or("no record")?;
    assert_eq!(
        record.not_cached,
        Some(NotCachedReason::ChangedAfterRead {
            files: vec![ChangedRead {
                path: project.root.join("input"),
                written: false,
                content: None,
            }],
        }),
        "{record:?}"
    );
    assert_eq!(record.rewritten, Vec::new());
    assert!(!project.has_lock_file());
    Ok(())
}

/// The C source of `client`. For each argument, in order, it connects a stream
/// socket to the Unix socket at that path; `-l PATH` instead binds and listens on
/// a socket at `PATH`, which it removes first and again before it exits. It exits
/// with 0 when every connection succeeded, 1 when the first that failed was
/// refused with `ECONNREFUSED`, 2 when a `-l` failed, and 3 on any other failure.
const UNIX_CLIENT: &str = "#include <errno.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

int main(int argc, char **argv) {
    int failed = 0;
    const char *bound[16];
    int count = 0;
    for (int i = 1; i < argc; i++) {
        int listening = argv[i][0] == '-' && argv[i][1] == 'l' && argv[i][2] == 0 && i + 1 < argc;
        if (listening) {
            i++;
        }
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        struct sockaddr_un address;
        memset(&address, 0, sizeof address);
        address.sun_family = AF_UNIX;
        strncpy(address.sun_path, argv[i], sizeof address.sun_path - 1);
        if (listening) {
            unlink(argv[i]);
            if (count == 16 || bind(fd, (struct sockaddr *)&address, sizeof address) != 0
                || listen(fd, 8) != 0) {
                return 2;
            }
            bound[count++] = argv[i];
        } else if (connect(fd, (struct sockaddr *)&address, sizeof address) != 0 && failed == 0) {
            failed = errno;
        }
    }
    for (int i = 0; i < count; i++) {
        unlink(bound[i]);
    }
    return failed == 0 ? 0 : failed == ECONNREFUSED ? 1 : 3;
}
";

/// Build the program `client` of [`UNIX_CLIENT`] in the project with `cc`,
/// outside kizz, and bind a listener to each Unix socket of `sockets`, relative
/// to the project, which accepts without blocking; the caller keeps the
/// listeners open.
fn unix_client(
    project: &Project,
    sockets: &[&str],
) -> TestResult<Vec<UnixListener>> {
    project.write("client.c", UNIX_CLIENT)?;
    let status = Command::new("cc")
        .env_clear()
        .env("PATH", PATH)
        .current_dir(&project.root)
        .args(["-o", "client", "client.c"])
        .status()?;
    if !status.success() {
        return Err(format!("cc failed: {status}").into());
    }
    let mut listeners = Vec::new();
    for socket in sockets {
        let listener = UnixListener::bind(project.root.join(socket))?;
        listener.set_nonblocking(true)?;
        listeners.push(listener);
    }
    Ok(listeners)
}

/// Whether `listener` has a connection waiting, which this accepts.
fn accepted(listener: &UnixListener) -> TestResult<bool> {
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The line that `--verbose` prints, without the task's prefix, for a `connect`
/// to the Unix socket `socket` of the project that the step's `sockets` refused.
fn refused_line(
    project: &Project,
    socket: &str,
) -> String {
    format!(
        "refused softly: unix {}: Unix socket not allowed",
        project.root.join(socket).display()
    )
}

/// A command that connects to a Unix socket, here `client` to a listener that the
/// test opens, with `sockets` unset, gets `ECONNREFUSED`: the listener accepts
/// nothing, the build goes on and ends as the client's exit status says, no line
/// names a warning, and the result is cached with no connection. `network = True`
/// does not allow it either. With `--verbose`, a build of a changed command prints
/// the refusal under its step.
#[test]
fn a_unix_socket_that_sockets_does_not_allow_is_refused_softly() -> TestResult {
    let project = Project::new()?;
    let listeners = unix_client(&project, &["s.sock"])?;
    let [listener] = listeners.as_slice() else {
        return Err("expected one listener".into());
    };
    project.kizz_md("", &[(
        "Connect",
        "run(\"./client\", \"s.sock\", expect = [1])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Connect", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "./client s.sock", "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");
    assert!(!accepted(listener)?, "the listener accepted a connection");
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err(format!("expected one record, found {records:?}").into());
    };
    assert_eq!(record.not_cached, None, "{record:?}");
    assert!(record.connections.is_empty(), "{record:?}");

    project.kizz_md("", &[(
        "Connect",
        "run(\"./client\", \"s.sock\", \"s.sock\", expect = [1], network = True)",
    )])?;
    let verbose = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(verbose.stderr, "", "{verbose:?}");
    let shown = untimed(&verbose);
    assert!(
        shown.contains(&refused_line(&project, "s.sock")),
        "{verbose:?}"
    );
    assert!(!shown.contains("warning"), "{verbose:?}");
    assert!(!accepted(listener)?, "the listener accepted a connection");
    Ok(())
}

/// The Unix sockets that a command was refused are kept in its step record:
/// after a build whose `client` was refused `b.sock` and `a.sock`, `kizz why`
/// lists both, sorted, each with the hint to add it to `sockets`, and still
/// does after a second build that hits the cache. The task's other step, which
/// was refused nothing, shows no such section.
#[test]
fn kizz_why_lists_the_sockets_that_a_command_was_refused() -> TestResult {
    let project = Project::new()?;
    let _listeners = unix_client(&project, &["a.sock", "b.sock"])?;
    project.kizz_md("", &[(
        "Connect",
        "run(\"./client\", \"b.sock\", \"a.sock\", expect = [1])\nrun(\"./client\", expect = [0])",
    )])?;
    let refused = "    sockets refused:\n      Unix socket `a.sock`: add it to sockets = [...] if \
                   the command needs it\n      Unix socket `b.sock`: add it to sockets = [...] \
                   if the command needs it\n    names looked up";
    for build in 0..2 {
        let built = project.run("", &["build", "ci"])?;
        assert_eq!(built.status, Some(0), "build {build}: {built:?}");
        let records = project.step_records()?;
        assert_eq!(records.len(), 2, "build {build}: {records:?}");
        let why = project.run("", &["why", "kizz.md:3"])?;
        assert_eq!(why.status, Some(0), "build {build}: {why:?}");
        assert!(why.stdout.contains(refused), "build {build}: {why:?}");
        assert_eq!(
            why.stdout.matches("sockets refused").count(),
            1,
            "build {build}: {why:?}"
        );
        if build == 1 {
            assert!(
                why.stdout.contains("    cached; ") && why.stdout.contains("cached: no recorded"),
                "{why:?}"
            );
        }
    }
    Ok(())
}

/// A step whose `sockets` allows the listener's socket, by its exact path, by a
/// glob, or with `True`, connects: the listener accepts, no line names a warning
/// or a refusal, the result is cached, and `kizz why` shows the connection. A step
/// that differs only in `sockets` is a cache hit of the other's record: its
/// command does not run again.
#[test]
fn a_unix_socket_that_sockets_allows_connects_and_is_cached() -> TestResult {
    for (allowed, other) in [
        ("{root}/s.sock", "True"),
        ("{root}/*.sock", "{root}/s.sock"),
        ("True", "/**"),
    ] {
        let project = Project::new()?;
        let listeners = unix_client(&project, &["s.sock"])?;
        let [listener] = listeners.as_slice() else {
            return Err("expected one listener".into());
        };
        let root = project.root.display().to_string();
        // The task program reads its `sockets` from a file, so that changing the file
        // changes `sockets` and not the program, whose hash is in the step key.
        project.write("sockets.txt", &allowed.replace("{root}", &root))?;
        project.kizz_md("", &[(
            "Connect",
            "value = fs.read(\"sockets.txt\")\nrun(\"./client\", \"s.sock\", expect = [0], \
             sockets = True if value == \"True\" else [value])",
        )])?;
        let first = project.run("", &["--verbose", "build", "ci"])?;
        assert_eq!(first.status, Some(0), "{allowed}: {first:?}");
        assert_eq!(first.stderr, "", "{allowed}: {first:?}");
        let shown = untimed(&first);
        assert!(
            !shown.contains("warning") && !shown.contains("refused softly"),
            "{allowed}: {first:?}"
        );
        assert!(
            accepted(listener)?,
            "{allowed}: the listener accepted nothing"
        );
        let records = project.step_records()?;
        let [record] = records.as_slice() else {
            return Err(format!("{allowed}: expected one record, found {records:?}").into());
        };
        assert_eq!(record.not_cached, None, "{allowed}: {record:?}");
        assert_eq!(record.connections, [Connection::UnixPath {
            path: project.root.join("s.sock"),
            resolved: None,
        }]);

        let second = project.run("", &["build", "ci"])?;
        assert_eq!(second.status, Some(0), "{allowed}: {second:?}");
        assert_eq!(
            untimed(&second),
            text(&[
                "ok: 1 task unchanged",
                "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
            ]),
            "{allowed}"
        );
        let why = project.run("", &["why", "kizz.md:3"])?;
        assert_eq!(why.status, Some(0), "{allowed}: {why:?}");
        assert!(
            why.stdout
                .contains("\n    connections:\n      Unix socket `s.sock`\n"),
            "{allowed}: {why:?}"
        );

        project.write("sockets.txt", &other.replace("{root}", &root))?;
        let changed = project.run("", &["build", "ci"])?;
        assert_eq!(changed.status, Some(0), "{other}: {changed:?}");
        assert!(!accepted(listener)?, "{other}: the command ran again");
        assert_eq!(project.step_records()?.len(), 1, "{other}");
    }
    Ok(())
}

/// Under a `sockets` pattern list, a path is matched after kizz resolves its
/// symbolic links: `client` connects through `link.sock`, a link to the allowed
/// `s.sock`, and succeeds, and through `bad.sock`, a link in the project to
/// `outside.sock`, which no pattern names, and is refused. The record keeps the
/// path as given with the resolved one; `kizz why`, `--verbose` and the JSON
/// report show both. A connection whose paths are equal is shown as before.
#[test]
fn a_link_is_matched_by_the_socket_that_it_reaches() -> TestResult {
    let project = Project::new()?;
    let listeners = unix_client(&project, &["s.sock", "outside.sock"])?;
    let [listener, outside] = listeners.as_slice() else {
        return Err("expected two listeners".into());
    };
    symlink("s.sock", project.root.join("link.sock"))?;
    symlink("outside.sock", project.root.join("bad.sock"))?;
    let root = project.root.display().to_string();
    // The task is `runnable`, so that `kizz run` writes its report below.
    project.write(
        "kizz.md",
        &format!(
            "# Connect\n\n```starlark Connect runnable tags=[ci]\nenv.inherit(\"PATH\")\n\
             run(\"./client\", \"link.sock\", \"s.sock\", expect = [0], sockets = \
             [\"{root}/s.sock\"])\nrun(\"./client\", \"bad.sock\", expect = [1], sockets = \
             [\"{root}/s.sock\", \"{root}/bad.sock\"])\n```\n"
        ),
    )?;
    let first = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(first.stderr, "", "{first:?}");
    let shown = untimed(&first);
    assert!(
        shown.contains(&format!(
            "refused softly: unix {root}/bad.sock (resolved to {root}/outside.sock): Unix socket \
             not allowed"
        )),
        "{first:?}"
    );
    assert!(accepted(listener)?, "the listener accepted nothing");
    assert!(accepted(listener)?, "the listener accepted one connection");
    assert!(
        !accepted(outside)?,
        "the outside listener accepted a connection"
    );
    let records = project.step_records()?;
    assert!(
        records.iter().any(|record| {
            record.connections
                == [
                    Connection::UnixPath {
                        path: project.root.join("link.sock"),
                        resolved: Some(project.root.join("s.sock")),
                    },
                    Connection::UnixPath {
                        path: project.root.join("s.sock"),
                        resolved: None,
                    },
                ]
        }),
        "{records:?}"
    );

    let why = project.run("", &["why", "kizz.md:3"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains("Unix socket `link.sock` (resolved to `s.sock`) and Unix socket `s.sock`")
            || why.stdout.contains(
                "      Unix socket `link.sock` (resolved to `s.sock`)\n      Unix socket `s.sock`\n"
            ),
        "{why:?}"
    );
    // The refused link is kept in the second step's record, and the hint of `kizz
    // why` names the resolved path, which a pattern must match.
    assert!(
        why.stdout.contains(&format!(
            "    sockets refused:\n      Unix socket `bad.sock` (resolved to `outside.sock`): add \
             `{root}/outside.sock` to sockets = [...] if the command needs it\n"
        )),
        "{why:?}"
    );

    let report = project.run("", &[
        "run",
        "--no-cache",
        "--json",
        "--output=report.json",
        "Connect",
    ])?;
    assert_eq!(report.status, Some(0), "{report:?}");
    // The report's paths hold no white space, so the text without it keeps the
    // members of each object in their order.
    let text: String = fs::read_to_string(project.root.join("report.json"))?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(
        text.contains(&format!(
            "{{\"kind\":\"unix\",\"path\":\"{root}/link.sock\",\"resolved\":\"{root}/s.sock\"}}"
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("{{\"kind\":\"unix\",\"path\":\"{root}/s.sock\"}}")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "{{\"kind\":\"unix_socket\",\"target\":\"{root}/bad.sock\",\"resolved\":\"{root}/\
             outside.sock\"}}"
        )),
        "{text}"
    );
    Ok(())
}

/// A socket that the command's own process tree bound is always allowed: with
/// `sockets` unset, `client` listens on a socket in a temporary directory and
/// connects to it itself, and succeeds; `--verbose` prints no refusal for it,
/// `kizz why` shows the connection, and the step is cached. A second `run()` of
/// the same task, whose command connects to a socket that the test bound outside
/// kizz, is refused: only the command's own tree counts, not another step.
#[test]
fn a_socket_that_the_command_bound_itself_is_allowed() -> TestResult {
    let project = Project::new()?;
    let listeners = unix_client(&project, &["outside.sock"])?;
    let [listener] = listeners.as_slice() else {
        return Err("expected one listener".into());
    };
    let temporary = tempfile::tempdir()?;
    let own = temporary.path().canonicalize()?.join("own.sock");
    let own_text = own.display().to_string();
    project.kizz_md("", &[(
        "Connect",
        &format!(
            "run(\"./client\", \"-l\", \"{own_text}\", \"{own_text}\", expect = [0])\nrun(\"./\
             client\", \"outside.sock\", expect = [1])"
        ),
    )])?;
    let first = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(first.stderr, "", "{first:?}");
    let shown = untimed(&first);
    assert!(
        shown.contains(&refused_line(&project, "outside.sock")),
        "{first:?}"
    );
    assert!(
        !shown.contains(&format!("refused softly: unix {own_text}")),
        "{first:?}"
    );
    assert!(!accepted(listener)?, "the listener accepted a connection");
    let records = project.step_records()?;
    assert!(
        records.iter().any(|record| {
            record.connections
                == [Connection::UnixPath {
                    path: own.clone(),
                    resolved: None,
                }]
        }),
        "{records:?}"
    );

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ]),
        "{second:?}"
    );
    let why = project.run("", &["why", "kizz.md:3"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout.contains(&format!("Unix socket `{own_text}`")),
        "{why:?}"
    );
    Ok(())
}

/// A build has no special case for the resolver sockets: with `sockets` unset, a
/// `connect` to `resolve.sock`, which stands in for the socket of
/// `systemd-resolved`, is refused softly as any Unix socket is, with the kind
/// `Unix socket not allowed`, under `network` `False`, a list and `True`; and
/// `sockets = [that path]` lets it connect.
#[test]
fn a_resolver_socket_is_refused_in_a_build_like_any_other() -> TestResult {
    for network in ["False", "[\"TCP:127.0.0.1:9\"]", "True"] {
        let project = Project::new()?;
        let listeners = unix_client(&project, &["resolve.sock"])?;
        let [listener] = listeners.as_slice() else {
            return Err("expected one listener".into());
        };
        project.kizz_md("", &[(
            "Connect",
            &format!("run(\"./client\", \"resolve.sock\", expect = [1], network = {network})"),
        )])?;
        let refused = project.run("", &["--verbose", "build", "ci"])?;
        assert_eq!(refused.status, Some(0), "{network}: {refused:?}");
        let shown = untimed(&refused);
        assert!(
            shown.contains(&refused_line(&project, "resolve.sock")),
            "{network}: {refused:?}"
        );
        assert!(!shown.contains("resolver socket"), "{network}: {refused:?}");
        assert!(
            !accepted(listener)?,
            "{network}: the listener accepted a connection"
        );

        let path = project.root.join("resolve.sock").display().to_string();
        project.kizz_md("", &[(
            "Connect",
            &format!(
                "run(\"./client\", \"resolve.sock\", \"resolve.sock\", expect = [0], network = \
                 {network}, sockets = [\"{path}\"])"
            ),
        )])?;
        let allowed = project.run("", &["--verbose", "build", "ci"])?;
        assert_eq!(allowed.status, Some(0), "{network}: {allowed:?}");
        assert!(
            !untimed(&allowed).contains("refused softly"),
            "{network}: {allowed:?}"
        );
        assert!(
            accepted(listener)?,
            "{network}: the listener accepted nothing"
        );
    }
    Ok(())
}

/// A task whose command connects to a loopback listener with `network` unset
/// stops the build: the listener accepts nothing, the next task's command never
/// starts, the failure block names the task, its line, the command, the program,
/// the address and the rules, the step's status is `denied`, the last line starts
/// `build failed`, and the exit status is 1. The run stores no record, so the next
/// build runs the step again. With `--json`, the `step` and `task` records have
/// the status `denied`, and the `failure` record's message is the denial.
#[test]
fn a_command_that_connects_with_network_unset_stops_the_build() -> TestResult {
    let project = Project::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    project.kizz_md("", &[
        (
            "Connect",
            &format!("run(\"bash\", \"-c\", \"{script}\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;
    let address = format!("127.0.0.1:{port}");

    for attempt in 1..=2 {
        let run = project.run("", &["build", "ci"])?;
        assert_eq!(run.status, Some(1), "{attempt}: {run:?}");
        let shown = untimed(&run);
        assert!(
            shown.contains("Connect  kizz.md:3")
                && shown.contains("denied")
                && shown.contains(&format!("bash -c {script}"))
                && shown.contains(&format!(
                    "network call denied: connect to TCP {address} by /"
                ))
                && shown.contains("bash (process ")
                && shown.contains("the step's network rules: network=False"),
            "{attempt}: {run:?}"
        );
        assert!(
            shown
                .lines()
                .last()
                .is_some_and(|line| line.starts_with("build failed: 2 tasks, 1 failed")),
            "{attempt}: {run:?}"
        );
        assert!(
            run.stderr.contains("stopped at a denied network call")
                && !run.stderr.contains("interrupted"),
            "{attempt}: {run:?}"
        );
        assert!(!project.root.join("marker.txt").exists(), "{attempt}");
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "{attempt}: the listener accepted a connection"
        );
        assert_eq!(project.step_records()?, Vec::new(), "{attempt}");
    }

    let json = project.run("", &["build", "--json", "ci"])?;
    assert_eq!(json.status, Some(1), "{json:?}");
    let records: Vec<Value> = json
        .stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let of_type = |kind: &str| -> Vec<&Value> {
        records
            .iter()
            .filter(|record| record["type"] == kind)
            .collect()
    };
    let steps = of_type("step");
    let [step] = steps.as_slice() else {
        return Err(format!("{steps:?}").into());
    };
    assert_eq!(step["status"], "denied", "{step}");
    assert_eq!(step["ok"], false, "{step}");
    let tasks = of_type("task");
    assert!(
        tasks
            .iter()
            .any(|task| task["task"] == "Connect" && task["status"] == "denied"),
        "{tasks:?}"
    );
    let failures = of_type("failure");
    let [failure] = failures.as_slice() else {
        return Err(format!("{failures:?}").into());
    };
    let message = failure["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&format!("network call denied: connect to TCP {address}")),
        "{failure}"
    );
    let summaries = of_type("summary");
    assert!(
        summaries
            .first()
            .is_some_and(|summary| summary["verdict"] == "build failed" && summary["status"] == 1),
        "{summaries:?}"
    );
    Ok(())
}

/// The same task with `network = True` builds: its connection is recorded, and
/// no warning is printed.
#[test]
fn a_command_that_connects_with_network_true_builds_without_a_warning() -> TestResult {
    let project = Project::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    project.kizz_md("", &[
        (
            "Connect",
            &format!("run(\"bash\", \"-c\", \"{script}\", expect = [0], network = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("warning"), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert!(project.root.join("marker.txt").exists());
    let connected = project.step_records()?.iter().any(|record| {
        record.connections
            == [Connection::Ipv4 {
                address: [127, 0, 0, 1],
                port,
            }]
    });
    assert!(connected, "no record lists the connection");
    drop(listener);
    Ok(())
}

/// `kizz run` of a task whose command connects with `network` unset fails the
/// same way, with `run failed` and the exit status 1, and stores no record.
#[test]
fn kizz_run_of_a_denied_task_fails() -> TestResult {
    let project = Project::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    project.write(
        "kizz.md",
        &format!(
            "# Connect\n\n```starlark Connect runnable\nenv.inherit(\"PATH\")\nrun(\"bash\", \
             \"-c\", \"{script}\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")\n```\n"
        ),
    )?;
    let run = project.run("", &["run", "Connect"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let all = format!("{}{}", run.stdout, run.stderr);
    assert!(
        all.contains(&format!(
            "network call denied: connect to TCP 127.0.0.1:{port}"
        )) && all.contains("the step's network rules: network=False")
            && all.contains("run failed")
            && !all.contains("run interrupted"),
        "{run:?}"
    );
    assert_eq!(project.step_records()?, Vec::new());
    drop(listener);
    Ok(())
}

/// With `--verbose`, a command that connects to two Unix sockets, of which its
/// `sockets` list allows one, prints one refusal line for the other alone: the
/// allowed listener accepts, the other accepts nothing, and no line warns.
#[test]
fn a_sockets_list_refuses_only_the_sockets_it_does_not_match() -> TestResult {
    let project = Project::new()?;
    let listeners = unix_client(&project, &["one.sock", "two.sock"])?;
    let [one, two] = listeners.as_slice() else {
        return Err("expected two listeners".into());
    };
    let allowed = project.root.join("one.sock");
    project.kizz_md("", &[(
        "Connect",
        &format!(
            "run(\"./client\", \"one.sock\", \"two.sock\", expect = [1], sockets = [\"{}\"])",
            allowed.display()
        ),
    )])?;
    let verbose = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(verbose.stderr, "", "{verbose:?}");
    let shown = untimed(&verbose);
    let refused: Vec<&str> = shown
        .lines()
        .filter(|line| line.contains("refused softly: "))
        .collect();
    let [line] = refused.as_slice() else {
        return Err(format!("expected one refusal line in {shown:?}").into());
    };
    assert!(
        line.ends_with(&refused_line(&project, "two.sock")),
        "{shown:?}"
    );
    assert!(!shown.contains("warning"), "{shown:?}");
    assert!(accepted(one)?, "the allowed listener accepted nothing");
    assert!(
        !accepted(two)?,
        "the refused listener accepted a connection"
    );
    Ok(())
}

/// The nine combinations of `sockets` and `network` for a stream `connect`:
/// `network` covers IP only, so under each of its modes `sockets = False` and a
/// list that does not match refuse the listener's socket softly, and a list that
/// matches it and `True` let it connect. Each combination is its own program, so
/// each runs.
#[test]
fn sockets_alone_decides_a_unix_connect_under_every_network_mode() -> TestResult {
    let project = Project::new()?;
    let listeners = unix_client(&project, &["s.sock"])?;
    let [listener] = listeners.as_slice() else {
        return Err("expected one listener".into());
    };
    let path = project.root.join("s.sock").display().to_string();
    let matching = format!("[\"{path}\"]");
    let other = format!("[\"{path}.other\"]");
    for network in ["False", "[\"TCP:127.0.0.1:9\"]", "True"] {
        for (sockets, allowed) in [
            ("False", false),
            (other.as_str(), false),
            (matching.as_str(), true),
            ("True", true),
        ] {
            let case = format!("network = {network}, sockets = {sockets}");
            let status = i32::from(!allowed);
            project.kizz_md("", &[(
                "Connect",
                &format!(
                    "run(\"./client\", \"s.sock\", expect = [{status}], network = {network}, \
                     sockets = {sockets})"
                ),
            )])?;
            let run = project.run("", &["--verbose", "build", "ci"])?;
            assert_eq!(run.status, Some(0), "{case}: {run:?}");
            assert_eq!(run.stderr, "", "{case}: {run:?}");
            assert!(untimed(&run).contains("1 ran, 0 cached"), "{case}: {run:?}");
            assert_eq!(
                untimed(&run).contains(&refused_line(&project, "s.sock")),
                !allowed,
                "{case}: {run:?}"
            );
            assert_eq!(accepted(listener)?, allowed, "{case}");
        }
    }
    Ok(())
}

/// The observation report of `kizz run --output`, in text and in JSON, shows the
/// Unix socket that the step's `sockets` refused, with its kind.
#[test]
fn kizz_run_reports_a_refused_socket_in_text_and_json() -> TestResult {
    let project = Project::new()?;
    let _listeners = unix_client(&project, &["s.sock"])?;
    project.write(
        "kizz.md",
        "# Connect\n\n```starlark Connect runnable tags=[ci]\nenv.inherit(\"PATH\")\n\
         run(\"./client\", \"s.sock\", expect = [1])\n```\n",
    )?;
    let root = project.root.display().to_string();
    let text = project.run("", &["run", "--no-cache", "--output=report.txt", "Connect"])?;
    assert_eq!(text.status, Some(0), "{text:?}");
    let report = fs::read_to_string(project.root.join("report.txt"))?;
    assert!(
        report.contains(&format!("unix {root}/s.sock: Unix socket not allowed")),
        "{report}"
    );
    let json = project.run("", &[
        "run",
        "--no-cache",
        "--json",
        "--output=report.json",
        "Connect",
    ])?;
    assert_eq!(json.status, Some(0), "{json:?}");
    // The report's paths hold no white space, so the text without it keeps the
    // members of each object in their order.
    let compact: String = fs::read_to_string(project.root.join("report.json"))?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(
        compact.contains(&format!(
            "{{\"kind\":\"unix_socket\",\"target\":\"{root}/s.sock\""
        )),
        "{compact}"
    );
    Ok(())
}

/// Two builds of two projects at the same time on one cache, each with a step
/// that `sockets` refuses a socket and a step that it allows the same socket:
/// both succeed, each allowed step reaches its listener, `kizz why` lists the
/// refused socket of each project, and the next build of each is a cache hit of
/// both steps.
#[test]
fn two_parallel_builds_on_one_cache_keep_their_refused_sockets() -> TestResult {
    let cache = tempfile::tempdir()?;
    let projects = [Project::new()?, Project::new()?];
    let mut listeners = Vec::new();
    for project in &projects {
        let mut bound = unix_client(project, &["a.sock"])?;
        listeners.push(bound.pop().ok_or("expected one listener")?);
        project.kizz_md("", &[
            ("Refused", "run(\"./client\", \"a.sock\", expect = [1])"),
            (
                "Allowed",
                &format!(
                    "run(\"./client\", \"a.sock\", expect = [0], sockets = [\"{}\"])",
                    project.root.join("a.sock").display()
                ),
            ),
        ])?;
    }
    let shared = |project: &Project, args: &[&str]| {
        let mut command = project.command("", args);
        command.env("KIZZ_CACHE_DIR", cache.path());
        command
    };
    let children = projects
        .iter()
        .map(|project| {
            shared(project, &["build", "ci"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        })
        .collect::<Result<Vec<_>, _>>()?;
    for child in children {
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{stdout}");
        assert!(
            stdout.contains("build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached"),
            "{stdout}"
        );
    }
    for (project, listener) in projects.iter().zip(&listeners) {
        assert!(accepted(listener)?, "the allowed step connected nowhere");
        assert!(!accepted(listener)?, "the refused step connected");
        let why = shared(project, &["why", "kizz.md:3"]).output()?;
        let why = String::from_utf8_lossy(&why.stdout);
        assert!(
            why.contains("    sockets refused:\n      Unix socket `a.sock`"),
            "{why}"
        );
        let hit = shared(project, &["build", "ci"]).output()?;
        let hit = String::from_utf8_lossy(&hit.stdout);
        assert!(
            hit.contains("build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached"),
            "{hit}"
        );
        assert!(!accepted(listener)?, "a cache hit connected");
    }
    Ok(())
}

/// With `--verbose`, the whole warning for a command during whose run something
/// else changed two files that it had read ends its reason with `:` and puts each
/// path on its own line, indented under it; no line joins the two.
#[test]
fn the_changed_outside_warning_lists_each_file_on_its_own_line() -> TestResult {
    let project = Project::new()?;
    project.write("one", "the old one\n")?;
    project.write("two", "the old two\n")?;
    make_fifo(&project.root.join("fifo"))?;
    let script = "cat one two > copy; : > started; cat fifo";
    project.kizz_md("", &[(
        "Wait",
        &format!("run(\"sh\", \"-c\", \"{script}\", stream = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let (child, lines) = project.start(project.command("", &["--verbose", "build", "ci"]))?;
    project.write("one", "edited while the command ran\n")?;
    project.write("two", "edited while the command ran\n")?;
    {
        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(project.root.join("fifo"))?;
        io::Write::write_all(&mut fifo, b"done\n")?;
    }
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{rest:?} {stderr}");
    let shown: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    let command = format!("sh -c {script}");
    let head = format!(
        "  something else changed 2 files while `{command}` in . ran, after the command read \
         them, so its result was not cached and it runs again on the next build:"
    );
    let at = shown
        .iter()
        .position(|line| *line == head)
        .ok_or_else(|| format!("no warning {head:?} in {rest:?}"))?;
    assert_eq!(
        shown.get(at + 1..at + 3),
        Some(&["    `one`", "    `two`"][..]),
        "{rest:?}"
    );
    assert!(
        shown.iter().all(|line| !line.contains("`one`, `two`")),
        "{rest:?}"
    );
    Ok(())
}

/// An allowed TCP connection stays in the record and does not affect caching.
#[test]
fn expected_network_activity_is_recorded_without_a_warning() -> TestResult {
    let project = Project::new()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    project.kizz_md("", &[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = True, expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"
        ),
    )])?;

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(first.stderr.is_empty(), "{first:?}");
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err("expected one step record".into());
    };
    assert_eq!(record.not_cached, None);
    assert_eq!(record.connections, [Connection::Ipv4 {
        address: [127, 0, 0, 1],
        port,
    }]);
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        support::final_line(&second.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{second:?}"
    );
    Ok(())
}

/// With the real tracer, a step records every part of the machine state, with the
/// kernel release that the kernel reports; a step that names `kernel` is a cache hit
/// in the next build, since the kernel stayed the same; `kizz why` shows the part
/// that it names, and `kizz --verbose why` shows every part, one line for each.
#[test]
fn the_machine_state_is_recorded_and_shown_by_why() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Kernel",
        "run(\"true\", machine = [\"kernel\"], expect = [0])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")?
        .trim_end()
        .to_owned();
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err(format!("expected one record, found {records:?}").into());
    };
    assert_eq!(record.spec.machine, ["kernel"]);
    let machine = &record.machine;
    assert_eq!(
        machine
            .kernel
            .as_ref()
            .map(|kernel| kernel.release.as_str()),
        Some(release.as_str())
    );
    assert!(
        machine
            .limits
            .as_ref()
            .is_some_and(|limits| !limits.is_empty())
    );
    assert!(
        machine
            .affinity
            .as_ref()
            .is_some_and(|cpus| !cpus.is_empty())
    );
    assert!(machine.memory.is_some_and(|memory| memory.total > 0));
    assert!(machine.filesystem.is_some());
    assert!(machine.disk.is_some_and(|disk| disk.size > 0));

    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        support::final_line(&second.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{second:?}"
    );

    let machine_lines = |stdout: &str| -> Vec<String> {
        stdout
            .lines()
            .filter(|line| line.starts_with("    machine "))
            .map(ToOwned::to_owned)
            .collect()
    };
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    let shown = machine_lines(&why.stdout);
    let [kernel] = shown.as_slice() else {
        return Err(format!("expected one machine line, found {shown:?}").into());
    };
    assert!(
        kernel.starts_with(&format!(
            "    machine kernel: kernel release {release}, kernel version "
        )),
        "{why:?}"
    );

    let verbose = project.run("", &["--verbose", "why"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    let shown = machine_lines(&verbose.stdout);
    let starts = [
        format!("    machine kernel (checked): kernel release {release}, kernel version "),
        "    machine limits: soft limit of cpu ".to_owned(),
        "    machine affinity: CPUs ".to_owned(),
        "    machine memory: total memory ".to_owned(),
        "    machine filesystem: file system type 0x".to_owned(),
        "    machine disk: file system size ".to_owned(),
    ];
    assert_eq!(shown.len(), starts.len(), "{verbose:?}");
    for (line, start) in shown.iter().zip(&starts) {
        assert!(line.starts_with(start.as_str()), "{start:?} in {verbose:?}");
        assert!(!line.contains("unknown"), "{verbose:?}");
    }
    Ok(())
}

/// The warning `kizz build` prints for the step `run("false")` of the task `task`,
/// as warnings name it, which its program left unchecked; `cached` says that the
/// result came from the cache, and `fail` that `--fail-unchecked` was given.
fn unchecked_false(
    task: &str,
    cached: bool,
    fail: bool,
) -> String {
    format!(
        "{task} left `false` in . unchecked: exit code 1, but its `run()` has no `expect` and \
         the task program never read the result's `rc` or `signal`{}; {}",
        if cached {
            "; the result came from the cache"
        } else {
            ""
        },
        if fail {
            "the task fails because `kizz build --fail-unchecked` was given"
        } else {
            "`kizz build --fail-unchecked` makes this fail the task"
        }
    )
}

/// The warning `kizz build` prints for the step `run("false")` of the task on line
/// 3 of the root `kizz.md`, headed `Ignore`, which its program left unchecked;
/// `cached` says that the result came from the cache, and `fail` that
/// `--fail-unchecked` was given.
fn false_unchecked(
    cached: bool,
    fail: bool,
) -> String {
    unchecked_false("kizz.md:3 (Ignore)", cached, fail)
}

/// The last lines of the standard output of the build `run`, without their time
/// fields: the last `count`, in order.
fn last_lines(
    run: &Run,
    count: usize,
) -> Vec<String> {
    let shown = untimed(run);
    let all: Vec<&str> = shown.lines().collect();
    all.iter()
        .skip(all.len().saturating_sub(count))
        .map(|line| (*line).to_owned())
        .collect()
}

/// The line of the kind of warning of `count` unchecked non-zero exits, the first
/// in the task at `at`.
fn unchecked_kind(
    count: usize,
    at: &str,
) -> String {
    if count == 1 {
        warning_kind("1 unchecked non-zero exit (--fail-unchecked fails it)", at)
    } else {
        warning_kind(
            &format!("{count} unchecked non-zero exits (--fail-unchecked fails them)"),
            at,
        )
    }
}

/// Only the results that stand when the build settles warn: `Use` runs `cat
/// out.txt` before `Make` writes `out.txt`, so `cat` fails unchecked in pass 1 and
/// succeeds in pass 2, and `Ignore` ignores `run("false")`. The build settles in two
/// passes and ends with one warning line, for `false`; with `--verbose`, the next
/// build follows it with the whole warning, with the cache note. Standard error
/// stays empty.
#[test]
fn only_the_unchecked_exits_that_stand_warn() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
        ("Ignore", "run(\"false\")"),
    ])?;

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        last_lines(&first, 2),
        [
            unchecked_kind(1, "kizz.md:17"),
            "build succeeded: 3 tasks, 0 failed, 3 ran, 0 cached".to_owned(),
        ],
        "{first:?}"
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        last_lines(&second, 3),
        [
            unchecked_kind(1, "kizz.md:17"),
            format!("  {}", unchecked_false("kizz.md:17 (Ignore)", true, false)),
            "build succeeded: 3 tasks, 0 failed, 0 ran, 3 cached".to_owned(),
        ],
        "{second:?}"
    );
    assert_eq!(second.stderr, "", "{second:?}");
    Ok(())
}

/// Two tasks that each leave a non-zero exit unchecked share one warning line, with
/// the count 2 and the `file:line` of the first; with `--verbose`, the two whole
/// warnings follow it, each with the text that names its task.
#[test]
fn unchecked_exits_of_two_tasks_share_one_line() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Ignore", "run(\"false\")"),
        ("Also", "run(\"false\", \"also\")"),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Ignore", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "false", "OK"),
            &task("Also", "kizz.md:10", 1, NEW, "OK"),
            &bare_step(1, "false also", "OK"),
            &unchecked_kind(2, "kizz.md:3"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");

    let verbose = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(
        untimed(&verbose),
        owned_text(&[
            task("Ignore", "kizz.md:3", 1, "unchanged", "OK"),
            task("Also", "kizz.md:10", 1, "unchanged", "OK"),
            unchecked_kind(2, "kizz.md:3"),
            format!("  {}", unchecked_false("kizz.md:3 (Ignore)", true, false)),
            format!(
                "  {}",
                unchecked_false("kizz.md:10 (Also)", true, false)
                    .replace("`false`", "`false also`")
            ),
            "build succeeded: 2 tasks, 0 failed, 0 ran, 2 cached".to_owned(),
        ])
    );
    assert_eq!(verbose.stderr, "", "{verbose:?}");
    Ok(())
}

/// The project of the tasks `Stamp`, which appends to `shared.txt` on every build,
/// `Check`, which reads it, and `extra` after them; built three times, so the third
/// build runs `Check` again for the same self-inflicted reason as the second.
/// Returns the project and the third build.
fn self_inflicted_builds(extra: &[(&str, &str)]) -> TestResult<(Project, Run)> {
    self_inflicted_builds_in(Project::new()?, extra)
}

/// The builds of [`self_inflicted_builds`] in `project`.
fn self_inflicted_builds_in(
    project: Project,
    extra: &[(&str, &str)],
) -> TestResult<(Project, Run)> {
    let mut tasks = vec![
        (
            "Stamp",
            "run(\"sh\", \"-c\", \"echo x >> shared.txt\", always = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
        ("Check", "run(\"cat\", \"shared.txt\")"),
    ];
    tasks.extend_from_slice(extra);
    project.kizz_md("", &tasks)?;
    for _ in 0..2 {
        let run = project.run("", &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
    }
    let third = project.run("", &["build", "ci"])?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert_eq!(third.stderr, "", "{third:?}");
    Ok((project, third))
}

/// A step that re-runs in consecutive builds for the same self-inflicted reason
/// gets one warning line, whose pointer, `kizz why kizz.md:10`, shows the warning.
#[test]
fn a_self_inflicted_rerun_in_consecutive_builds_warns() -> TestResult {
    let (project, third) = self_inflicted_builds(&[])?;
    assert_eq!(
        untimed(&third),
        text(&[
            &task("Stamp", "kizz.md:3", 1, "always", "OK"),
            &bare_step(1, "sh -c echo x >> shared.txt", "OK"),
            &task("Check", "kizz.md:10", 1, "changed (1 read)", "OK"),
            &bare_step(1, "cat shared.txt", "OK"),
            &warning_kind("1 self-inflicted rerun", "kizz.md:10"),
            "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
        ]),
        "{third:?}"
    );
    let why = project.run("", &["why", "kizz.md:10"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    // The warning ends its reason with `:` and puts each input on its own
    // indented line, both where it is printed and in the summary.
    assert!(
        why.stderr.contains(
            "warning: step 1 of kizz.md:10 (Check) (`cat shared.txt`) re-ran in consecutive \
             builds for the same self-inflicted reason, and the build itself changes these \
             inputs every time; add an ignore pattern for any that is not a real input:\n  \
             `shared.txt`\n"
        ),
        "{why:?}"
    );
    assert!(why.stderr.contains("\n    `shared.txt`\n"), "{why:?}");
    Ok(())
}

/// A build with two kinds of warning prints their two lines in the order of the
/// kinds, not in the order they occurred: the self-inflicted rerun of `Check`
/// occurs first, and the unchecked exit of `Ignore`, which warns once the build
/// settles, occurs last, but its line comes first.
#[test]
fn the_kinds_of_warning_have_their_lines_in_a_fixed_order() -> TestResult {
    let (_project, third) = self_inflicted_builds(&[("Ignore", "run(\"false\")")])?;
    assert_eq!(
        untimed(&third),
        text(&[
            &task("Stamp", "kizz.md:3", 1, "always", "OK"),
            &bare_step(1, "sh -c echo x >> shared.txt", "OK"),
            &task("Check", "kizz.md:10", 1, "changed (1 read)", "OK"),
            &bare_step(1, "cat shared.txt", "OK"),
            "ok: 1 task unchanged",
            &unchecked_kind(1, "kizz.md:17"),
            &warning_kind("1 self-inflicted rerun", "kizz.md:10"),
            "build succeeded: 3 tasks, 0 failed, 2 ran, 1 cached",
        ]),
        "{third:?}"
    );
    assert_eq!(third.stderr, "", "{third:?}");
    Ok(())
}

/// When a task that ignores `run("false")` runs before a task that calls `fail()`,
/// standard output holds the progress lines, then the later task's block, with the
/// Starlark location and message and no `command:`, `cwd:`, `exit:` or `output:`
/// line, then the warning line for `false`, which comes after the last pass, then
/// the final line; standard error is empty.
#[test]
fn the_unchecked_warning_comes_after_the_last_pass() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Ignore", "run(\"false\")"),
        ("Stop", "fail(\"stopped on purpose\")"),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let mut expected = lines(&[
        &task("Ignore", "kizz.md:3", 1, NEW, "OK"),
        &bare_step(1, "false", "OK"),
        &task("Stop", "kizz.md:10", 1, "program changed", "FAIL"),
        "━━ FAIL Stop  kizz.md:10 ━━",
    ]);
    expected.extend(starlark_error(
        "fail: stopped on purpose",
        12,
        "fail(\"stopped on purpose\")",
    ));
    expected.push(unchecked_kind(1, "kizz.md:3"));
    expected.push("build failed: 2 tasks, 1 failed, 2 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// The block of the task `Ignore`, whose `run("false")` `--fail-unchecked` fails:
/// the command, its working directory, its exit, marked unchecked, its empty
/// output, and the error that names the option. When `cached`, the result came
/// from an earlier build and the header names no pass; otherwise it names pass 2,
/// whose run replays the step from the cache and so fails with an unchecked exit
/// that says so, a failure that its progress line shows as new.
fn ignore_block(cached: bool) -> Vec<String> {
    let header = if cached {
        "━━ FAIL Ignore  kizz.md:3 ━━"
    } else {
        "━━ FAIL Ignore  kizz.md:3  pass 2 ━━"
    };
    lines(&[
        header,
        "command: false",
        "cwd: .",
        "exit: 1 (unchecked)",
        "stdout: none",
        "stderr: none",
        "error: the task program left a non-zero exit unchecked, and `kizz build \
         --fail-unchecked` makes that fail the task",
    ])
}

/// A task that runs `false` and ignores the result builds with exit status 0 and
/// one warning line; with `--verbose`, the next build, whose result comes from the
/// cache, follows the line with the whole warning, which names the task, the
/// command and how it ended, and says that the result came from the cache. The
/// same build with `--fail-unchecked` exits with status 1 and its block lists the
/// command, its exit status and its captured output, then the warning line, and so
/// does a fresh build with it. Standard error stays empty.
#[test]
fn an_unchecked_false_warns_and_fails_with_fail_unchecked() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Ignore", "run(\"false\")")])?;
    let kind = unchecked_kind(1, "kizz.md:3");

    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &task("Ignore", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, "false", "OK"),
            &kind,
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        owned_text(&[
            task("Ignore", "kizz.md:3", 1, "unchanged", "OK"),
            kind.clone(),
            format!("  {}", false_unchecked(true, false)),
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached".to_owned(),
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    let failing = project.run("", &["build", "--fail-unchecked", "ci"])?;
    assert_eq!(failing.status, Some(1), "{failing:?}");
    let fresh = Project::new()?;
    fresh.kizz_md("", &[("Ignore", "run(\"false\")")])?;
    let fresh_run = fresh.run("", &["build", "--fail-unchecked", "ci"])?;
    assert_eq!(fresh_run.status, Some(1), "{fresh_run:?}");
    for (run, cached) in [(&failing, true), (&fresh_run, false)] {
        assert_eq!(run.stderr, "", "{run:?}");
        let block = ignore_block(cached);
        let shown: Vec<String> = untimed(run)
            .lines()
            .skip_while(|line| !line.starts_with("━━ "))
            .map(str::to_owned)
            .collect();
        let mut expected = block;
        expected.push(kind.clone());
        expected.push(support::final_line(&run.stdout));
        assert_eq!(shown, expected, "{run:?}");
        assert!(
            support::final_line(&run.stdout).starts_with("build failed: 1 task, 1 failed, 1 ran, "),
            "{run:?}"
        );
    }
    Ok(())
}

/// With `--fail-unchecked`, the block of a task that leaves a command's non-zero
/// exit unchecked shows the command's captured output, each stream in its own
/// section, and the warning line follows it; standard error is empty.
#[test]
fn fail_unchecked_prints_the_captured_output() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Noisy",
        "run(\"sh\", \"-c\", \"echo printed; echo complained >&2; exit 3\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let run = project.run("", &["build", "--fail-unchecked", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let command = "sh -c echo printed; echo complained >&2; exit 3";
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Noisy", "kizz.md:3", 1, NEW, "FAIL"),
            &bare_step(1, command, "OK"),
            &task("Noisy", "kizz.md:3", 2, "program changed", "FAIL"),
            "━━ FAIL Noisy  kizz.md:3  pass 2 ━━",
            &format!("command: {command}"),
            "cwd: .",
            "exit: 3 (unchecked)",
            "stdout:",
            "  printed",
            "stderr:",
            "  complained",
            "error: the task program left a non-zero exit unchecked, and `kizz build \
             --fail-unchecked` makes that fail the task",
            &unchecked_kind(1, "kizz.md:3"),
            "build failed: 1 task, 1 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// The project of one task `Show`, of target `ci`, whose body is `body`, built
/// once with exit status 1; returns the build.
fn failing_build(body: &str) -> TestResult<(Project, Run)> {
    let project = Project::new()?;
    project.kizz_md("", &[("Show", body)])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    Ok((project, run))
}

/// Two failing tasks and one that passes: the progress lines come first, then the
/// block of each failing task, in the order the tasks failed, each with its
/// command, working directory, exit and output in `stdout:` and `stderr:`
/// sections, then the final line; standard error is empty.
#[test]
fn failures_are_held_and_printed_once_after_the_progress_lines() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        (
            "One",
            "run(\"sh\", \"-c\", \"echo one; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
        ("Fine", "run(\"true\")"),
        (
            "Two",
            "run(\"sh\", \"-c\", \"echo two >&2; exit 4\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let mut expected = lines(&[
        &task("One", "kizz.md:3", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c echo one; exit 3", "FAIL"),
        &task("Fine", "kizz.md:10", 1, NEW, "OK"),
        &bare_step(1, "true", "OK"),
        &task("Two", "kizz.md:17", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c echo two >&2; exit 4", "FAIL"),
        "━━ FAIL One  kizz.md:3  step 1 ━━",
        "command: sh -c echo one; exit 3",
        "cwd: .",
        "exit: 3 (expect accepts 0)",
        "stdout:",
        "  one",
        "stderr: none",
    ]);
    expected.extend(starlark_error(
        "run(): command `sh -c echo one; exit 3`: exit code 3, which `expect` does not accept",
        5,
        "run(\"sh\", \"-c\", \"echo one; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.extend(lines(&[
        "━━ FAIL Two  kizz.md:17  step 1 ━━",
        "command: sh -c echo two >&2; exit 4",
        "cwd: .",
        "exit: 4 (expect accepts 0)",
        "stdout: none",
        "stderr:",
        "  two",
    ]));
    expected.extend(starlark_error(
        "run(): command `sh -c echo two >&2; exit 4`: exit code 4, which `expect` does not \
         accept",
        19,
        "run(\"sh\", \"-c\", \"echo two >&2; exit 4\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.push("build failed: 3 tasks, 2 failed, 3 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// The numbers `first` to `last`, each a line of output in a block, indented.
fn numbers(
    first: usize,
    last: usize,
) -> Vec<String> {
    (first..=last).map(|number| format!("  {number}")).collect()
}

/// A command that prints 212 lines and exits with 3 under `expect = [0]`: its block
/// shows the exit with what `expect` accepts, the `…` line with the pointer to
/// `kizz why kizz.md:3`, and exactly lines 173 to 212; the printed `kizz why`
/// shows all 212 lines, in order. A command that prints 40 lines shows all 40, and
/// no `…` line.
#[test]
fn a_block_shows_the_last_40_lines_and_points_to_kizz_why() -> TestResult {
    let source = "run(\"seq\", \"212\", capture = \"merged\", expect = [0, 1])\nrun(\"sh\", \"-c\", \
                  \"seq 212; exit 3\", capture = \"merged\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")";
    let (project, run) = failing_build(source)?;
    let mut expected = lines(&[
        &task("Show", "kizz.md:3", 1, NEW, "FAIL"),
        &step(1, "seq 212", NEW, "OK"),
        &step(2, "sh -c seq 212; exit 3", NEW, "FAIL"),
        "━━ FAIL Show  kizz.md:3  step 2 ━━",
        "command: sh -c seq 212; exit 3",
        "cwd: .",
        "exit: 3 (expect accepts 0)",
        "output:",
        "  … last 40 of 212 lines; full output: kizz why kizz.md:3",
    ]);
    expected.extend(numbers(173, 212));
    expected.extend(starlark_error(
        "run(): command `sh -c seq 212; exit 3`: exit code 3, which `expect` does not accept",
        6,
        "run(\"sh\", \"-c\", \"seq 212; exit 3\", capture = \"merged\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));

    let why = project.run("", &["why", "kizz.md:3"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    let shown: Vec<usize> = why
        .stdout
        .lines()
        .skip_while(|line| !line.contains("sh -c seq 212; exit 3"))
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    assert_eq!(shown, (1..=212).collect::<Vec<usize>>(), "{why:?}");

    let (_, forty) = failing_build(
        "run(\"sh\", \"-c\", \"seq 40; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )?;
    let mut expected = lines(&[
        &task("Show", "kizz.md:3", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c seq 40; exit 3", "FAIL"),
        "━━ FAIL Show  kizz.md:3  step 1 ━━",
        "command: sh -c seq 40; exit 3",
        "cwd: .",
        "exit: 3 (expect accepts 0)",
        "stdout:",
    ]);
    expected.extend(numbers(1, 40));
    expected.push("stderr: none".to_owned());
    expected.extend(starlark_error(
        "run(): command `sh -c seq 40; exit 3`: exit code 3, which `expect` does not accept",
        5,
        "run(\"sh\", \"-c\", \"seq 40; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&forty), owned_text(&expected));
    Ok(())
}

/// A command run with `cwd = "sub"` shows `cwd: sub`; a command killed by a
/// signal shows the signal by name and no exit code.
#[test]
fn a_block_shows_the_working_directory_and_the_signal() -> TestResult {
    let project = Project::new()?;
    project.write("sub/keep", "")?;
    project.kizz_md("", &[
        (
            "Sub",
            "run(\"sh\", \"-c\", \"exit 5\", cwd = \"sub\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
        ("Kill", "run(\"sh\", \"-c\", \"kill -9 $$\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let mut expected = lines(&[
        &task("Sub", "kizz.md:3", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c exit 5", "FAIL"),
        &task("Kill", "kizz.md:10", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c kill -9 $$", "FAIL"),
        "━━ FAIL Sub  kizz.md:3  step 1 ━━",
        "command: sh -c exit 5",
        "cwd: sub",
        "exit: 5 (expect accepts 0)",
        "stdout: none",
        "stderr: none",
    ]);
    expected.extend(starlark_error(
        "run(): command `sh -c exit 5`: exit code 5, which `expect` does not accept",
        5,
        "run(\"sh\", \"-c\", \"exit 5\", cwd = \"sub\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.extend(lines(&[
        "━━ FAIL Kill  kizz.md:10  step 1 ━━",
        "command: sh -c kill -9 $$",
        "cwd: .",
        "signal: SIGKILL (expect accepts 0)",
        "stdout: none",
        "stderr: none",
    ]));
    expected.extend(starlark_error(
        "run(): command `sh -c kill -9 $$`: killed by signal 9, which `expect` does not accept",
        12,
        "run(\"sh\", \"-c\", \"kill -9 $$\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.push("build failed: 2 tasks, 2 failed, 2 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert_eq!(run.stderr, "", "{run:?}");
    Ok(())
}

/// `fail("no")` and a script error each have a block with the Starlark location and
/// message, and no `command:`, `cwd:`, `exit:` or `output:` line.
#[test]
fn a_failure_without_a_command_shows_the_starlark_error() -> TestResult {
    let (_, failed) = failing_build("fail(\"no\")")?;
    let mut expected = lines(&[
        &task("Show", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL Show  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error("fail: no", 5, "fail(\"no\")"));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&failed), owned_text(&expected));

    let (_, script) = failing_build("x = [1][3]")?;
    let mut expected = lines(&[
        &task("Show", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL Show  kizz.md:3 ━━",
    ]);
    expected.extend(lines(&[
        "error: Index `3` is out of bound",
        "   --> kizz.md:5:5",
        "    |",
        "  5 | x = [1][3]",
        "    |     ^^^^^^",
        "    |",
    ]));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&script), owned_text(&expected));
    Ok(())
}

/// A task with an inline shell and no `inline_shell_reason` fails at the call,
/// with the Starlark error block and the source line; its command never runs and
/// no step is recorded.
#[test]
fn an_inline_shell_without_a_reason_fails_the_task_before_it_runs() -> TestResult {
    let source = "run(\"sh\", \"-c\", \"echo made > out.txt\")";
    let (project, failed) = failing_build(source)?;
    let mut expected = lines(&[
        &task("Show", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL Show  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error(
        &format!(
            "run(): this call runs `sh` with an inline script given with `-c` and gives no \
             inline_shell_reason. {} {}. {}",
            kizz_core::shell::INLINE_SHELL_ADVICE,
            kizz_core::shell::INLINE_SHELL_URL,
            kizz_core::shell::INLINE_SHELL_REASON_ADVICE,
        ),
        5,
        source,
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&failed), owned_text(&expected));
    assert!(!project.root.join("out.txt").exists(), "the command ran");
    assert_eq!(project.step_records()?, []);
    Ok(())
}

/// The check looks only at the `run()` call: a script file whose commands run
/// `sh -c` runs without a reason, as a traced build tool's recipe would.
#[test]
fn a_script_file_that_runs_sh_c_needs_no_reason() -> TestResult {
    let project = Project::new()?;
    project.write("build.sh", "sh -c 'echo made > out.txt'\n")?;
    project.kizz_md("", &[("Make", "run(\"sh\", \"build.sh\", expect = [0])")])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "made\n");
    Ok(())
}

/// A build with `--verbose` shows the reason of the inline shell under its step,
/// and `kizz why` under its command; after the build, `kizz why
/// --inline-shell-reasons` lists the inline shell that gave a reason, and not a
/// call that is no inline shell, whose reason is ignored and not stored.
#[test]
fn only_inline_shell_reasons_are_stored_and_listed() -> TestResult {
    let project = Project::new()?;
    let reason = "build test: the shell script is the step under test";
    project.kizz_md("", &[
        (
            "Shell",
            &format!(
                "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"{reason}\")"
            ),
        ),
        (
            "Plain",
            "run(\"true\", inline_shell_reason = \"a reason that this call does not need\")",
        ),
    ])?;
    let run = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run).matches("inline shell reason: ").count(),
        1,
        "{run:?}"
    );
    assert!(
        untimed(&run).contains(&format!("inline shell reason: {reason}")),
        "{run:?}"
    );
    let why = project.run("", &["why", "kizz.md:3"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains(&format!("    inline shell reason: {reason}\n")),
        "{why:?}"
    );
    let reasons: Vec<Option<String>> = project
        .step_records()?
        .into_iter()
        .map(|record| record.spec.inline_shell_reason)
        .collect();
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert_eq!(
        reasons.iter().flatten().collect::<Vec<_>>(),
        [reason],
        "{reasons:?}"
    );
    let listed = project.run("", &["why", "--inline-shell-reasons"])?;
    assert_eq!(listed.status, Some(0), "{listed:?}");
    assert!(
        listed.stdout.starts_with(
            "In the most recent build under `.`, 1 step gave an inline shell reason.\n"
        ),
        "{listed:?}"
    );
    assert!(listed.stdout.contains("task `Shell`, step 1"), "{listed:?}");
    assert!(
        listed.stdout.contains(&format!("  reason: {reason}\n")),
        "{listed:?}"
    );
    assert!(!listed.stdout.contains("Plain"), "{listed:?}");
    Ok(())
}

/// The program of a task that looks for each of `paths`, which do not exist, with
/// `fs.exists()`, then fails with `fail("missing")`.
fn looks_for(paths: &[&str]) -> String {
    let mut program = String::new();
    for path in paths {
        program.push_str("fs.exists(\"");
        program.push_str(path);
        program.push_str("\")\n");
    }
    program.push_str("fail(\"missing\")");
    program
}

/// A failing task that looked for 2 missing paths lists both; one that looked for
/// 6 counts them and lists none; one that looked for none has no such line. Each
/// block is compared whole, and the paths are looked for by the task program, not
/// by a command, whose loader looks for paths that depend on the machine.
#[test]
fn a_block_lists_up_to_five_missing_paths() -> TestResult {
    for (paths, shown) in [
        (
            &["a.txt", "b.txt"][..],
            &["looked for and did not find:", "  `a.txt`", "  `b.txt`"][..],
        ),
        (
            &["1", "2", "3", "4", "5", "6"][..],
            &["looked for and did not find: 6 paths"][..],
        ),
        (&[][..], &[][..]),
    ] {
        let (_, run) = failing_build(&looks_for(paths))?;
        let line = paths.len().saturating_add(5);
        let mut expected = lines(&[
            &task("Show", "kizz.md:3", 1, "program changed", "FAIL"),
            "━━ FAIL Show  kizz.md:3 ━━",
        ]);
        expected.extend(shown.iter().map(|line| (*line).to_owned()));
        expected.extend(starlark_error("fail: missing", line, "fail(\"missing\")"));
        expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
        assert_eq!(
            support::untimed(&run.stdout),
            owned_text(&expected),
            "{paths:?}"
        );
    }
    Ok(())
}

/// A failing task's `print()` lines are in its block, after the paths and before
/// the output.
#[test]
fn a_block_holds_the_print_lines_of_its_task() -> TestResult {
    let (_, run) = failing_build("print(\"starting\")\nrun(\"false\", expect = [0])")?;
    let block: Vec<String> = untimed(&run)
        .lines()
        .skip_while(|line| !line.starts_with("━━ "))
        .take(6)
        .map(str::to_owned)
        .collect();
    assert_eq!(block, [
        "━━ FAIL Show  kizz.md:3  step 1 ━━",
        "command: false",
        "cwd: .",
        "exit: 1 (expect accepts 0)",
        "print: Show: starting",
        "stdout: none",
    ]);
    Ok(())
}

/// While a later task still runs, standard output holds the failing task's lines
/// and no line of its block: the block arrives only after the last task's line.
#[test]
fn no_line_of_a_block_arrives_before_the_last_task_ends() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Bad", "run(\"false\", expect = [0])"),
        (
            "Hold",
            "run(\"sh\", \"-c\", \": > started; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do \
             sleep 0.1; i=$((i + 1)); done\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ])?;
    let (child, mut output) = project.start_build()?;
    // The lines of `Bad`, which ended before `Hold` started.
    let mut before = Vec::new();
    for _ in 0..2 {
        let line = output.next().ok_or("kizz ended early")??;
        before.push(support::untimed_line(&line).to_owned());
    }
    assert_eq!(before, [
        task("Bad", "kizz.md:3", 1, NEW, "FAIL"),
        bare_step(1, "false", "FAIL"),
    ]);
    project.write("go", "")?;
    let rest: Vec<String> = output.collect::<Result<_, _>>()?;
    let finished = child.wait_with_output()?;
    assert_eq!(finished.status.code(), Some(1), "{rest:?}");
    let hold = rest
        .iter()
        .position(|line| line.starts_with("Hold  kizz.md:10  "))
        .ok_or("no line of Hold")?;
    let block = rest
        .iter()
        .position(|line| line.starts_with("━━ FAIL Bad"))
        .ok_or("no block of Bad")?;
    assert!(hold < block, "{rest:?}");
    Ok(())
}

/// While a later task still runs, standard output holds the line of a task that
/// left a non-zero exit unchecked and no warning line: the warning line arrives
/// only after the last task's line, just before the final line.
#[test]
fn no_warning_line_arrives_before_the_last_task_ends() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Ignore", "run(\"false\")"),
        (
            "Hold",
            "run(\"sh\", \"-c\", \": > started; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do \
             sleep 0.1; i=$((i + 1)); done\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
        ),
    ])?;
    let (child, mut output) = project.start_build()?;
    // The lines of `Ignore`, which ended before `Hold` started.
    let mut before = Vec::new();
    for _ in 0..2 {
        let line = output.next().ok_or("kizz ended early")??;
        before.push(support::untimed_line(&line).to_owned());
    }
    assert_eq!(before, [
        task("Ignore", "kizz.md:3", 1, NEW, "OK"),
        bare_step(1, "false", "OK"),
    ]);
    project.write("go", "")?;
    let rest: Vec<String> = output.collect::<Result<_, _>>()?;
    let finished = child.wait_with_output()?;
    assert_eq!(finished.status.code(), Some(0), "{rest:?}");
    let shown: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    let hold = shown
        .iter()
        .position(|line| line.starts_with("Hold  kizz.md:10  "))
        .ok_or("no line of Hold")?;
    let warning = shown
        .iter()
        .position(|line| line.starts_with("warning"))
        .ok_or("no warning line")?;
    assert!(hold < warning, "{rest:?}");
    assert_eq!(
        shown.get(warning..),
        Some(
            &[
                unchecked_kind(1, "kizz.md:3").as_str(),
                "build succeeded: 2 tasks, 0 failed, 2 ran, 0 cached",
            ][..]
        ),
        "{rest:?}"
    );
    Ok(())
}

/// `run("false", expect = [1])` accepts the exit, a task that reads `rc` checks
/// it, and a task that writes `json.encode(result)` with `fs.write`, or the result
/// with `fs.write_json`, encodes it, which checks it: none warns, so no line of
/// standard output starts with `warning`, and `--fail-unchecked` fails none. The
/// files hold the result's attributes.
#[test]
fn checked_exits_warn_about_nothing() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Expect", "run(\"false\", expect = [1])"),
        (
            "Read",
            "if run(\"false\", \"read\").rc != 1:\n    fail(\"unexpected\")",
        ),
        (
            "Encode",
            "fs.write(\"encoded.json\", json.encode(run(\"false\", \"encode\")))",
        ),
        (
            "Write",
            "fs.write_json(\"written.json\", run(\"false\", \"write\"))",
        ),
    ])?;
    for args in [
        &["build", "ci"][..],
        &["build", "--fail-unchecked", "ci"][..],
    ] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(0), "{args:?}: {run:?}");
        assert_eq!(run.stderr, "", "{args:?}: {run:?}");
        let _final = support::final_line(&run.stdout);
        assert!(
            !run.stdout.lines().any(|line| line.starts_with("warning")),
            "{args:?}: {run:?}"
        );
    }
    assert_eq!(
        fs::read_to_string(project.root.join("encoded.json"))?,
        r#"{"rc":1,"signal":null,"stdout":"","stderr":"","cached":true}"#
    );
    let written = fs::read_to_string(project.root.join("written.json"))?;
    assert!(written.contains("\"rc\": 1"), "{written}");
    assert!(written.contains("\"signal\": null"), "{written}");
    Ok(())
}

/// The body of the task `Show` of the tests of streaming: a `print()` line and a
/// command with `stream = True` that writes to both streams.
const SHOW_STREAMED: &str = "print(\"hello\")\nrun(\"sh\", \"-c\", \"echo out; echo err >&2\", stream \
                             = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")";

/// The command of [`SHOW_STREAMED`], as its lines show it.
const SHOWN_COMMAND: &str = "sh -c echo out; echo err >&2";

/// A build never streams: a task whose command has `stream = True` and whose
/// program prints prints its task line, its step line and the final line only, with
/// nothing on standard error, and neither the command's output nor the `print()`
/// line appears anywhere.
#[test]
fn a_build_echoes_no_command_output_and_no_print_line() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Show", SHOW_STREAMED)])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        untimed(&run),
        text(&[
            &task("Show", "kizz.md:3", 1, NEW, "OK"),
            &bare_step(1, SHOWN_COMMAND, "OK"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(run.stderr, "", "{run:?}");
    for word in ["out\n", "err\n", "hello"] {
        assert!(!run.stdout.contains(word), "{word}: {run:?}");
    }
    Ok(())
}

/// With `--verbose` and a fresh cache, a build prints, in order: the `started` line
/// of the step, its step line, its captured output with each line prefixed with the
/// task's name, the `print()` line with the same prefix, the task line and the
/// final line. The next `--verbose` build prints the `print()` line, then the
/// task's `unchanged` line, and neither output nor a `started` line; a build
/// without `--verbose` holds the `print()` line.
#[test]
fn verbose_shows_started_steps_their_output_and_the_print_lines() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Show", SHOW_STREAMED)])?;
    let first = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(
        untimed(&first),
        text(&[
            &format!("Show  step 1  {SHOWN_COMMAND}  started"),
            &bare_step(1, SHOWN_COMMAND, "OK"),
            "Show: inline shell reason: build test: the shell script is the step under test or the simplest stand-in for one",
            "Show: out",
            "Show: err",
            "Show: hello",
            &task("Show", "kizz.md:3", 1, NEW, "OK"),
            "  ran because:",
            &format!("    {NEVER_RUN}"),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ])
    );
    assert_eq!(first.stderr, "", "{first:?}");

    let second = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        text(&[
            "Show: hello",
            "Show  kizz.md:3  unchanged  OK",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert_eq!(second.stderr, "", "{second:?}");

    // Without `--verbose`, the `print()` line of a fully cached task is held.
    let third = project.run("", &["build", "ci"])?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert_eq!(
        untimed(&third),
        text(&[
            "ok: 1 task unchanged",
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        ])
    );
    assert_eq!(third.stderr, "", "{third:?}");
    Ok(())
}

/// The tasks of the tests of `print(..., debug=True)` in a build of several
/// passes: `Use` prints `held`, plainly, and `here` with `debug` as `debug` gives
/// it, or plainly when it is `None`, on line 6, and reads what `Make` writes.
fn two_pass_tasks(debug: Option<&str>) -> [(&'static str, String); 2] {
    let here = debug.map_or_else(
        || "print(\"here\")".to_owned(),
        |debug| format!("print(\"here\", debug = {debug})"),
    );
    [
        (
            "Use",
            format!("print(\"held\")\n{here}\nrun(\"cat\", \"out.txt\")"),
        ),
        (
            "Make",
            "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")".to_owned(),
        ),
    ]
}

/// Build the tasks of [`two_pass_tasks`] with `debug` in a new project, with the
/// options `options` before `build ci`.
fn build_two_passes(
    debug: Option<&str>,
    options: &[&str],
) -> TestResult<Run> {
    let project = Project::new()?;
    let tasks = two_pass_tasks(debug);
    let borrowed: Vec<(&str, &str)> = tasks
        .iter()
        .map(|(heading, body)| (*heading, body.as_str()))
        .collect();
    project.kizz_md("", &borrowed)?;
    let mut args = options.to_vec();
    args.extend(["build", "ci"]);
    let run = project.run("", &args)?;
    assert_eq!(run.status, Some(0), "{run:?}");
    Ok(run)
}

/// The debug lines of `Use` of [`two_pass_tasks`], once for each pass of its
/// build, which runs its program in passes 1, 2 and 3.
fn use_debug_lines() -> String {
    text(&[
        "Use  kizz.md:6  pass 1: here",
        "Use  kizz.md:6  pass 2: here",
        "Use  kizz.md:6  pass 3: here",
    ])
}

/// A `print(..., debug=True)` line goes to standard error at once in every pass,
/// with the task, the line of the call and the pass, and is never held: piped and
/// without `--verbose`, standard error is the debug line once for each pass, and
/// standard output is that of the same build with `debug=True` removed, without
/// `held` or `here`. With `--verbose`, the debug lines are the same, and the held
/// `print()` lines on standard output do not repeat them.
#[test]
fn a_debug_print_goes_to_standard_error_in_every_pass() -> TestResult {
    let debugged = build_two_passes(Some("True"), &[])?;
    assert_eq!(debugged.stderr, use_debug_lines(), "{debugged:?}");
    let plain = build_two_passes(None, &[])?;
    assert_eq!(plain.stderr, "", "{plain:?}");
    assert_eq!(untimed(&debugged), untimed(&plain));
    for word in ["held", "here"] {
        assert!(!debugged.stdout.contains(word), "{word}: {debugged:?}");
    }

    let verbose = build_two_passes(Some("True"), &["--verbose"])?;
    assert_eq!(verbose.stderr, use_debug_lines(), "{verbose:?}");
    assert!(
        verbose.stdout.lines().any(|line| line == "Use: held"),
        "{verbose:?}"
    );
    // The detail under `--verbose` says "there is no record", so look for the
    // debug text as a line's end.
    assert!(
        !verbose.stdout.lines().any(|line| line.ends_with("here")),
        "{verbose:?}"
    );
    Ok(())
}

/// A `print(..., debug=True)` in a loaded module names the module's file and the
/// line of the call.
#[test]
fn a_debug_print_in_a_module_names_the_module() -> TestResult {
    let project = Project::new()?;
    project.write(
        "lib.star",
        "def hello():\n    print(\"in lib\", debug = True)\n",
    )?;
    project.kizz_md("", &[("Lib", "load(\"lib.star\", \"hello\")\nhello()")])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "Lib  lib.star:2  pass 1: in lib\n", "{run:?}");
    Ok(())
}

/// A failing task's block holds its plain `print()` lines and not its debug line,
/// which is on standard error, once for each pass that runs its program.
#[test]
fn a_block_holds_plain_print_lines_and_not_debug_lines() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Show",
        "print(\"plain\")\nprint(\"dbg\", debug = True)\nrun(\"false\", expect = [0])",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout.lines().any(|line| line == "print: Show: plain"),
        "{run:?}"
    );
    assert!(!run.stdout.contains("dbg"), "{run:?}");
    let debug: Vec<&str> = run.stderr.lines().collect();
    assert!(!debug.is_empty(), "{run:?}");
    for (pass, line) in debug.iter().enumerate() {
        assert_eq!(
            *line,
            format!("Show  kizz.md:6  pass {}: dbg", pass.saturating_add(1)),
            "{run:?}"
        );
    }
    Ok(())
}

/// A debug line arrives on standard error as soon as the `print()` call is
/// reached: it is there while the command that follows still runs.
#[test]
fn a_debug_line_arrives_before_the_command_ends() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Hold",
        "print(\"early\", debug = True)\nrun(\"sh\", \"-c\", \": > started; i=0; while [ ! -e go ] \
         && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let mut child = project
        .command("", &["build", "ci"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().ok_or("no standard error")?;
    support::wait_for_file(&project.root.join("started"))?;
    let mut lines = BufReader::new(stderr).lines();
    let first = lines.next().ok_or("no debug line")??;
    // The command still runs: it ends only once `go` exists.
    assert!(!project.root.join("go").exists());
    assert_eq!(first, "Hold  kizz.md:5  pass 1: early");
    project.write("go", "")?;
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

/// With `--verbose`, a step's `started` line arrives while its command runs, and
/// the command's output only after it ended, after its step line.
#[test]
fn verbose_output_arrives_only_after_the_command_ended() -> TestResult {
    let project = Project::new()?;
    let script = "echo out; : > started; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.1; \
                  i=$((i + 1)); done";
    project.kizz_md("", &[(
        "Hold",
        &format!("run(\"sh\", \"-c\", \"{script}\", stream = True, inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    )])?;
    let (child, mut output) = project.start(project.command("", &["--verbose", "build", "ci"]))?;
    let command = cut(&format!("sh -c {script}"));
    let first = output.next().ok_or("no started line")??;
    assert_eq!(first, format!("Hold  step 1  {command}  started"));
    project.write("go", "")?;
    let rest: Vec<String> = output.collect::<Result<_, _>>()?;
    let finished = child.wait_with_output()?;
    assert_eq!(finished.status.code(), Some(0), "{rest:?}");
    let shown: Vec<&str> = rest
        .iter()
        .map(|line| support::untimed_line(line))
        .collect();
    assert_eq!(shown, [
        bare_step(1, &command, "OK").as_str(),
        "Hold: inline shell reason: build test: the shell script is the step under test or the simplest stand-in for one",
        "Hold: out",
        task("Hold", "kizz.md:3", 1, NEW, "OK").as_str(),
        "  ran because:",
        "    never run: there is no record for this step",
        "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
    ]);
    Ok(())
}

/// The tasks of the tests of the records, after `Stable`, which an earlier build
/// ran so it is fully cached: `Use` fails in pass 1 and passes in pass 2, once
/// `Make` wrote its input, an intermediate failure; `Bad` fails in every pass; and
/// `Ignore` leaves `false` unchecked, a warning. Their blocks open on lines 10, 17,
/// 24 and 31.
const RECORD_TASKS: [(&str, &str); 5] = [
    ("Stable", "run(\"true\")"),
    ("Use", "run(\"cat\", \"out.txt\", expect = [0])"),
    (
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ),
    (
        "Bad",
        "run(\"sh\", \"-c\", \"echo bad; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ),
    ("Ignore", "run(\"false\")"),
];

/// A project whose first build ran `Stable` alone, then given every task of
/// [`RECORD_TASKS`].
fn records_project() -> TestResult<Project> {
    let project = Project::new()?;
    project.kizz_md("", RECORD_TASKS.get(..1).ok_or("no first task")?)?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    project.kizz_md("", &RECORD_TASKS)?;
    Ok(project)
}

/// `records` with only the project's paths in the `missing` field of each
/// `failure` record and its `missing_count` replaced by `null`: the paths that a
/// command's loader or shell looks for outside the project depend on the machine,
/// as [`project_paths_only`] says of the text.
fn project_records(records: Vec<Value>) -> Vec<Value> {
    records
        .into_iter()
        .map(|mut record| {
            if let Some(object) = record.as_object_mut()
                && object.get("type") == Some(&json!("failure"))
            {
                if let Some(Value::Array(paths)) = object.get_mut("missing") {
                    paths.retain(|path| path.as_str().is_some_and(|path| !path.starts_with('/')));
                }
                object.insert("missing_count".to_owned(), Value::Null);
            }
            record
        })
        .collect()
}

/// The records of `text`, untimed ([`support::untimed_records`]) and with only
/// the project's missing paths ([`project_records`]).
fn records_of(text: &str) -> TestResult<Vec<Value>> {
    Ok(project_records(support::untimed_records(text)?))
}

/// A `task` record of the task `name` at `line` of `kizz.md`, untimed.
fn task_record(
    name: &str,
    line: u64,
    pass: u64,
    status: &str,
    ok: bool,
) -> Value {
    json!({
        "type": "task", "task": name, "file": "kizz.md", "line": line, "pass": pass,
        "status": status, "ok": ok, "seconds": null, "last_seconds": null,
    })
}

/// The `step` record of the first step, the command `command`, of the task `name`
/// at `line` of `kizz.md`, untimed.
fn step_record(
    name: &str,
    line: u64,
    pass: u64,
    command: &str,
    status: &str,
    ok: bool,
) -> Value {
    json!({
        "type": "step", "task": name, "file": "kizz.md", "line": line, "pass": pass,
        "step": 1, "kind": "command", "command": command, "status": status, "ok": ok,
        "seconds": null, "last_seconds": null,
    })
}

/// The records of a build of the project of [`records_project`], untimed and with
/// only the project's missing paths.
fn expected_records() -> Vec<Value> {
    let bad = "sh -c echo bad; exit 3";
    let make = "sh -c echo made > out.txt";
    let error = starlark_error(
        &format!("run(): command `{bad}`: exit code 3, which `expect` does not accept"),
        26,
        "run(\"sh\", \"-c\", \"echo bad; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    );
    vec![
        json!({"type": "build", "format": "kizz-build", "version": 1, "targets": "ci"}),
        task_record("Use", 10, 1, NEW, false),
        step_record("Use", 10, 1, "cat out.txt", NEW, false),
        task_record("Make", 17, 1, NEW, true),
        step_record("Make", 17, 1, make, NEW, true),
        task_record("Bad", 24, 1, NEW, false),
        step_record("Bad", 24, 1, bad, NEW, false),
        task_record("Ignore", 31, 1, NEW, true),
        step_record("Ignore", 31, 1, "false", NEW, true),
        task_record("Use", 10, 2, "changed (1 missing)", true),
        step_record("Use", 10, 2, "cat out.txt", "changed (1 missing)", true),
        json!({
            "type": "input", "task": "Use", "file": "kizz.md", "line": 10, "pass": 2,
            "step": 1, "path": "out.txt", "kind": "missing", "kinds": ["missing"],
            "change": "appeared", "detail": "looked for and not found, now appeared",
            "fields": [], "added": [], "removed": [], "retyped": [],
            "writer": "step 1 of kizz.md:17 (Make) in this build", "self_inflicted": false,
        }),
        task_record("Stable", 3, 3, "unchanged", true),
        step_record("Stable", 3, 3, "true", "cached", true),
        json!({
            "type": "failure", "task": "Bad", "file": "kizz.md", "line": 24, "pass": 1,
            "step": 1, "command": bad, "cwd": ".", "exit": 3, "signal": null, "expect": [0],
            "message": error.join("\n"), "missing": [], "missing_count": null, "print": [],
            "output": ["bad"], "output_lines": 1,
        }),
        json!({
            "type": "warning", "kind": "unchecked", "count": 1, "first_file": "kizz.md",
            "first_line": 31,
            "messages": [unchecked_false("kizz.md:31 (Ignore)", false, false)],
        }),
        json!({
            "type": "summary", "verdict": "build failed", "tasks": 5, "failed": 1, "ran": 4,
            "cached": 1, "intermediate_failures": 1, "seconds": null, "status": 1,
        }),
    ]
}

/// The text of a build of the project of [`records_project`], untimed and with
/// only the project's missing paths.
fn expected_text() -> String {
    let mut expected = lines(&[
        &task("Use", "kizz.md:10", 1, NEW, "FAIL"),
        &bare_step(1, "cat out.txt", "FAIL"),
        &task("Make", "kizz.md:17", 1, NEW, "OK"),
        &bare_step(1, "sh -c echo made > out.txt", "OK"),
        &task("Bad", "kizz.md:24", 1, NEW, "FAIL"),
        &bare_step(1, "sh -c echo bad; exit 3", "FAIL"),
        &task("Ignore", "kizz.md:31", 1, NEW, "OK"),
        &bare_step(1, "false", "OK"),
        &task("Use", "kizz.md:10", 2, "changed (1 missing)", "OK"),
        &bare_step(1, "cat out.txt", "OK"),
        "ok: 1 task unchanged",
        "━━ FAIL Bad  kizz.md:24  step 1 ━━",
        "command: sh -c echo bad; exit 3",
        "cwd: .",
        "exit: 3 (expect accepts 0)",
        "stdout:",
        "  bad",
        "stderr: none",
    ]);
    expected.extend(starlark_error(
        "run(): command `sh -c echo bad; exit 3`: exit code 3, which `expect` does not accept",
        26,
        "run(\"sh\", \"-c\", \"echo bad; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    ));
    expected.push(unchecked_kind(1, "kizz.md:31"));
    expected.push(
        "build failed: 5 tasks, 1 failed, 4 ran, 1 cached; intermediate failures: 1".to_owned(),
    );
    owned_text(&expected)
}

/// The names of the members of the JSON object `line`, in the order the line
/// writes them: the strings at depth 1 that a `:` follows.
fn member_names(line: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut depth = 0_usize;
    let mut string: Option<String> = None;
    let mut escaped = false;
    let mut last: Option<String> = None;
    for character in line.chars() {
        if let Some(text) = &mut string {
            if escaped {
                escaped = false;
                text.push(character);
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                last = string.take();
            } else {
                text.push(character);
            }
            continue;
        }
        match character {
            '"' => string = Some(String::new()),
            '{' | '[' => depth = depth.saturating_add(1),
            '}' | ']' => depth = depth.saturating_sub(1),
            ':' if depth == 1 => names.extend(last.take()),
            _ => last = None,
        }
    }
    names
}

/// Every line of `text` is one record that holds exactly the fields that
/// `kizz_core::records::RECORD_FIELDS` lists for its type, in their order.
fn assert_record_fields(text: &str) -> TestResult {
    assert_ne!(text, "");
    for line in text.lines() {
        let record: Value = serde_json::from_str(line)?;
        let kind = record
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("no type: {line}"))?;
        let expected = fields_of(kind).ok_or_else(|| format!("unknown type {kind}: {line}"))?;
        assert_eq!(member_names(line), expected, "{line}");
    }
    Ok(())
}

/// `kizz build --json` of a build of two passes with a task that fails at the end,
/// an intermediate failure, a fully cached task and a warning: every line of
/// standard output is one JSON object, and the records are exactly the expected
/// ones, the `build` record first and the `summary` record last, whose verdict and
/// counts are those of the final line of the same build with `--output` and
/// without `--json`, whose standard output is the text and whose file holds the
/// same records; with both options, standard output and the file hold the same
/// records. Every record holds the fields of its type, in order.
#[test]
fn json_and_output_write_the_records_of_the_build() -> TestResult {
    let json = records_project()?;
    let run = json.run("", &["build", "--json", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert_eq!(records_of(&run.stdout)?, expected_records());
    assert_record_fields(&run.stdout)?;

    let file = records_project()?;
    let text = file.run("", &["build", "--output=report.jsonl", "ci"])?;
    assert_eq!(text.status, Some(1), "{text:?}");
    assert_eq!(untimed(&text), expected_text());
    let written = fs::read_to_string(file.root.join("report.jsonl"))?;
    assert_eq!(records_of(&written)?, expected_records());
    assert_record_fields(&written)?;
    assert_eq!(
        support::final_line(&text.stdout),
        "build failed: 5 tasks, 1 failed, 4 ran, 1 cached; intermediate failures: 1"
    );

    let both = records_project()?;
    let run = both.run("", &["build", "--json", "--output=report.jsonl", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let written = fs::read_to_string(both.root.join("report.jsonl"))?;
    assert_eq!(records_of(&run.stdout)?, records_of(&written)?);
    assert_eq!(records_of(&written)?, expected_records());
    Ok(())
}

/// The records of a build that succeeds, and of one whose tasks are all cached,
/// hold the fields of their types, in order, end with a `summary` record that
/// matches the final line, and have a `task` record for every selected task.
#[test]
fn the_records_of_a_successful_build_hold_their_fields() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"),
    ])?;
    for (ran, cached) in [(2, 0), (0, 2)] {
        let run = project.run("", &["build", "--json", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_record_fields(&run.stdout)?;
        let records = records_of(&run.stdout)?;
        assert_eq!(
            records.last(),
            Some(&json!({
                "type": "summary", "verdict": "build succeeded", "tasks": 2, "failed": 0,
                "ran": ran, "cached": cached, "intermediate_failures": 0, "seconds": null,
                "status": 0,
            }))
        );
        let tasks: BTreeSet<&str> = records
            .iter()
            .filter(|record| record["type"] == "task")
            .filter_map(|record| record["task"].as_str())
            .collect();
        assert_eq!(tasks, BTreeSet::from(["Make", "Use"]));
    }
    Ok(())
}

/// A failure record holds the same last 40 lines of output as the block, and the
/// full count of lines.
#[test]
fn a_failure_record_holds_the_last_40_lines() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Show",
        "run(\"sh\", \"-c\", \"seq 212; exit 3\", capture = \"merged\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let run = project.run("", &["build", "--json", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let records = records_of(&run.stdout)?;
    let failure = records
        .iter()
        .find(|record| record["type"] == "failure")
        .ok_or("no failure record")?;
    let last: Vec<String> = (173..=212).map(|number: u32| number.to_string()).collect();
    assert_eq!(failure["output"], json!(last));
    assert_eq!(failure["output_lines"], json!(212));
    Ok(())
}

/// An `--output` that names a directory or a file in a missing directory is a
/// usage error, with status 2, that runs nothing and never waits for the cache
/// lock, also while another process holds it.
#[test]
fn output_usage_errors_exit_with_2_also_while_the_cache_is_locked() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Mark", "run(\"touch\", \"ran\")")])?;
    let cases = [
        (
            &["build", "--output=missing/report.jsonl", "ci"][..],
            "error: the directory of --output does not exist: ",
        ),
        (
            &["build", "--output=.", "ci"][..],
            "error: --output names a directory: .",
        ),
        (
            &["build", "--json", "--output=.", "ci"][..],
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
            let run = project.run("", args)?;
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
    assert!(!project.root.join("ran").exists());
    assert!(!project.root.join("missing").exists());
    Ok(())
}

/// A records file that cannot be written, because the build's own command
/// removed the directory of `--output`, is an error: a build that otherwise
/// succeeded exits with 2, and a failed one keeps its status 1. The gate runs as
/// root, which a read-only directory does not stop, so the directory is removed.
#[test]
fn a_records_file_that_cannot_be_written_makes_a_successful_build_exit_with_2() -> TestResult {
    for (body, status) in [
        ("run(\"rmdir\", \"out\")", 2),
        (
            "run(\"sh\", \"-c\", \"rmdir out; exit 3\", expect = [0], inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
            1,
        ),
    ] {
        let project = Project::new()?;
        project.kizz_md("", &[("Gone", body)])?;
        fs::create_dir(project.root.join("out"))?;
        let run = project.run("", &["build", "--output=out/report.jsonl", "ci"])?;
        assert_eq!(run.status, Some(status), "{body}: {run:?}");
        assert!(
            run.stderr.contains(&format!(
                "error: cannot write the records to {}: ",
                project.root.join("out/report.jsonl").display()
            )),
            "{body}: {run:?}"
        );
        assert!(!project.root.join("out").exists());
    }
    Ok(())
}

/// An interrupted build with `--output` writes the file, whose last record is
/// the `summary` with the verdict `build interrupted` and the status 130.
#[test]
fn an_interrupted_build_writes_its_records() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Wait",
        "run(\"sh\", \"-c\", \": > started; sleep 30\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
    )])?;
    let (child, lines) =
        project.start(project.command("", &["build", "--output=report.jsonl", "ci"]))?;
    let pid = libc::pid_t::try_from(child.id())?;
    // SAFETY: `kill` only sends a signal, here to the `kizz` process this test started
    // and has not yet waited for, so the process ID still names it.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(130), "{rest:?}");
    let records = records_of(&fs::read_to_string(project.root.join("report.jsonl"))?)?;
    assert_eq!(
        records.last(),
        Some(&json!({
            "type": "summary", "verdict": "build interrupted", "tasks": 1, "failed": 0,
            "ran": 1, "cached": 0, "intermediate_failures": 0, "seconds": null, "status": 130,
        }))
    );
    assert_eq!(
        records.first().map(|record| &record["type"]),
        Some(&json!("build"))
    );
    Ok(())
}

/// With `--json`, standard output holds no banner and no escape character, with
/// `--color always` and without `--no-banner` too.
#[test]
fn json_writes_no_banner_and_no_escape() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Fail", "run(\"false\", expect = [0])")])?;
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(["--color", "always", "build", "--json", "ci"])
        .env_clear()
        .env("KIZZ_CACHE_DIR", project.cache.path())
        .env("PATH", PATH)
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(!stdout.contains('\u{1b}'), "{stdout}");
    assert!(!stdout.contains("Traced, cached builds"), "{stdout}");
    assert_record_fields(&stdout)?;
    Ok(())
}

/// With `--json`, a `print(..., debug=True)` line goes to standard error once for
/// each pass, with the task, `file:line` and the pass; every line of standard
/// output is one record, and the records equal those of the same build with
/// `debug=True` removed.
#[test]
fn json_keeps_debug_lines_on_standard_error() -> TestResult {
    let mut records = Vec::new();
    for debug in [Some("True"), None] {
        let project = Project::new()?;
        let tasks = two_pass_tasks(debug);
        let borrowed: Vec<(&str, &str)> = tasks
            .iter()
            .map(|(heading, body)| (*heading, body.as_str()))
            .collect();
        project.kizz_md("", &borrowed)?;
        let run = project.run("", &["build", "--json", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        let expected = if debug.is_some() {
            use_debug_lines()
        } else {
            String::new()
        };
        assert_eq!(run.stderr, expected, "{run:?}");
        assert_record_fields(&run.stdout)?;
        records.push(records_of(&run.stdout)?);
    }
    assert_eq!(records.first(), records.last());
    Ok(())
}

/// The writer of every changed input in the tests of access kinds.
const OUTSIDE: &str = "last written by something outside kizz";

/// The kinds labels of the entries of changed inputs in `output` whose path and
/// note read `rest`: each line that, after its indentation, holds a kinds label,
/// at least two spaces, and then exactly `rest`.
fn labels_of(
    output: &str,
    rest: &str,
) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let (label, after) = line.trim_start().split_once("  ")?;
            (after.trim_start() == rest && !label.contains(' ')).then(|| label.to_owned())
        })
        .collect()
}

/// The one kinds label of the entry `rest` in `run`'s standard output, or an error
/// with the output when there is not exactly one.
fn label_of(
    run: &Run,
    rest: &str,
) -> TestResult<String> {
    match labels_of(&run.stdout, rest).as_slice() {
        [label] => Ok(label.clone()),
        labels => Err(format!("{} entries `{rest}`: {labels:?} in {run:?}", labels.len()).into()),
    }
}

/// A time as explanations show it: seconds since the Unix epoch, nine decimals.
fn epoch_seconds(
    seconds: i64,
    nanos: i64,
) -> String {
    format!("{seconds}.{nanos:09}")
}

/// The fields of a file's metadata that differ from `old` to `new`, as an
/// explanation names them: size, modified, changed and inode, `name old → new`.
fn differing_fields(
    old: &fs::Metadata,
    new: &fs::Metadata,
) -> Vec<String> {
    let fields = [
        ("size", old.size().to_string(), new.size().to_string()),
        (
            "modified",
            epoch_seconds(old.mtime(), old.mtime_nsec()),
            epoch_seconds(new.mtime(), new.mtime_nsec()),
        ),
        (
            "changed",
            epoch_seconds(old.ctime(), old.ctime_nsec()),
            epoch_seconds(new.ctime(), new.ctime_nsec()),
        ),
        ("inode", old.ino().to_string(), new.ino().to_string()),
    ];
    fields
        .into_iter()
        .filter(|(_, old, new)| old != new)
        .map(|(name, old, new)| format!("{name} {old} → {new}"))
        .collect()
}

/// A file that was read and whose content changed, with the same size, is a
/// `read` input whose content changed; `kizz build --verbose`, `kizz why` and
/// `kizz build --explain` show the same entry, with the label padded to its list.
#[test]
fn a_read_input_names_its_kind_in_every_explanation() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "aaa")?;
    project.kizz_md("", &[("Read", "run(\"cat\", \"in.txt\")")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    let entry = format!("      read  `in.txt`: content changed (hash differs); {OUTSIDE}");
    project.write("in.txt", "bbb")?;
    let verbose = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert!(
        untimed(&verbose).contains(&format!("    1 input changed:\n{entry}\n")),
        "{verbose:?}"
    );
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains(&format!("      1 input changed:\n  {entry}\n")),
        "{why:?}"
    );

    project.write("in.txt", "ccc")?;
    let explain = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(explain.status, Some(0), "{explain:?}");
    assert!(
        untimed(&explain).contains(&format!("      1 input changed:\n  {entry}\n")),
        "{explain:?}"
    );
    Ok(())
}

/// `run("cat", stdin = fs.file("in.txt"))` runs once, hits the cache in the next
/// build, and runs again after the file's content changes, with `in.txt` as the
/// changed `read` input in `--verbose` and `kizz why`; the file reaches `cat`.
#[test]
fn a_stdin_file_is_an_input_that_the_cache_check_compares() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "aaa")?;
    project.kizz_md("", &[(
        "Feed",
        "r = run(\"cat\", stdin = fs.file(\"in.txt\"), expect = [0])\nfs.write(\"out.txt\", \
         r.stdout)",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(
        untimed(&first).contains("build succeeded: 1 task, 0 failed, 1 ran, 0 cached"),
        "{first:?}"
    );
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "aaa");
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        untimed(&second).contains("build succeeded: 1 task, 0 failed, 0 ran, 1 cached"),
        "{second:?}"
    );

    let entry = format!("      read  `in.txt`: content changed (hash differs); {OUTSIDE}");
    project.write("in.txt", "bbb")?;
    let third = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert!(
        untimed(&third).contains(&format!("    1 input changed:\n{entry}\n")),
        "{third:?}"
    );
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "bbb");
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains(&format!("      1 input changed:\n  {entry}\n")),
        "{why:?}"
    );
    Ok(())
}

/// A `stdin` file that the step's `ignore` patterns match is no input: a change of
/// its content is no reason to run, and the step stays cached.
#[test]
fn an_ignored_stdin_file_is_no_reason_to_run() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "aaa")?;
    project.kizz_md("", &[(
        "Feed",
        "run(\"cat\", stdin = fs.file(\"in.txt\"), ignore = [\"in.txt\"], expect = [0])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    project.write("in.txt", "bbb, longer")?;
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        untimed(&second).contains("build succeeded: 1 task, 0 failed, 0 ran, 1 cached"),
        "{second:?}"
    );
    Ok(())
}

/// A `stdin` file that does not exist fails the task with `run(): stdin file`, its
/// absolute path, the reason and the source line, before the command starts: no
/// step line shows, and nothing is stored.
#[test]
fn a_missing_stdin_file_fails_the_task_before_the_command_starts() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Feed",
        "run(\"tee\", \"out.txt\", stdin = fs.file(\"missing.txt\"))",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let message = format!(
        "run(): stdin file {}: No such file or directory (os error 2)",
        project.root.join("missing.txt").display()
    );
    let mut expected = lines(&[
        &task("Feed", "kizz.md:3", 1, "program changed", "FAIL"),
        "━━ FAIL Feed  kizz.md:3 ━━",
    ]);
    expected.extend(starlark_error(
        &message,
        5,
        "run(\"tee\", \"out.txt\", stdin = fs.file(\"missing.txt\"))",
    ));
    expected.push("build failed: 1 task, 1 failed, 1 ran, 0 cached".to_owned());
    assert_eq!(untimed(&run), owned_text(&expected));
    assert!(!project.root.join("out.txt").exists());
    assert_eq!(project.step_records()?.len(), 0);
    Ok(())
}

/// Bytes that are not UTF-8 reach the command unchanged: `tee` writes them to a
/// file byte for byte.
#[test]
fn stdin_bytes_reach_the_command_unchanged() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Feed",
        "run(\"tee\", \"out.bin\", stdin = b\"\\xff\\x00a\\xc3\", expect = [0])",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(fs::read(project.root.join("out.bin"))?, b"\xff\x00a\xc3");
    Ok(())
}

/// The binary output of one command chains into the `stdin` of the next: `cat`
/// writes a fixture that is not UTF-8, and `tee` gets `stdout_bytes`, or
/// `output_bytes` with `capture = "merged"`, and writes the same bytes; a second
/// build takes both steps from the cache, and their files still match.
#[test]
fn binary_output_chains_into_stdin() -> TestResult {
    let fixture: &[u8] = b"\xff\xfe\x00kizz\xc3\n\x80";
    let project = Project::new()?;
    fs::write(project.root.join("in.bin"), fixture)?;
    project.kizz_md("", &[(
        "Chain",
        "a = run(\"cat\", \"in.bin\", expect = [0])\nrun(\"tee\", \"out.bin\", stdin = \
         a.stdout_bytes, expect = [0])\nm = run(\"cat\", \"in.bin\", capture = \"merged\", \
         expect = [0])\nrun(\"tee\", \"merged.bin\", stdin = m.output_bytes, expect = [0])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(fs::read(project.root.join("out.bin"))?, fixture);
    assert_eq!(fs::read(project.root.join("merged.bin"))?, fixture);
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        untimed(&second).contains("build succeeded: 1 task, 0 failed, 0 ran, 1 cached"),
        "{second:?}"
    );
    assert_eq!(fs::read(project.root.join("out.bin"))?, fixture);
    assert_eq!(fs::read(project.root.join("merged.bin"))?, fixture);
    Ok(())
}

/// An untraced command gets each kind of `stdin` as a traced one does: text,
/// bytes that are not UTF-8, and a file, which `tee` writes byte for byte.
#[test]
fn an_untraced_command_gets_text_bytes_or_a_file_on_stdin() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "from the file\n")?;
    project.kizz_md("", &[(
        "Feed",
        "run(\"tee\", \"text.txt\", stdin = \"text\\n\", untraced = True, expect = [0])\n\
         run(\"tee\", \"bytes.bin\", stdin = b\"\\xff\\x00a\", untraced = True, expect = [0])\n\
         run(\"tee\", \"file.txt\", stdin = fs.file(\"in.txt\"), untraced = True, expect = [0])",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(fs::read_to_string(project.root.join("text.txt"))?, "text\n");
    assert_eq!(fs::read(project.root.join("bytes.bin"))?, b"\xff\x00a");
    assert_eq!(
        fs::read_to_string(project.root.join("file.txt"))?,
        "from the file\n"
    );
    Ok(())
}

/// A large `stdin` file, 64 MiB and sparse, reaches the command whole: `wc -c`
/// counts every byte. kizz opens the file as the command's descriptor 0 and does
/// not read it into memory; that is checked by design review, not measured here.
#[test]
fn a_large_sparse_stdin_file_reaches_the_command() -> TestResult {
    const SIZE: u64 = 64 * 1024 * 1024;
    let project = Project::new()?;
    fs::File::create(project.root.join("big.bin"))?.set_len(SIZE)?;
    project.kizz_md("", &[(
        "Count",
        "r = run(\"wc\", \"-c\", stdin = fs.file(\"big.bin\"), expect = [0])\nfs.write(\"count.txt\", \
         r.stdout.strip())",
    )])?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        fs::read_to_string(project.root.join("count.txt"))?,
        SIZE.to_string()
    );
    Ok(())
}

/// A `stdin` file that an earlier step of the same task writes is an input of the
/// later step: when the earlier step writes other content, the later step runs
/// again, and `kizz why` names the earlier step as the file's writer.
#[test]
fn a_stdin_file_written_by_an_earlier_step_names_that_step() -> TestResult {
    let project = Project::new()?;
    project.write("v.txt", "aaa")?;
    project.kizz_md("", &[(
        "Feed",
        "v = fs.read(\"v.txt\")\nrun(\"tee\", \"in.txt\", stdin = v, expect = [0])\nr = \
         run(\"cat\", stdin = fs.file(\"in.txt\"), expect = [0])\nfs.write(\"out.txt\", r.stdout)",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "aaa");
    project.write("v.txt", "bbb")?;
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(fs::read_to_string(project.root.join("out.txt"))?, "bbb");
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout.contains(
            "`in.txt`: content changed (hash differs); last written by step 1 of kizz.md:3 (Feed)"
        ),
        "{why:?}"
    );
    Ok(())
}

/// A `stdin` file that something else changes while the command runs, after the
/// command started reading it, is not cached: the build warns with the file, and
/// the step's record says it was not cached, so the next build runs it again.
#[test]
fn a_stdin_file_changed_during_the_run_is_not_cached() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "the old input\n")?;
    make_fifo(&project.root.join("fifo"))?;
    let script = "cat > copy; : > started; cat fifo";
    project.kizz_md("", &[(
        "Wait",
        &format!(
            "run(\"sh\", \"-c\", \"{script}\", stdin = fs.file(\"in.txt\"), stream = True, \
             inline_shell_reason = \"build test: the shell script is the step under test or the \
             simplest stand-in for one\")"
        ),
    )])?;
    let (child, lines) = project.start(project.command("", &["--verbose", "build", "ci"]))?;
    project.write("in.txt", "edited while the command ran\n")?;
    {
        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(project.root.join("fifo"))?;
        io::Write::write_all(&mut fifo, b"done\n")?;
    }
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{rest:?} {stderr}");
    assert!(
        rest.iter()
            .any(|line| line.contains("something else changed 1 file while")),
        "{rest:?}"
    );
    assert!(
        rest.iter().any(|line| line.contains("`in.txt`")),
        "{rest:?}"
    );
    assert_eq!(
        fs::read_to_string(project.root.join("copy"))?,
        "the old input\n"
    );
    let records = project.step_records()?;
    let [record] = records.as_slice() else {
        return Err(format!("expected one record, found {records:?}").into());
    };
    assert!(record.not_cached.is_some(), "{record:?}");
    Ok(())
}

/// The bytes of a step that is taken from the cache are its recorded output: the
/// task program runs again because a file it read changed, its `cat` step is a
/// cache hit, and the `stdout_bytes` of that hit reach a new `tee` step unchanged.
#[test]
fn the_bytes_of_a_cached_step_chain_into_a_step_that_runs() -> TestResult {
    let fixture: &[u8] = b"\xff\xfe\x00kizz\xc3\n\x80";
    let project = Project::new()?;
    fs::write(project.root.join("in.bin"), fixture)?;
    project.write("v.txt", "1")?;
    project.kizz_md("", &[(
        "Chain",
        "v = fs.read(\"v.txt\")\na = run(\"cat\", \"in.bin\", expect = [0])\nrun(\"tee\", \
         \"out-\" + v + \".bin\", stdin = a.stdout_bytes, expect = [0])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(fs::read(project.root.join("out-1.bin"))?, fixture);
    project.write("v.txt", "2")?;
    let second = project.run("", &["build", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    let shown = untimed(&second);
    assert!(
        shown.contains(&bare_step(2, "tee out-2.bin", "OK")) && !shown.contains("step 1  cat"),
        "the `cat` step ran again: {second:?}"
    );
    assert_eq!(fs::read(project.root.join("out-2.bin"))?, fixture);
    Ok(())
}

/// A step whose `stdin` changes from text to a file at the same position runs
/// again, explained as "`stdin` changed" with the file's path.
#[test]
fn a_stdin_that_changes_from_text_to_a_file_names_the_file() -> TestResult {
    let project = Project::new()?;
    project.write("in.txt", "file\n")?;
    project.write("kind.txt", "text")?;
    // The task program reads the kind from a file, so that changing the file
    // changes `stdin` and not the program.
    project.kizz_md("", &[(
        "Feed",
        "kind = fs.read(\"kind.txt\")\nrun(\"cat\", stdin = fs.file(\"in.txt\") if kind == \
         \"file\" else \"text\\n\", expect = [0])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    project.write("kind.txt", "file")?;
    let second = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        untimed(&second).contains("      `stdin` changed from text to the file `in.txt`\n"),
        "{second:?}"
    );
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    assert!(
        why.stdout
            .contains("`stdin` changed from text to the file `in.txt`"),
        "{why:?}"
    );
    Ok(())
}

/// A program whose content changed, with the same size, is an `exec` input: the
/// program changed. The program is a copy of `/bin/sh` whose last byte, in its
/// section headers, which running it never reads, is changed.
#[test]
fn a_changed_program_is_an_exec_input() -> TestResult {
    let project = Project::new()?;
    let status = Command::new("/bin/cp")
        .env_clear()
        .arg("/bin/sh")
        .arg(project.root.join("prog"))
        .status()?;
    assert!(status.success());
    fs::set_permissions(project.root.join("prog"), fs::Permissions::from_mode(0o755))?;
    project.kizz_md("", &[("Exec", "run(\"./prog\", \"-c\", \"exit 0\")")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    // The new program is written to another file, which nothing runs, and renamed
    // over the old one, so no child can inherit a handle open for writing on the
    // program it runs.
    let program = fs::read(project.root.join("prog"))?;
    let mut changed = program.clone();
    let last = changed.last_mut().ok_or("empty program")?;
    *last ^= 1;
    let new = project.root.join("prog.new");
    fs::write(&new, &changed)?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
    fs::rename(&new, project.root.join("prog"))?;
    assert_eq!(fs::read(project.root.join("prog"))?.len(), program.len());

    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let label = label_of(
        &run,
        &format!("`prog`: the program changed (hash differs); {OUTSIDE}"),
    )?;
    assert!(label.starts_with("exec"), "{label} in {run:?}");
    Ok(())
}

/// A file that was only checked, and then replaced by another file, is a
/// `probe` input: its metadata only, not read, so not hashed, with the inode and
/// every other field that differs, old and new; `kizz run` names it the same way
/// on one line.
#[test]
fn a_replaced_probed_file_names_every_field_that_differs() -> TestResult {
    let project = Project::new()?;
    project.write("probed.txt", "a")?;
    project.kizz_md("", &[("Probe", "run(\"test\", \"-e\", \"probed.txt\")")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    let path = project.root.join("probed.txt");
    let old = fs::metadata(&path)?;

    project.write("probed.new", "longer")?;
    fs::rename(project.root.join("probed.new"), &path)?;
    let new = fs::metadata(&path)?;
    let fields = differing_fields(&old, &new);
    assert!(fields.iter().any(|field| field.starts_with("inode ")));
    let change = format!(
        "metadata only, not read, so not hashed: {}",
        fields.join(", ")
    );
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        label_of(&run, &format!("`probed.txt`: {change}; {OUTSIDE}"))?,
        "probe",
        "{run:?}"
    );
    Ok(())
}

/// The status of a step that ran because inputs changed counts them by kind, on
/// the task line and the step line, in the cyan of the other `… changed`
/// statuses, and holds no path.
#[test]
fn the_status_counts_changed_inputs_by_kind() -> TestResult {
    let project = Project::new()?;
    project.write("a.txt", "aaa")?;
    project.write("b.txt", "aaa")?;
    project.write("c.txt", "c")?;
    // A second step that also runs again, so that each step line carries its own
    // status.
    project.kizz_md("", &[(
        "Mix",
        "run(\"sh\", \"-c\", \"cat a.txt b.txt && test -e c.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")\nrun(\"cat\", \"a.txt\")",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    let change = |content: &str| -> TestResult {
        project.write("a.txt", content)?;
        project.write("b.txt", content)?;
        project.write("c.new", content)?;
        fs::rename(project.root.join("c.new"), project.root.join("c.txt"))?;
        Ok(())
    };
    let status = "changed (2 read, 1 probe)";
    change("bbb")?;
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        untimed(&run).starts_with(&text(&[
            &task("Mix", "kizz.md:3", 1, status, "OK"),
            &step(1, "sh -c cat a.txt b.txt && test -e c.txt", status, "OK"),
            &step(2, "cat a.txt", "changed (1 read)", "OK"),
        ])),
        "{run:?}"
    );

    // The same build with `--color always`: the status is cyan, as `changed (N
    // files)` was.
    change("ccc")?;
    let styled = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(["--color", "always", "--no-banner", "build", "ci"])
        .env_clear()
        .env("KIZZ_CACHE_DIR", project.cache.path())
        .env("PATH", PATH)
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&styled.stdout);
    assert_eq!(styled.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains(&format!("\u{1b}[36m{status}\u{1b}[0m")),
        "{stdout}"
    );
    Ok(())
}

/// A path that was looked for and not found, and now exists, is a `missing`
/// input.
#[test]
fn a_path_that_appeared_is_a_missing_input() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Look",
        "run(\"test\", \"-e\", \"later.txt\", expect = [0, 1])",
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    project.write("later.txt", "here")?;
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        label_of(
            &run,
            &format!("`later.txt`: looked for and not found, now appeared; {OUTSIDE}")
        )?,
        "missing",
        "{run:?}"
    );
    Ok(())
}

/// A listed directory with an entry added and one removed is a `list` input that
/// names both, and one whose entries are the same in another order is a `list`
/// input whose order changed. The test writes the reversed listing into the
/// stored record.
#[test]
fn a_listed_directory_names_its_entries_or_its_order() -> TestResult {
    let project = Project::new()?;
    for name in ["a", "b"] {
        project.write(&format!("listed/{name}"), name)?;
    }
    project.kizz_md("", &[("List", "run(\"ls\", \"listed\")")])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    fs::remove_file(project.root.join("listed/a"))?;
    project.write("listed/c", "c")?;
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let label = label_of(
        &run,
        &format!("`listed`: entries changed: + `c`, - `a`; {OUTSIDE}"),
    )?;
    assert!(label.starts_with("list"), "{label} in {run:?}");

    let listed = project.root.join("listed");
    let store = Store::open(project.cache.path())?;
    let mut txn = store.write()?;
    for (key, mut record) in txn.scan::<StepRecord>(&[])? {
        for observation in &mut record.observations {
            if observation.path == listed
                && let PathState::Directory {
                    listing: Some(listing),
                    ..
                } = &mut observation.state
            {
                let entries = listing.entries.clone().ok_or("no entries")?;
                *listing = kizz_core::observe::listing(entries.into_iter().rev().collect());
            }
        }
        txn.put(&key, &record)?;
    }
    txn.commit()?;
    store.close()?;
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let label = label_of(
        &run,
        &format!("`listed`: order of entries changed; {OUTSIDE}"),
    )?;
    assert!(label.starts_with("list"), "{label} in {run:?}");
    Ok(())
}

/// The `input` records of the records `records` whose task is `name`.
fn input_records<'r>(
    records: &'r [Value],
    name: &str,
) -> Vec<&'r Value> {
    records
        .iter()
        .filter(|record| record["type"] == "input" && record["task"] == name)
        .collect()
}

/// `kizz build --json` follows the `step` record of each step that ran because
/// inputs changed with an `input` record for each of them: a read file whose
/// content changed, a probed file that was replaced, with an object for each
/// differing field, and a listed directory with the names that appeared and
/// disappeared. Each record's kinds and detail are those of the entry that
/// `kizz why` prints for it. A cached step and a step that ran because it is
/// marked `always` have none. `--output` writes the same records.
#[test]
fn json_input_records_name_the_kind_and_change_of_each_input() -> TestResult {
    let project = Project::new()?;
    project.write("a.txt", "aaa")?;
    project.write("probed.txt", "p")?;
    for name in ["a", "b"] {
        project.write(&format!("listed/{name}"), name)?;
    }
    project.kizz_md("", &[
        ("Read", "run(\"cat\", \"a.txt\")"),
        ("Probe", "run(\"test\", \"-e\", \"probed.txt\")"),
        ("List", "run(\"ls\", \"listed\")"),
        ("Stable", "run(\"true\")"),
        ("Again", "run(\"true\", always = True)"),
    ])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    project.write("a.txt", "bbb")?;
    let probed = project.root.join("probed.txt");
    let old = fs::metadata(&probed)?;
    project.write("probed.new", "longer")?;
    fs::rename(project.root.join("probed.new"), &probed)?;
    let new = fs::metadata(&probed)?;
    fs::remove_file(project.root.join("listed/a"))?;
    project.write("listed/c", "c")?;

    let run = project.run("", &["build", "--json", "--output=records.jsonl", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_record_fields(&run.stdout)?;
    let records = records_of(&run.stdout)?;
    let written = fs::read_to_string(project.root.join("records.jsonl"))?;
    assert_eq!(records_of(&written)?, records);

    // Each input record follows the step record of its step.
    for (index, record) in records.iter().enumerate() {
        if record["type"] == "input" {
            let before = index
                .checked_sub(1)
                .and_then(|before| records.get(before))
                .ok_or("an input record comes first")?;
            assert!(
                ["step", "input"].contains(&before["type"].as_str().unwrap_or("")),
                "{before}"
            );
            assert_eq!(before["task"], record["task"], "{before}");
        }
    }
    assert_eq!(input_records(&records, "Stable"), Vec::<&Value>::new());
    assert_eq!(input_records(&records, "Again"), Vec::<&Value>::new());

    let [read] = input_records(&records, "Read")[..] else {
        return Err(format!("not one input of Read: {records:?}").into());
    };
    assert_eq!(
        read,
        &json!({
            "type": "input", "task": "Read", "file": "kizz.md", "line": 3, "pass": 1,
            "step": 1, "path": "a.txt", "kind": "read", "kinds": ["read"],
            "change": "content", "detail": "content changed (hash differs)",
            "fields": [], "added": [], "removed": [], "retyped": [],
            "writer": "something outside kizz", "self_inflicted": false,
        })
    );

    let [probe] = input_records(&records, "Probe")[..] else {
        return Err(format!("not one input of Probe: {records:?}").into());
    };
    let fields = record_fields(probe)?;
    assert_eq!(fields, differing_fields(&old, &new), "{probe}");
    assert!(fields.iter().any(|field| field.starts_with("inode ")));
    assert_eq!(probe["path"], "probed.txt");
    assert_eq!(probe["kind"], "probe");
    assert_eq!(probe["kinds"], json!(["probe"]));
    assert_eq!(probe["change"], "metadata");
    assert_eq!(
        probe["detail"],
        format!(
            "metadata only, not read, so not hashed: {}",
            fields.join(", ")
        )
    );

    let list = input_records(&records, "List")
        .into_iter()
        .find(|record| record["path"] == "listed")
        .ok_or("no input record of `listed`")?;
    assert_eq!(list["kind"], "list");
    assert_eq!(list["change"], "entries");
    assert_eq!(list["added"], json!(["c"]));
    assert_eq!(list["removed"], json!(["a"]));
    assert_eq!(list["retyped"], json!([]));
    assert_eq!(list["detail"], "entries changed: + `c`, - `a`");

    // `kizz why` prints the same kinds and the same change text for each.
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    for record in [read, probe, list] {
        assert_why_entry(&why, record)?;
    }
    Ok(())
}

/// The `fields` of the `input` record `record`, each as an explanation writes a
/// differing field: `name old → new`.
fn record_fields(record: &Value) -> TestResult<Vec<String>> {
    Ok(record["fields"]
        .as_array()
        .ok_or("no fields")?
        .iter()
        .map(|field| {
            format!(
                "{} {} → {}",
                field["name"].as_str().unwrap_or(""),
                field["old"].as_str().unwrap_or(""),
                field["new"].as_str().unwrap_or("")
            )
        })
        .collect())
}

/// `why`, the output of `kizz why`, has exactly one entry of the input of the
/// `input` record `record`, with its path, its detail and its writer, whose kinds
/// label is the record's `kinds` joined with `+`, and starts with its `kind`.
fn assert_why_entry(
    why: &Run,
    record: &Value,
) -> TestResult {
    let rest = format!(
        "`{}`: {}; last written by {}",
        record["path"].as_str().unwrap_or(""),
        record["detail"].as_str().unwrap_or(""),
        record["writer"].as_str().unwrap_or("")
    );
    let kinds: Vec<&str> = record["kinds"]
        .as_array()
        .ok_or("no kinds")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let label = label_of(why, &rest)?;
    assert_eq!(label, kinds.join("+"), "{why:?}");
    assert_eq!(label.split('+').next(), record["kind"].as_str(), "{why:?}");
    Ok(())
}

/// A path whose extended attribute changed, with the same content, is an input
/// whose kinds include `xattr`, and its change names the attribute. The command
/// reads the file too: an attribute change always changes the change time, and
/// a file that was not read compares that metadata first.
#[test]
fn a_changed_extended_attribute_is_an_xattr_input() -> TestResult {
    let project = Project::new()?;
    project.write("input.txt", "input\n")?;
    let input = project.root.join("input.txt");
    set_attribute(&input, "user.kizz", b"one")?;
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    project.kizz_md("", &[(
        "Attr",
        &format!(
            "run(\"{helper}\", \"helper_process\", \"--exact\", \"--test-threads=1\", env = \
             {{\"{HELPER_VARIABLE}\": \"xattr\"}})"
        ),
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    set_attribute(&input, "user.kizz", b"two")?;
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let label = label_of(
        &run,
        &format!("`input.txt`: extended attributes changed: ~ `user.kizz`; {OUTSIDE}"),
    )?;
    assert!(
        label.split('+').any(|kind| kind == "xattr"),
        "{label} in {run:?}"
    );
    Ok(())
}

/// A file that its own command writes and then reads, and that this command
/// wrote with other arguments in the previous build, lists `write` in its label,
/// with the line of a self-inflicted input under its entry.
#[test]
fn a_file_its_command_writes_and_reads_lists_write() -> TestResult {
    let project = Project::new()?;
    project.write("state.txt", "x")?;
    let step = |text: &str| {
        format!(
            "run(\"sh\", \"-c\", \"echo {text} >> state.txt; cat state.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")"
        )
    };
    for text in ["a", "bb"] {
        project.kizz_md("", &[("State", &step(text))])?;
        let built = project.run("", &["build", "ci"])?;
        assert_eq!(built.status, Some(0), "{built:?}");
    }
    project.kizz_md("", &[("State", &step("a"))])?;
    let run = project.run("", &["build", "--explain", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let lines: Vec<&str> = run.stdout.lines().collect();
    let at = lines
        .iter()
        .position(|line| {
            line.trim_start()
                .split_once("  ")
                .is_some_and(|(label, rest)| {
                    label.ends_with("+write") && rest.trim_start().starts_with("`state.txt`: ")
                })
        })
        .ok_or_else(|| format!("no entry of `state.txt` with write: {run:?}"))?;
    let next = lines.get(at.saturating_add(1)).copied().unwrap_or_default();
    assert_eq!(
        next.trim_start(),
        "re-ran because `state.txt` changed; this command writes that file and also reads it",
        "{run:?}"
    );
    Ok(())
}

/// Under `--verbose` a list of more than 20 changed inputs shows its first 20,
/// each label padded to the longest label of the whole list, also of the inputs
/// it leaves out, and then counts the rest.
#[test]
fn a_capped_list_of_inputs_keeps_its_labels_aligned() -> TestResult {
    let project = Project::new()?;
    let names: Vec<String> = (0..21).map(|index| format!("f{index:02}.txt")).collect();
    for name in &names {
        project.write(name, "a")?;
    }
    project.write("p.txt", "p")?;
    project.kizz_md("", &[(
        "Many",
        &format!(
            "run(\"sh\", \"-c\", \"cat {} >/dev/null; test -e p.txt\", inline_shell_reason = \"build test: the shell script is the step under test or the simplest stand-in for one\")",
            names.join(" ")
        ),
    )])?;
    let first = project.run("", &["build", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    for name in &names {
        project.write(name, "b")?;
    }
    fs::set_permissions(
        project.root.join("p.txt"),
        fs::Permissions::from_mode(0o600),
    )?;
    let run = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let shown = untimed(&run);
    assert!(
        shown.contains(&format!(
            "    22 inputs changed:\n      read   `f00.txt`: content changed (hash differs); \
             {OUTSIDE}\n"
        )),
        "{run:?}"
    );
    assert!(
        shown.contains(&format!(
            "      read   `f19.txt`: content changed (hash differs); {OUTSIDE}\n      … and 2 \
             more\n"
        )),
        "{run:?}"
    );
    assert!(!shown.contains("`p.txt`"), "{run:?}");
    Ok(())
}
