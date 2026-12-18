// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz build` and `kizz run` on cache clones ("Cache
//! clones"): parallel builds on one cache do not wait for each other's whole run,
//! each starts from the records that the cache held when it started, an interrupted
//! build keeps what it finished, a killed one leaves a clone that the next build or
//! run recovers, a merge that fails keeps the build's own exit status,
//! `KIZZ_CACHE_TIMINGS=1` prints the clone's and the merge's line, and a build that
//! the network policy denies beside a running allowed one merges its clone and
//! stores no record of the denied step, and parallel builds whose steps looked
//! names up merge records that hold them.
//!
//! Each test writes its projects into temporary directories and gives every run of
//! `kizz` a temporary cache, shared by the projects of the test. Every run gets an
//! explicit environment that holds only `KIZZ_CACHE_DIR`, `PATH`, which the tasks
//! inherit, and, for the test of a failed merge, `KIZZ_TEST_FAIL_MERGE`, for the
//! test of the timings, `KIZZ_CACHE_TIMINGS`, and for the test of the network
//! policy, both that and `KIZZ_TEST_RESOLV_CONF`, which names a loopback
//! nameserver where nothing listens. Every address is on the loopback interface.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    io::{self, BufRead as _, BufReader, Write as _},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use kizz_store::{
    CLONES_DIR, CLONES_LOCK_FILE_NAME, CacheLock, ClonesLock, LOCK_FILE_NAME, LockDetails,
    LockOptions, StepRecord, Store,
};
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The variable that makes the merge of a run's own clone fail.
const FAIL_MERGE: &str = "KIZZ_TEST_FAIL_MERGE";

/// How long a run of `kizz` that must not wait may take before the test kills it
/// and fails.
const DEADLINE: Duration = Duration::from_secs(60);

/// The notice of a merge that failed, as it starts.
const NOT_MERGED: &str = "this run's results were not merged into the cache yet: ";

/// The start of the notice of a process that waits for the cache lock.
const WAITING: &str = "waiting for the kizz cache";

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

/// A cache in a temporary directory, which the projects of a test share.
struct Cache {
    /// The cache directory.
    dir: TempDir,
}

impl Cache {
    /// An empty cache.
    fn new() -> TestResult<Self> {
        Ok(Self {
            dir: tempfile::tempdir()?,
        })
    }

    /// The cache directory.
    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The names in `<cache>/clones/`; none when it does not exist.
    fn clones(&self) -> TestResult<Vec<String>> {
        let dir = self.path().join(CLONES_DIR);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    /// Every step record of the canonical database, with the database closed again.
    fn step_records(&self) -> TestResult<Vec<StepRecord>> {
        let store = Store::open(self.path())?;
        let records = {
            let txn = store.read()?;
            txn.scan::<StepRecord>(&[])?
        };
        store.close()?;
        Ok(records.into_iter().map(|(_, record)| record).collect())
    }

    /// The step record of the command whose last argument is `last`.
    fn record_of(
        &self,
        last: &str,
    ) -> TestResult<StepRecord> {
        self.step_records()?
            .into_iter()
            .find(|record| record.spec.argv.last().map(String::as_str) == Some(last))
            .ok_or_else(|| format!("no step record of {last:?}").into())
    }

    /// Require what a normal exit leaves: no clone, no `kizz.lock`, `clones.lock`,
    /// and no journal key in the canonical database.
    fn assert_settled(&self) -> TestResult {
        assert_eq!(self.clones()?, Vec::<String>::new());
        assert!(!self.path().join(LOCK_FILE_NAME).exists());
        assert!(self.path().join(CLONES_LOCK_FILE_NAME).exists());
        let store = Store::open(self.path())?;
        let journal = store.journal()?;
        store.close()?;
        assert!(journal.is_empty(), "{journal:?}");
        Ok(())
    }
}

/// A project in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
}

impl Project {
    /// A project whose `kizz.md` is `kizz_md`.
    fn new(kizz_md: &str) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(root.join("kizz.md"), kizz_md)?;
        Ok(Self { _dir: dir, root })
    }

    /// The command that runs `kizz --color never --no-banner` with `args` in the
    /// project, with `cache`, `PATH`, and no other environment.
    fn command(
        &self,
        cache: &Cache,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", cache.path())
            .env("PATH", PATH)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Run `command` and wait at most [`DEADLINE`] for it to end; a run that takes
    /// longer is killed and fails the test.
    fn finish(mut command: Command) -> TestResult<Run> {
        finish_child(command.spawn()?)
    }

    /// Run `kizz` with `args` in the project on `cache`, as [`Self::finish`] does.
    fn run(
        &self,
        cache: &Cache,
        args: &[&str],
    ) -> TestResult<Run> {
        Self::finish(self.command(cache, args))
    }

    /// Start `kizz` with `args` in the project on `cache`, and wait until its
    /// command creates the file `started`.
    fn start(
        &self,
        cache: &Cache,
        args: &[&str],
    ) -> TestResult<Child> {
        let child = self.command(cache, args).spawn()?;
        support::wait_for_file(&self.root.join("started"))?;
        Ok(child)
    }

    /// Write a line into the project's FIFO, `fifo`, which ends the `cat fifo` that
    /// blocks there.
    fn release(&self) -> TestResult {
        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(self.root.join("fifo"))?;
        fifo.write_all(b"done\n")?;
        Ok(())
    }
}

/// Wait at most [`DEADLINE`] for `child` to end, killing it and failing after.
fn finish_child(mut child: Child) -> TestResult<Run> {
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > DEADLINE {
            child.kill()?;
            let output = child.wait_with_output()?;
            return Err(format!(
                "kizz did not end within {DEADLINE:?}: {}",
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

/// Make a FIFO at `path`.
fn make_fifo(path: &Path) -> TestResult {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: `path` is a NUL-terminated string.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Send `signal` to `child`.
fn signal(
    child: &Child,
    signal: libc::c_int,
) -> TestResult {
    let pid = libc::pid_t::try_from(child.id())?;
    // SAFETY: `kill` only sends a signal, here to a `kizz` process that the test
    // started and has not yet waited for, so the process ID still names it.
    let sent = unsafe { libc::kill(pid, signal) };
    if sent != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// A `kizz.md` with one task, `name`, of target `ci` and runnable, whose program
/// runs the commands `body`.
fn one_task(
    name: &str,
    body: &str,
) -> String {
    format!(
        "# {name}\n\n```starlark {name} tags=[ci] runnable\nenv.inherit(\"PATH\")\n{body}\n```\n"
    )
}

/// A task that creates `started` and then blocks reading `fifo` until the test
/// writes it.
const HOLD: &str = "run(\"sh\", \"-c\", \": > started; cat fifo\", inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")";

/// A task whose one command prints `quick`.
const QUICK: &str = "run(\"echo\", \"quick\")";

/// While a `kizz` with `holding` blocks in a command of one project, a `kizz` with
/// `quick` in another project on the same cache finishes with status 0 and prints
/// no waiting notice; after both end, each project is fully cached and `kizz why`
/// shows the steps of both.
fn parallel_runs_do_not_wait(
    holding: &[&str],
    quick: &[&str],
) -> TestResult {
    let cache = Cache::new()?;
    let first = Project::new(&one_task("hold", HOLD))?;
    make_fifo(&first.root.join("fifo"))?;
    let second = Project::new(&one_task("quick", QUICK))?;

    let held = first.start(&cache, holding)?;
    let other = second.run(&cache, quick)?;
    assert_eq!(other.status, Some(0), "{other:?}");
    assert!(!other.stderr.contains(WAITING), "{other:?}");
    assert_eq!(cache.clones()?.len(), 1, "the first run's clone is live");

    first.release()?;
    let held = finish_child(held)?;
    assert_eq!(held.status, Some(0), "{held:?}");
    assert!(!held.stderr.contains(WAITING), "{held:?}");
    cache.assert_settled()?;

    // A cache hit runs nothing, so the first project's command does not block on
    // its FIFO again; a miss would, and the deadline would fail the test.
    for (project, last) in [(&first, ": > started; cat fifo"), (&second, "quick")] {
        let again = project.run(&cache, &["build", "ci"])?;
        assert_eq!(again.status, Some(0), "{again:?}");
        assert_eq!(
            support::final_line(&again.stdout),
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
            "{again:?}"
        );
        let why = project.run(&cache, &["why"])?;
        assert_eq!(why.status, Some(0), "{why:?}");
        assert!(why.stdout.contains(last), "{why:?}");
    }
    cache.assert_settled()
}

/// While one `kizz build` blocks in a command, a second `kizz build` in another
/// project on the same cache starts, finishes with status 0 and prints no waiting
/// notice. This replaces the test that a second build waits for the whole first.
#[test]
fn a_build_in_another_project_does_not_wait_for_a_running_build() -> TestResult {
    parallel_runs_do_not_wait(&["build", "ci"], &["build", "ci"])
}

/// The same for `kizz run`.
#[test]
fn a_run_in_another_project_does_not_wait_for_a_running_run() -> TestResult {
    parallel_runs_do_not_wait(&["run", "hold"], &["run", "quick"])
}

/// A second build of the same project, started while the first still runs, sees
/// the records that the cache held when it started: a task built before is cached.
#[test]
fn a_second_build_of_the_same_project_sees_the_records_of_the_cache() -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(&format!(
        "# Quick\n\n```starlark quick tags=[quick]\nenv.inherit(\"PATH\")\n{QUICK}\n```\n\n# Hold\n\n```starlark \
         hold tags=[hold]\nenv.inherit(\"PATH\")\n{HOLD}\n```\n"
    ))?;
    make_fifo(&project.root.join("fifo"))?;
    let built = project.run(&cache, &["build", "quick"])?;
    assert_eq!(built.status, Some(0), "{built:?}");

    let held = project.start(&cache, &["build", "hold"])?;
    let again = project.run(&cache, &["build", "quick"])?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert_eq!(
        support::final_line(&again.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{again:?}"
    );
    project.release()?;
    let held = finish_child(held)?;
    assert_eq!(held.status, Some(0), "{held:?}");
    cache.assert_settled()
}

/// A task whose first command prints `first` and whose second creates `started`
/// and then waits for `go`, at most 30 seconds.
const FIRST_THEN_WAIT: &str = "run(\"echo\", \"first\")\nrun(\"sh\", \"-c\", \": > started; i=0; while [ ! -e go ] && [ $i -lt 300 ]; do \
     sleep 0.1; i=$((i + 1)); done\", inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")";

/// A build interrupted with Ctrl-C exits with status 130, and the step that
/// finished before the interrupt is cached in the next build.
#[test]
fn an_interrupted_build_keeps_the_steps_that_finished() -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(&one_task("wait", FIRST_THEN_WAIT))?;
    let child = project.start(&cache, &["build", "ci"])?;
    signal(&child, libc::SIGINT)?;
    let interrupted = finish_child(child)?;
    assert_eq!(interrupted.status, Some(130), "{interrupted:?}");
    cache.assert_settled()?;
    let record = cache.record_of("first")?;
    assert_eq!(record.total_runs, 1, "{record:?}");

    fs::write(project.root.join("go"), "")?;
    let next = project.run(&cache, &["build", "ci"])?;
    assert_eq!(next.status, Some(0), "{next:?}");
    let record = cache.record_of("first")?;
    assert_eq!(record.total_runs, 1, "{record:?}");
    assert!(record.total_hits >= 1, "{record:?}");
    cache.assert_settled()
}

/// A build killed with `SIGKILL` after a step finished leaves its clone; the next
/// `kizz` with `next` merges and removes it, and the step is cached in it.
fn a_killed_build_is_recovered_by(next: &[&str]) -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(&one_task("wait", FIRST_THEN_WAIT))?;
    let child = project.start(&cache, &["build", "ci"])?;
    signal(&child, libc::SIGKILL)?;
    let killed = finish_child(child)?;
    assert_eq!(killed.status, None, "{killed:?}");
    let left = cache.clones()?;
    assert_eq!(left.len(), 1, "{left:?}");
    // A finished clone is named by its UUID alone; an unfinished one ends in `.tmp`.
    assert!(!left.iter().any(|name| name.contains('.')), "{left:?}");

    fs::write(project.root.join("go"), "")?;
    let recovered = project.run(&cache, next)?;
    assert_eq!(recovered.status, Some(0), "{recovered:?}");
    assert!(!recovered.stderr.contains(NOT_MERGED), "{recovered:?}");
    let record = cache.record_of("first")?;
    assert_eq!(record.total_runs, 1, "{record:?}");
    assert!(record.total_hits >= 1, "{record:?}");
    cache.assert_settled()
}

/// The next `kizz build` recovers the clone of a killed build.
#[test]
fn a_killed_build_leaves_a_clone_that_the_next_build_recovers() -> TestResult {
    a_killed_build_is_recovered_by(&["build", "ci"])
}

/// The next `kizz run` recovers the clone of a killed build.
#[test]
fn a_killed_build_leaves_a_clone_that_the_next_run_recovers() -> TestResult {
    a_killed_build_is_recovered_by(&["run", "wait"])
}

/// With the merge made to fail, the build's exit status and final line are its
/// own, the notice is on standard error, and the clone stays; the next build
/// recovers it, and its results are then cached.
#[test]
fn a_failed_merge_keeps_the_exit_status_and_the_clone() -> TestResult {
    for (body, status, verdict) in [
        (
            QUICK,
            0,
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        ),
        (
            "run(\"false\", expect = [0])",
            1,
            "build failed: 1 task, 1 failed, 1 ran, 0 cached",
        ),
    ] {
        let cache = Cache::new()?;
        let project = Project::new(&one_task("quick", body))?;
        let mut command = project.command(&cache, &["build", "ci"]);
        command.env(FAIL_MERGE, "1");
        let failed = Project::finish(command)?;
        assert_eq!(failed.status, Some(status), "{failed:?}");
        assert_eq!(support::final_line(&failed.stdout), verdict, "{failed:?}");
        assert!(failed.stderr.contains(NOT_MERGED), "{failed:?}");
        let left = cache.clones()?;
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            failed
                .stderr
                .contains(&format!("{}", cache.path().join(CLONES_DIR).display())),
            "{failed:?}"
        );

        let next = project.run(&cache, &["build", "ci"])?;
        assert_eq!(next.status, Some(status), "{next:?}");
        assert!(!next.stderr.contains(NOT_MERGED), "{next:?}");
        if status == 0 {
            assert_eq!(
                support::final_line(&next.stdout),
                "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
                "{next:?}"
            );
        }
        cache.assert_settled()?;
    }
    Ok(())
}

/// A usage error found after the session started, `--output` for an interactive
/// task, leaves no clone behind.
#[test]
fn a_usage_error_after_the_lock_leaves_no_clone() -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(
        "# Talk\n\n```starlark talk interactive\nenv.inherit(\"PATH\")\nrun(\"touch\", \"ran\", \
         interactive=True)\n```\n",
    )?;
    let refused = project.run(&cache, &["run", "--output=report.txt", "talk"])?;
    assert_eq!(refused.status, Some(2), "{refused:?}");
    assert!(
        refused
            .stderr
            .contains("--output cannot run the interactive task `talk`"),
        "{refused:?}"
    );
    assert!(!project.root.join("ran").exists());
    cache.assert_settled()
}

/// While the test process holds `kizz.lock` with its own details, and, when
/// `clones_too`, `clones.lock` exclusively before it, as a cache command does, a
/// `kizz build` prints at once the waiting notice that names the test process, and
/// succeeds after the test releases both.
fn a_build_says_what_it_waits_for(clones_too: bool) -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(&one_task("quick", QUICK))?;
    let clones_lock = if clones_too {
        Some(ClonesLock::exclusive(
            cache.path(),
            LockOptions::default(),
            |_| {},
        )?)
    } else {
        None
    };
    let details = LockDetails::current();
    let lock = CacheLock::acquire(cache.path(), &details, |_| {})?;

    let mut child = project.command(&cache, &["build", "ci"]).spawn()?;
    let stderr = child.stderr.take().ok_or("no standard error")?;
    let (sender, lines) = mpsc::channel::<String>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let started = Instant::now();
    let waiting = loop {
        let left = DEADLINE.saturating_sub(started.elapsed());
        match lines.recv_timeout(left) {
            Ok(line) if line.contains(WAITING) => break line,
            Ok(_) => {},
            Err(error) => {
                child.kill()?;
                child.wait()?;
                return Err(format!("no waiting notice: {error}").into());
            },
        }
    };
    assert!(
        waiting.contains(&format!("in use by process {} ", std::process::id())),
        "{waiting}"
    );
    assert!(child.try_wait()?.is_none(), "kizz did not wait");

    lock.release()?;
    drop(clones_lock);
    let run = finish_child(child)?;
    let rest: Vec<String> = lines.iter().collect();
    reader
        .join()
        .map_err(|_| "the reader of standard error panicked")?;
    assert_eq!(run.status, Some(0), "{run:?} {rest:?}");
    assert!(
        !rest.iter().any(|line| line.contains(WAITING)),
        "the notice is printed once: {rest:?}"
    );
    cache.assert_settled()
}

/// A build that waits for a cache command, which holds `clones.lock` exclusively
/// and `kizz.lock`, says at once whom it waits for.
#[test]
fn a_build_waiting_for_a_cache_command_says_what_it_waits_for() -> TestResult {
    a_build_says_what_it_waits_for(true)
}

/// A build that waits for the short hold of `kizz.lock` alone says the same.
#[test]
fn a_build_waiting_for_a_short_hold_says_what_it_waits_for() -> TestResult {
    a_build_says_what_it_waits_for(false)
}

/// The variable that turns the cache timings on.
const CACHE_TIMINGS: &str = "KIZZ_CACHE_TIMINGS";

/// The start of every line of the cache timings.
const TIMINGS: &str = "kizz cache timings: ";

/// Run `kizz` with `args` in `project` on `cache`, with `timings` as the value of
/// [`CACHE_TIMINGS`] when given.
fn run_with_timings(
    project: &Project,
    cache: &Cache,
    args: &[&str],
    timings: Option<&str>,
) -> TestResult<Run> {
    let mut command = project.command(cache, args);
    if let Some(value) = timings {
        command.env(CACHE_TIMINGS, value);
    }
    Project::finish(command)
}

/// Require that standard error of `run` holds exactly the two lines of the cache
/// timings, the clone's and then the merge's, in their documented forms.
fn assert_timings(run: &Run) {
    let lines: Vec<&str> = run.stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{run:?}");
    let clone = lines.first().copied().unwrap_or_default();
    let merge = lines.get(1).copied().unwrap_or_default();
    assert!(
        clone.starts_with("kizz cache timings: clone: method "),
        "{run:?}"
    );
    assert!(clone.contains(" files ("), "{clone}");
    assert!(clone.contains(" reflinked, "), "{clone}");
    assert!(clone.contains(" hard-linked, "), "{clone}");
    assert!(clone.ends_with(" ms"), "{clone}");
    assert!(merge.starts_with("kizz cache timings: merge: "), "{run:?}");
    assert!(merge.contains(" journal entries, "), "{merge}");
    assert!(merge.contains(" applied, "), "{merge}");
    assert!(merge.contains(" skipped, "), "{merge}");
    assert!(merge.contains(" dropped, "), "{merge}");
    assert!(merge.contains(" L0 tables, "), "{merge}");
    assert!(merge.contains(" tables in all; compacted: "), "{merge}");
}

/// With `KIZZ_CACHE_TIMINGS=1`, `kizz build` and `kizz run` print the clone's and
/// the merge's line once each on standard error, and the rest of their output is
/// what it is without; unset, or set to another value, they print neither line.
#[test]
fn the_cache_timings_print_one_line_each_only_when_asked() -> TestResult {
    let cache = Cache::new()?;
    let project = Project::new(&one_task("quick", QUICK))?;

    let plain = run_with_timings(&project, &cache, &["build", "ci"], None)?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(plain.stderr, "", "{plain:?}");

    let timed = run_with_timings(&project, &cache, &["build", "ci"], Some("1"))?;
    assert_eq!(timed.status, Some(0), "{timed:?}");
    assert_timings(&timed);
    let off = run_with_timings(&project, &cache, &["build", "ci"], Some("0"))?;
    assert_eq!(off.status, Some(0), "{off:?}");
    assert_eq!(off.stderr, "", "{off:?}");
    assert!(!off.stdout.contains(TIMINGS), "{off:?}");
    assert_eq!(timed.stdout, off.stdout, "only standard error differs");

    let run = run_with_timings(&project, &cache, &["run", "quick"], Some("1"))?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_timings(&run);
    let untimed = run_with_timings(&project, &cache, &["run", "quick"], None)?;
    assert_eq!(untimed.status, Some(0), "{untimed:?}");
    assert_eq!(untimed.stderr, "", "{untimed:?}");
    assert_eq!(run.stdout, untimed.stdout, "only standard error differs");
    cache.assert_settled()
}

/// A loopback TCP listener that never blocks, and its port.
fn tcp_listener() -> TestResult<(TcpListener, u16)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Whether `listener` has a connection waiting, which it accepts.
fn accepted(listener: &TcpListener) -> TestResult<bool> {
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The command of [`Project::command`] for `build ci`, with
/// `KIZZ_TEST_RESOLV_CONF` naming the project's `resolv.conf`, which names the
/// loopback nameserver at port 1, where nothing listens, and with
/// [`CACHE_TIMINGS`] set to `1`.
fn network_build(
    project: &Project,
    cache: &Cache,
) -> TestResult<Command> {
    let file = project.root.join("resolv.conf");
    fs::write(&file, "nameserver 127.0.0.1\n")?;
    let mut command = project.command(cache, &["build", "ci"]);
    command
        .env("KIZZ_TEST_RESOLV_CONF", format!("1:{}", file.display()))
        .env(CACHE_TIMINGS, "1");
    Ok(command)
}

/// Whether a build `run` failed only because the tracer could not inspect the
/// socket and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, which then skips the test
/// with a notice, as the tests of `network.rs` do.
fn skipped_uninspectable(run: &Run) -> TestResult<bool> {
    let skip =
        std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
    if skip && run.status != Some(0) && run.stdout.contains("socket not inspected") {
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

/// Require that standard error of `run` holds the merge's line of the cache
/// timings, so the run merged its clone.
fn assert_merged(run: &Run) {
    assert!(
        run.stderr
            .lines()
            .any(|line| line.starts_with("kizz cache timings: merge: ")),
        "{run:?}"
    );
}

/// Require that `run` failed with status 1 and a denial of a TCP connect to
/// `127.0.0.1:<port>` under the rules `rules`, as the report shows them.
fn assert_denied_connect(
    run: &Run,
    port: u16,
    rules: &str,
) {
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout.contains(&format!(
            "network call denied: connect to TCP 127.0.0.1:{port}"
        )) && run
            .stdout
            .contains(&format!("the step's network rules: network={rules}")),
        "{run:?}"
    );
}

/// Cache clones and the network policy together: while a build on one cache holds
/// a step that its list allowed to connect to a loopback listener, a build of
/// another project on the same cache, whose step connects to a port its list does
/// not name, is denied without waiting: status 1, the denial reported, the next
/// task never runs, and that listener gets nothing. Both builds merge their clones,
/// and the held one then succeeds. On the same cache, the first project is fully
/// cached and connects nowhere, and the second runs the denied step again, since
/// no record was stored for it, and is denied again.
#[test]
fn a_denied_build_beside_a_running_allowed_build_on_one_cache() -> TestResult {
    let cache = Cache::new()?;
    let (allowed, allowed_port) = tcp_listener()?;
    let (refused, refused_port) = tcp_listener()?;
    let rules = format!("[\"TCP:127.0.0.1:{allowed_port}\"]");
    let holder = Project::new(&one_task(
        "hold",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{allowed_port}; : > started; \
             cat fifo\", network = {rules}, expect = [0], inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")"
        ),
    ))?;
    make_fifo(&holder.root.join("fifo"))?;
    let denied = Project::new(&format!(
        "{}\n{}",
        one_task(
            "connect",
            &format!(
                "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{refused_port}\", network = \
                 {rules}, expect = [0], inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")"
            )
        ),
        one_task(
            "marker",
            "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")"
        )
    ))?;

    let held = network_build(&holder, &cache)?.spawn()?;
    // The allowed step connects before it creates `started`; a build that fails
    // before never creates it, and its output then says why.
    if let Err(error) = support::wait_for_file(&holder.root.join("started")) {
        let run = finish_child(held)?;
        if skipped_uninspectable(&run)? {
            return Ok(());
        }
        return Err(format!("the held build did not start its step ({error}): {run:?}").into());
    }
    assert!(accepted(&allowed)?, "the allowed step did not connect");

    let other = Project::finish(network_build(&denied, &cache)?)?;
    if skipped_uninspectable(&other)? {
        holder.release()?;
        finish_child(held)?;
        return Ok(());
    }
    assert_denied_connect(&other, refused_port, &rules);
    assert!(!other.stderr.contains(WAITING), "{other:?}");
    assert_merged(&other);
    assert!(!accepted(&refused)?, "the denied step connected: {other:?}");
    assert!(!denied.root.join("marker.txt").exists(), "{other:?}");
    assert_eq!(cache.clones()?.len(), 1, "the held build's clone is live");

    holder.release()?;
    let held = finish_child(held)?;
    assert_eq!(held.status, Some(0), "{held:?}");
    assert!(!held.stderr.contains(WAITING), "{held:?}");
    assert_merged(&held);
    cache.assert_settled()?;
    let refused_command = format!("/dev/tcp/127.0.0.1/{refused_port}");
    assert!(
        cache.step_records()?.iter().all(|record| {
            !record
                .spec
                .argv
                .iter()
                .any(|arg| arg.contains(&refused_command))
        }),
        "a record of the denied step was stored"
    );

    // A cache hit runs nothing, so it neither connects nor blocks on the FIFO; a
    // miss would block, and the deadline would fail the test.
    let again = Project::finish(network_build(&holder, &cache)?)?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert_eq!(
        support::final_line(&again.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{again:?}"
    );
    assert!(!accepted(&allowed)?, "the cache hit connected: {again:?}");

    let again = Project::finish(network_build(&denied, &cache)?)?;
    assert_denied_connect(&again, refused_port, &rules);
    assert_merged(&again);
    assert!(!accepted(&refused)?, "the denied step connected: {again:?}");
    assert!(!denied.root.join("marker.txt").exists(), "{again:?}");
    cache.assert_settled()
}

/// A `bash` command, as Starlark source in double quotes, that sends one A query
/// for `name` over UDP to `127.0.0.1:53` with `printf`, then runs `then`.
fn lookup_command(
    name: &str,
    then: &str,
) -> String {
    let mut query: Vec<u8> = vec![0x12, 0x34, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        query.push(u8::try_from(label.len()).unwrap_or(0));
        query.extend(label.as_bytes());
    }
    query.extend([0, 0, 1, 0, 1]);
    let mut bytes = String::new();
    for byte in query {
        write!(bytes, "\\\\x{byte:02x}").unwrap_or_default();
    }
    format!(
        "run(\"bash\", \"-c\", \"printf '{bytes}' > /dev/udp/127.0.0.1/53; {then}\", expect = [0], inline_shell_reason = \"clones test: the shell script is the step under test or the simplest stand-in for one\")"
    )
}

/// Cache clones and the names looked up together: while a build on one cache
/// holds a step that looked `held.kizz.test` up, a build of another project on
/// the same cache whose step looks `quick.kizz.test` up finishes; both merge,
/// and `kizz why` of each project shows its own name, refused under
/// `network=False`.
#[test]
fn parallel_builds_merge_records_that_hold_names() -> TestResult {
    let cache = Cache::new()?;
    let holder = Project::new(&one_task(
        "hold",
        &lookup_command("held.kizz.test", ": > started; cat fifo"),
    ))?;
    make_fifo(&holder.root.join("fifo"))?;
    let quick = Project::new(&one_task(
        "quick",
        &lookup_command("quick.kizz.test", "true"),
    ))?;

    let held = network_build(&holder, &cache)?.spawn()?;
    if let Err(error) = support::wait_for_file(&holder.root.join("started")) {
        let run = finish_child(held)?;
        if skipped_uninspectable(&run)? {
            return Ok(());
        }
        return Err(format!("the held build did not start its step ({error}): {run:?}").into());
    }
    let other = Project::finish(network_build(&quick, &cache)?)?;
    if skipped_uninspectable(&other)? {
        holder.release()?;
        finish_child(held)?;
        return Ok(());
    }
    assert_eq!(other.status, Some(0), "{other:?}");
    assert_merged(&other);
    holder.release()?;
    let held = finish_child(held)?;
    assert_eq!(held.status, Some(0), "{held:?}");
    assert_merged(&held);
    cache.assert_settled()?;

    for (project, name, other_name) in [
        (&holder, "held.kizz.test", "quick.kizz.test"),
        (&quick, "quick.kizz.test", "held.kizz.test"),
    ] {
        let why = project.run(&cache, &["why"])?;
        assert_eq!(why.status, Some(0), "{why:?}");
        assert!(
            why.stdout.contains(&format!(
                "    names looked up:\n      {name}: refused, network=False\n"
            )),
            "{why:?}"
        );
        assert!(!why.stdout.contains(other_name), "{why:?}");
    }
    cache.assert_settled()
}
