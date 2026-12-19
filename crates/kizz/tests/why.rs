// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Golden tests of `kizz why`, which run the built binary on a cache that the tests
//! populate in a temporary directory.
//!
//! Each test writes a project into one temporary directory and fills a cache in
//! another by running builds with the engine of `kizz_core` and a fake tracer, which
//! reports the accesses that a step's arguments name. Every run of the binary gets
//! an explicit environment that holds only `KIZZ_CACHE_DIR`, set to that cache.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, lock and print"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::OsString,
    fs,
    io::{self, BufRead as _, BufReader},
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Command, Stdio},
};

use kizz_core::{
    Engine, NetworkPolicy, ProgramHash, ProgramParts, SocketsPolicy, StepExecutor as _, StepSpec,
    TaskIdentity, WorkerPool, progress,
};
use kizz_store::{
    CacheLock, FetchDecision, FetchExplanation, FetchKind, LockDetails, Stamp, StepPosition,
    StepRecord, Store, TaskId, time_text,
};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, Cancellation, CaptureMode, CapturedOutput, Disk, EchoSink,
    FileSystem, FirstReads, Kernel, MachineState, Memory, OutputStream, ProcessTree, ResourceLimit,
    RunRequest, RunResult, Termination, TraceError, Tracer,
};
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every golden run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// What the step of the fixture's task reads, checks, and ignores.
const STEP: [&str; 5] = [
    "tool",
    "read:in.txt",
    "kernel:/proc/cpuinfo",
    "probe:/sys/kernel",
    "read:scratch.tmp",
];

/// The report of the fixture's first build.
const FIRST_REPORT: &str = "The most recent build ran 1 task under `.`.

kizz.md:3 (Build) [ci]
  step 1: `tool read:in.txt kernel:/proc/cpuinfo probe:/sys/kernel read:scratch.tmp`
    exit: 0
    ran 1 time, last at TIME taking TIME, TIME in total, TIME on average
    ran because:
      never run: there is no record for this step
    untracked /proc and /sys accesses:
      `/proc/cpuinfo`: read
      `/sys/kernel`: probe
    connections: none
    names looked up: none
    ignored accesses: 1
    stdout: 0 lines, stderr: 0 lines
";

/// Every part of the fixed machine state, as `kizz why --verbose` shows it for a
/// step that names none.
const MACHINE: &str = "    machine kernel: kernel release 6.12.0, kernel version #1 SMP
    machine limits: soft limit of nofile 1024, hard limit of nofile unlimited
    machine affinity: CPUs 0-3
    machine memory: total memory 8000 bytes, available memory 4000 bytes
    machine filesystem: file system type 0xef53, mount flags 0x1020
    machine disk: file system size 100000 bytes, free space 40000 bytes
";

/// A tracer failure from `error`.
fn tracer_failure(error: &dyn Error) -> TraceError {
    TraceError::Tracer {
        message: error.to_string(),
        source: None,
    }
}

/// A tracer that runs nothing and reports, for each argument `read:PATH`,
/// `kernel:PATH`, or `probe:PATH`, a read, a read, or a check of the path, relative
/// to the working directory, noting the metadata of each file read as its first
/// read, as the Linux tracer does; for `lines:N`, the lines `line 1` to `line N` on
/// standard output, for `err:TEXT` the line `TEXT` on standard error, after
/// standard output when the capture is merged, for `exit:N` the exit code `N` and
/// for `signal:N` death by signal `N`. Its machine query answers with a fixed state.
struct FakeTracer;

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        let mut accesses = Accesses::new();
        let mut first_reads = FirstReads::new();
        first_reads.note_at(&request.program, &accesses);
        accesses.record(request.program.clone(), AccessKind::Exec);
        let mut termination = Termination::Exited(0);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for arg in request.args.iter().skip(1) {
            let arg = arg.to_str().unwrap_or_default();
            let Some((op, path)) = arg.split_once(':') else {
                continue;
            };
            let number = || path.parse::<i32>().map_err(|error| tracer_failure(&error));
            let kind = match op {
                "read" | "kernel" => AccessKind::Read,
                "probe" => AccessKind::Probe,
                "lines" => {
                    for line in 1..=number()? {
                        stdout.extend_from_slice(format!("line {line}\n").as_bytes());
                    }
                    continue;
                },
                "err" => {
                    stderr.extend_from_slice(format!("{path}\n").as_bytes());
                    continue;
                },
                "exit" => {
                    termination = Termination::Exited(number()?);
                    continue;
                },
                "signal" => {
                    termination = Termination::Signaled(number()?);
                    continue;
                },
                _ => continue,
            };
            let path = AbsolutePath::new(request.cwd.as_path().join(path))
                .map_err(|error| tracer_failure(&error))?;
            if kind == AccessKind::Read {
                first_reads.note_at(&path, &accesses);
            }
            accesses.record(path, kind);
        }
        let output = match request.capture {
            CaptureMode::Split => CapturedOutput::Split { stdout, stderr },
            CaptureMode::Merged => {
                stdout.append(&mut stderr);
                CapturedOutput::Merged { output: stdout }
            },
        };
        Ok(RunResult {
            termination,
            output,
            tree: request
                .tree
                .then(|| ProcessTree::of_request(request, &accesses, Some(termination))),
            accesses,
            incomplete: None,
            first_reads,
            unknown_system_calls: BTreeSet::new(),
            connections: BTreeSet::new(),
            denial: None,
            refusals: BTreeSet::new(),
        })
    }

    /// These tests read no extended attributes, so there are none.
    fn extended_attributes(
        &self,
        _path: &std::path::Path,
        _follow: bool,
    ) -> std::io::Result<kizz_trace::ExtendedAttributes> {
        Ok(kizz_trace::ExtendedAttributes::new())
    }

    /// The same state with every part, whatever the working directory.
    fn machine_state(
        &self,
        _cwd: &std::path::Path,
    ) -> MachineState {
        MachineState {
            kernel: Some(Kernel {
                release: "6.12.0".to_owned(),
                version: "#1 SMP".to_owned(),
            }),
            limits: Some(vec![ResourceLimit {
                resource: "nofile".to_owned(),
                soft: Some(1_024),
                hard: None,
            }]),
            affinity: Some(vec![0, 1, 2, 3]),
            memory: Some(Memory {
                total: 8_000,
                available: 4_000,
            }),
            filesystem: Some(FileSystem {
                kind: 0xEF53,
                flags: 0x1020,
            }),
            disk: Some(Disk {
                size: 100_000,
                free: 40_000,
            }),
        }
    }
}

/// Echoes nothing.
struct NoEcho;

impl EchoSink for NoEcho {
    fn echo(
        &self,
        _stream: OutputStream,
        _bytes: &[u8],
    ) -> io::Result<()> {
        Ok(())
    }
}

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

/// A project with one task and a cache, each in a temporary directory.
struct Fixture {
    /// The project directory.
    project: TempDir,
    /// The project directory, with every symbolic link resolved, as the binary sees
    /// its working directory.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

impl Fixture {
    /// A new fixture: `kizz.md`, `in.txt`, an executable `bin/tool`, and an empty
    /// directory `sub`.
    fn new() -> TestResult<Self> {
        let project = tempfile::tempdir()?;
        let root = project.path().canonicalize()?;
        let fixture = Self {
            project,
            root,
            cache: tempfile::tempdir()?,
        };
        fixture.write(
            "kizz.md",
            "# Build\n\n```starlark task-1 tags=[ci]\nrun(\"tool\")\n```\n",
        )?;
        fixture.write("in.txt", "one")?;
        fixture.write("bin/tool", "#!/bin/sh\n")?;
        fs::set_permissions(
            fixture.root.join("bin/tool"),
            fs::Permissions::from_mode(0o755),
        )?;
        fs::create_dir_all(fixture.root.join("sub"))?;
        Ok(fixture)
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

    /// The step of the task, with the environment variables `env` besides `PATH`.
    fn step(
        &self,
        env: &[(&str, &str)],
    ) -> TestResult<StepSpec> {
        let mut variables: BTreeMap<String, String> = env
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        variables.insert(
            "PATH".to_owned(),
            self.root.join("bin").to_string_lossy().into_owned(),
        );
        Ok(StepSpec {
            argv: STEP.iter().map(|&arg| arg.to_owned()).collect(),
            stdin: kizz_core::StepStdin::None,
            env: variables,
            cwd: AbsolutePath::new(&self.root)?,
            capture: CaptureMode::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            network: NetworkPolicy::Deny,
            sockets: SocketsPolicy::Deny,
            ignore: vec!["*.tmp".to_owned()],
            track: Vec::new(),
            timestamps: false,
            machine: Vec::new(),
            expect: None,
            inline_shell_reason: None,
        })
    }

    /// Run one build of the task, whose step has the environment variables `env`
    /// besides `PATH`, on the fixture's cache.
    fn build(
        &self,
        env: &[(&str, &str)],
    ) -> TestResult {
        self.build_tasks(&[("Build", &[self.step(env)?])])
    }

    /// Run the given tasks together so their records share one build.
    fn build_tasks(
        &self,
        tasks: &[(&str, &[StepSpec])],
    ) -> TestResult {
        let tasks: Vec<_> = tasks
            .iter()
            .map(|&(heading, commands)| (heading, commands, Vec::new()))
            .collect();
        self.build_fetching(&tasks)
    }

    /// Run the given tasks together so their records share one build, each with
    /// its commands and the fetches its record keeps.
    fn build_fetching(
        &self,
        tasks: &[(&str, &[StepSpec], Vec<FetchExplanation>)],
    ) -> TestResult {
        self.build_in("kizz.md", tasks)
    }

    /// Run the given tasks of the `kizz.md` at `file`, relative to the project,
    /// together so their records share one build, each with its commands and the
    /// fetches its record keeps. The task with index `i` opens on line `7 i + 3`.
    fn build_in(
        &self,
        file: &str,
        tasks: &[(&str, &[StepSpec], Vec<FetchExplanation>)],
    ) -> TestResult {
        let store = Store::open(self.cache.path())?;
        let engine = Engine::new(
            &FakeTracer,
            &store,
            &NoEcho,
            Cancellation::new(),
            None,
            &WorkerPool::new()?,
        );
        for (index, (heading, commands, fetches)) in tasks.iter().enumerate() {
            let index = u32::try_from(index)?;
            let steps = engine.task_for(TaskIdentity {
                id: TaskId {
                    file: self.root.join(file),
                    index,
                },
                line: index.saturating_mul(7).saturating_add(3),
                name: Some((*heading).to_owned()),
                heading: Some((*heading).to_owned()),
                targets: vec!["ci".to_owned()],
                program: ProgramHash::from_bytes([7; 32]),
                parts: ProgramParts::default(),
                dir: AbsolutePath::new(&self.root)?,
            });
            for command in *commands {
                // The outcome does not matter here: the reports show what the step
                // records hold, whatever the step's result.
                let _outcome: Result<_, _> = steps.execute(command);
            }
            steps.finish_with_fetches(true, fetches.clone())?;
        }
        drop(engine);
        store.close()?;
        Ok(())
    }

    /// The command that runs `kizz` with `args` in the project directory, with the
    /// fixture's cache and no other environment.
    fn command(
        &self,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .current_dir(self.project.path());
        command
    }

    /// Run `kizz --color never --no-banner` with `global` options, then `why` with
    /// `args`, in the project directory.
    fn why(
        &self,
        global: &[&str],
        args: &[&str],
    ) -> TestResult<Run> {
        self.why_in("", global, args)
    }

    /// Run `kizz --color never --no-banner` with `global` options, then `why` with
    /// `args`, in the directory `dir` of the project; standard output has the times
    /// of each step's metadata line replaced ([`support::untimed_why`]).
    fn why_in(
        &self,
        dir: &str,
        global: &[&str],
        args: &[&str],
    ) -> TestResult<Run> {
        let run = self.why_timed(dir, global, args)?;
        Ok(Run {
            stdout: support::untimed_why(&run.stdout),
            ..run
        })
    }

    /// Run `kizz --color never --no-banner` with `global` options, then `why` with
    /// `args`, in the directory `dir` of the project, with every time as it is.
    fn why_timed(
        &self,
        dir: &str,
        global: &[&str],
        args: &[&str],
    ) -> TestResult<Run> {
        let mut all = PLAIN.to_vec();
        all.extend_from_slice(global);
        all.push("why");
        all.extend_from_slice(args);
        let output = self
            .command(&all)
            .current_dir(self.root.join(dir))
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// `kizz why` after builds shows the step metadata that the canonical database
/// holds: after a run and a cache hit, one hit with the time of the hit, one run
/// with the time it ended and its duration, and its cumulative and average time,
/// each as the step record holds it.
#[test]
fn why_shows_the_step_metadata_of_the_canonical_database() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.build(&[])?;
    fixture.build(&[])?;
    let run = fixture.why_timed("", &[], &[])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let store = Store::open(fixture.cache.path())?;
    let txn = store.read()?;
    let task = TaskId {
        file: fixture.root.join("kizz.md"),
        index: 0,
    };
    let positions = txn.scan::<StepPosition>(&task.key_prefix())?;
    let key = &positions.first().ok_or("no step position")?.1.step;
    let record = txn.get::<StepRecord>(key)?.ok_or("no step record")?;
    drop(txn);
    store.close()?;
    assert_eq!((record.total_runs, record.total_hits), (1, 1), "{record:?}");
    let hit = record.last_hit.ok_or("no hit")?;
    let stamp = |stamp: Stamp| {
        time_text(i64::try_from(stamp.millis().saturating_mul(1_000_000)).unwrap_or(i64::MAX))
    };
    let average = record.cumulative_run_time.saturating_mul(1_000_000);
    let line = format!(
        "    cached; 1 hit, last restored at {}; ran 1 time, last at {} taking {}, {} in total, \
         {} on average\n",
        stamp(hit),
        stamp(record.run_finished),
        progress::time(record.duration_nanos),
        progress::time(average),
        progress::time(average)
    );
    assert!(run.stdout.contains(&line), "{line}{run:?}");
    assert_eq!(
        support::untimed_why(&run.stdout),
        FIRST_REPORT.replace(
            "    ran 1 time, last at TIME taking TIME, TIME in total, TIME on average\n    ran \
             because:\n      never run: there is no record for this step\n",
            "    cached; 1 hit, last restored at TIME; ran 1 time, last at TIME taking TIME, TIME \
             in total, TIME on average\n    cached: no recorded input changed\n"
        ),
        "{run:?}"
    );
    Ok(())
}

/// `kizz why` prints the reasons of the most recent build with each step's untracked
/// `/proc` and `/sys` accesses and its ignored count, for the current directory by
/// default and for a path given.
#[test]
fn why_prints_the_reasons_untracked_accesses_and_ignored_counts() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.build(&[])?;
    let run = fixture.why(&[], &[])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, FIRST_REPORT, "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");

    let file = fixture.why(&[], &["kizz.md"])?;
    assert_eq!(file.status, Some(0), "{file:?}");
    assert_eq!(
        file.stdout,
        FIRST_REPORT.replace("under `.`", "under `kizz.md`"),
        "{file:?}"
    );

    let sub = fixture.why(&[], &["sub"])?;
    assert_eq!(sub.status, Some(0), "{sub:?}");
    assert_eq!(
        sub.stdout, "No build has recorded a task under `sub`.\n",
        "{sub:?}"
    );

    // The lock file is gone afterwards: the command took the lock and released it.
    assert!(!fixture.cache.path().join("kizz.lock").exists());
    Ok(())
}

/// The filter selects whole tasks in the most recent build, including a task
/// with both a command that ran and a command that was cached.
#[test]
fn why_filters_tasks_by_cache_status() -> TestResult {
    let fixture = Fixture::new()?;
    let reads_input = fixture.step(&[])?;
    let cached = StepSpec {
        argv: vec!["tool".to_owned(), "constant".to_owned()],
        ..reads_input.clone()
    };
    let cached_only = StepSpec {
        argv: vec!["tool".to_owned(), "other".to_owned()],
        ..cached.clone()
    };
    let tasks: [(&str, &[StepSpec]); 3] = [
        ("Mixed", &[reads_input, cached]),
        ("Cached task", &[cached_only]),
        ("Empty task", &[]),
    ];
    fixture.build_tasks(&tasks)?;
    let no_matches = fixture.why(&[], &["--cached=true"])?;
    assert_eq!(no_matches.status, Some(0), "{no_matches:?}");
    assert_eq!(
        no_matches.stdout,
        "No tasks matched the filter in the most recent build under `.`.\n"
    );

    fixture.write("in.txt", "changed")?;
    fixture.build_tasks(&tasks)?;

    for (args, mixed, cached, empty) in [
        (&[][..], true, true, true),
        (&["--cached=false"][..], true, false, false),
        (&["--cached=true", "kizz.md"][..], false, true, false),
    ] {
        let run = fixture.why(&[], args)?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(run.stdout.contains("(Mixed)"), mixed, "{run:?}");
        assert_eq!(run.stdout.contains("(Cached task)"), cached, "{run:?}");
        assert_eq!(run.stdout.contains("(Empty task)"), empty, "{run:?}");
        if mixed {
            assert!(run.stdout.contains("step 2: `tool constant`"), "{run:?}");
            assert!(run.stdout.contains("ran because:"), "{run:?}");
        }
    }
    Ok(())
}

/// `kizz why` names the environment variables that changed and shows their values
/// only with `--verbose`, which also shows every part of the machine state that the
/// step started with, one line for each.
#[test]
fn why_shows_environment_values_only_with_verbose() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.build(&[("TOKEN", "secret-one")])?;
    fixture.build(&[("TOKEN", "secret-two")])?;
    let expected = |change: &str, machine: &str, output: &str| {
        format!(
            "The most recent build ran 1 task under `.`.

kizz.md:3 (Build) [ci]
  step 1: `tool read:in.txt kernel:/proc/cpuinfo probe:/sys/kernel read:scratch.tmp`
    exit: 0
    ran 1 time, last at TIME taking TIME, TIME in total, TIME on average
    ran because:
      the environment changed:
        {change}
    untracked /proc and /sys accesses:
      `/proc/cpuinfo`: read
      `/sys/kernel`: probe
    connections: none
    names looked up: none
{machine}    ignored accesses: 1
{output}"
        )
    };

    let plain = fixture.why(&[], &[])?;
    assert_eq!(plain.status, Some(0), "{plain:?}");
    assert_eq!(
        plain.stdout,
        expected(
            "changed TOKEN",
            "",
            "    stdout: 0 lines, stderr: 0 lines\n"
        ),
        "{plain:?}"
    );
    assert!(!plain.stdout.contains("secret"), "{plain:?}");

    for verbose in ["-v", "--verbose"] {
        let shown = fixture.why(&[verbose], &[])?;
        assert_eq!(shown.status, Some(0), "{shown:?}");
        assert_eq!(
            shown.stdout,
            expected(
                "changed TOKEN from `secret-one` to `secret-two`",
                MACHINE,
                "    stdout: none\n    stderr: none\n"
            ),
            "{shown:?}"
        );
    }
    Ok(())
}

/// `kizz why` reads the cache under the cache lock: while another process holds it,
/// it waits, says what it is waiting for, and prints the report once the lock is
/// released.
#[test]
fn why_waits_for_the_cache_lock() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.build(&[])?;
    let holder = LockDetails {
        command_line: vec!["kizz".to_owned(), "build".to_owned(), "ci".to_owned()],
        ..LockDetails::current()
    };
    let lock = CacheLock::acquire(fixture.cache.path(), &holder, |_| {})?;

    let mut args: Vec<OsString> = PLAIN.iter().map(OsString::from).collect();
    args.push("why".into());
    let mut child = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(&args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", fixture.cache.path())
        .current_dir(fixture.project.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().ok_or("no standard error")?;
    let mut lines = BufReader::new(stderr).lines();
    let waiting = lines.next().ok_or("kizz why ended without waiting")??;
    assert!(
        waiting.starts_with("waiting for the kizz cache, which is in use by process "),
        "{waiting}"
    );
    assert!(waiting.ends_with(": kizz build ci"), "{waiting}");

    lock.release()?;
    let output = child.wait_with_output()?;
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    assert_eq!(output.status.code(), Some(0), "{rest:?}");
    assert_eq!(
        support::untimed_why(&String::from_utf8_lossy(&output.stdout)),
        FIRST_REPORT
    );
    assert_eq!(rest, Vec::<String>::new());
    Ok(())
}

/// A fetch of `https://h/a.txt` that wrote one file, changed from revision `v1` to
/// `v2`.
fn changed_fetch() -> FetchExplanation {
    FetchExplanation {
        url: "https://h/a.txt".to_owned(),
        kind: FetchKind::File,
        decision: FetchDecision::Changed,
        old_revision: Some("v1".to_owned()),
        new_revision: Some("v2".to_owned()),
        stale: false,
        written: 1,
        removed: 0,
        adopted: 0,
    }
}

/// `kizz why` prints a task's fetches after its steps, shows a task that only
/// fetches and has no commands, and the `--cached` filters still select tasks by
/// their commands: a task without commands matches neither filter.
#[test]
fn why_shows_fetches_and_a_task_that_only_fetches() -> TestResult {
    let fixture = Fixture::new()?;
    let reads_input = fixture.step(&[])?;
    let tasks: [(&str, &[StepSpec], Vec<FetchExplanation>); 2] = [
        ("Runs", &[reads_input], vec![changed_fetch()]),
        ("Only fetches", &[], vec![changed_fetch()]),
    ];
    fixture.build_fetching(&tasks)?;

    let run = fixture.why(&[], &[])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let fetch = "  fetch 1: file `https://h/a.txt`
    checked upstream: changed
    revision: `v1` before, `v2` now
    files: 1 written, 0 removed, 0 adopted
";
    assert_eq!(
        run.stdout,
        format!(
            "The most recent build ran 2 tasks under `.`.

kizz.md:3 (Runs) [ci]
  step 1: `tool read:in.txt kernel:/proc/cpuinfo probe:/sys/kernel read:scratch.tmp`
    exit: 0
    ran 1 time, last at TIME taking TIME, TIME in total, TIME on average
    ran because:
      never run: there is no record for this step
    untracked /proc and /sys accesses:
      `/proc/cpuinfo`: read
      `/sys/kernel`: probe
    connections: none
    names looked up: none
    ignored accesses: 1
    stdout: 0 lines, stderr: 0 lines
{fetch}
kizz.md:10 (Only fetches) [ci]
  no commands ran
{fetch}"
        ),
        "{run:?}"
    );

    for (args, runs) in [
        (&["--cached=false"][..], true),
        (&["--cached=true"][..], false),
    ] {
        let run = fixture.why(&[], args)?;
        assert_eq!(run.status, Some(0), "{run:?}");
        assert_eq!(run.stdout.contains("(Runs)"), runs, "{run:?}");
        assert!(!run.stdout.contains("(Only fetches)"), "{run:?}");
    }
    Ok(())
}

/// The fixture's step, with the arguments `args` after `tool` and the capture
/// `capture`.
fn command_step(
    fixture: &Fixture,
    arguments: &[&str],
    capture: CaptureMode,
) -> TestResult<StepSpec> {
    let mut words = vec!["tool".to_owned()];
    words.extend(arguments.iter().map(|&arg| arg.to_owned()));
    Ok(StepSpec {
        argv: words,
        capture,
        ..fixture.step(&[])?
    })
}

/// The lines `line 1` to `line 60`, each indented as `kizz why` shows output.
fn sixty_lines() -> String {
    let mut lines = String::new();
    for line in 1..=60 {
        lines.push_str("      line ");
        lines.push_str(&line.to_string());
        lines.push('\n');
    }
    lines
}

/// The report of one task with one step that never ran before and had no
/// accesses to show: the task `label`, the command `command`, how it ended
/// `exit`, the lines `extra` before the output, and the output lines `output`.
fn task_report(
    label: &str,
    command: &str,
    exit: &str,
    extra: &str,
    output: &str,
) -> String {
    format!(
        "{label} [ci]
  step 1: `{command}`
    {exit}
    ran 1 time, last at TIME taking TIME, TIME in total, TIME on average
    ran because:
      never run: there is no record for this step
    untracked /proc and /sys accesses: none
    connections: none
    names looked up: none
{extra}    ignored accesses: 0
{output}"
    )
}

/// `kizz why kizz.md:10` shows only the task whose block opens on line 10, with
/// how its step ended and the whole output of its command, every one of its 60
/// lines in order; `kizz why` shows both tasks with line counts and no output
/// line, and `--verbose` shows every step's whole output. `--cached` filters a
/// selected task as it filters any task.
#[test]
fn why_selects_a_task_by_file_and_line_and_shows_its_output() -> TestResult {
    let fixture = Fixture::new()?;
    let first = command_step(&fixture, &["lines:60", "first"], CaptureMode::Merged)?;
    let second = command_step(&fixture, &["lines:60"], CaptureMode::Merged)?;
    fixture.build_tasks(&[("First", &[first]), ("Second", &[second])])?;
    let whole = format!("    output:\n{}", sixty_lines());
    let second_whole = task_report(
        "kizz.md:10 (Second)",
        "tool lines:60",
        "exit: 0",
        "",
        &whole,
    );

    let selected = fixture.why(&[], &["kizz.md:10"])?;
    assert_eq!(selected.status, Some(0), "{selected:?}");
    assert_eq!(
        selected.stdout,
        format!("The most recent build ran 1 task under `kizz.md:10`.\n\n{second_whole}"),
        "{selected:?}"
    );
    assert_eq!(selected.stderr, "", "{selected:?}");

    let all = fixture.why(&[], &[])?;
    assert_eq!(all.status, Some(0), "{all:?}");
    let counted = "    output: 60 lines\n";
    assert_eq!(
        all.stdout,
        format!(
            "The most recent build ran 2 tasks under `.`.\n\n{}\n{}",
            task_report(
                "kizz.md:3 (First)",
                "tool lines:60 first",
                "exit: 0",
                "",
                counted
            ),
            task_report(
                "kizz.md:10 (Second)",
                "tool lines:60",
                "exit: 0",
                "",
                counted
            )
        ),
        "{all:?}"
    );

    let verbose = fixture.why(&["--verbose"], &[])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(
        verbose.stdout,
        format!(
            "The most recent build ran 2 tasks under `.`.\n\n{}\n{}",
            task_report(
                "kizz.md:3 (First)",
                "tool lines:60 first",
                "exit: 0",
                MACHINE,
                &whole
            ),
            task_report(
                "kizz.md:10 (Second)",
                "tool lines:60",
                "exit: 0",
                MACHINE,
                &whole
            )
        ),
        "{verbose:?}"
    );

    let ran = fixture.why(&[], &["--cached=false", "kizz.md:10"])?;
    assert_eq!(ran.status, Some(0), "{ran:?}");
    assert_eq!(ran.stdout, selected.stdout, "{ran:?}");
    let cached = fixture.why(&[], &["--cached=true", "kizz.md:10"])?;
    assert_eq!(cached.status, Some(0), "{cached:?}");
    assert_eq!(
        cached.stdout, "No tasks matched the filter in the most recent build under `kizz.md:10`.\n",
        "{cached:?}"
    );
    Ok(())
}

/// Split capture shows standard output and standard error under their own
/// headings, a failing command shows its non-zero exit code, and a command killed
/// by a signal shows the signal.
#[test]
fn why_shows_split_output_exit_codes_and_signals() -> TestResult {
    let fixture = Fixture::new()?;
    let fails = command_step(
        &fixture,
        &["lines:2", "err:oops", "exit:3"],
        CaptureMode::Split,
    )?;
    let killed = command_step(&fixture, &["signal:9"], CaptureMode::Split)?;
    fixture.build_tasks(&[("Fails", &[fails]), ("Killed", &[killed])])?;

    let failing = fixture.why(&[], &["kizz.md:3"])?;
    assert_eq!(failing.status, Some(0), "{failing:?}");
    assert_eq!(
        failing.stdout,
        format!(
            "The most recent build ran 1 task under `kizz.md:3`.\n\n{}",
            task_report(
                "kizz.md:3 (Fails)",
                "tool lines:2 err:oops exit:3",
                "exit: 3",
                "",
                "    stdout:\n      line 1\n      line 2\n    stderr:\n      oops\n"
            )
        ),
        "{failing:?}"
    );

    let signaled = fixture.why(&[], &["kizz.md:10"])?;
    assert_eq!(signaled.status, Some(0), "{signaled:?}");
    assert_eq!(
        signaled.stdout,
        format!(
            "The most recent build ran 1 task under `kizz.md:10`.\n\n{}",
            task_report(
                "kizz.md:10 (Killed)",
                "tool signal:9",
                "signal: SIGKILL",
                "",
                "    stdout: none\n    stderr: none\n"
            )
        ),
        "{signaled:?}"
    );

    let all = fixture.why(&[], &[])?;
    assert_eq!(all.status, Some(0), "{all:?}");
    assert!(
        all.stdout.contains(
            "    exit: 3\n    ran 1 time, last at TIME taking TIME, TIME in total, TIME on \
             average\n    ran because:\n      never run: there is no record for this step\n"
        ),
        "{all:?}"
    );
    assert!(
        all.stdout
            .contains("    ignored accesses: 0\n    stdout: 2 lines, stderr: 1 line\n"),
        "{all:?}"
    );
    assert!(all.stdout.contains("    signal: SIGKILL\n"), "{all:?}");
    Ok(())
}

/// A line on which no recorded task of the file opens is an error with status 2
/// that lists the lines on which its recorded tasks open, and so is a line that is
/// not a number; neither prints anything on standard output.
#[test]
fn why_refuses_a_line_on_which_no_task_opens() -> TestResult {
    let fixture = Fixture::new()?;
    let first = command_step(&fixture, &["first"], CaptureMode::Split)?;
    let second = command_step(&fixture, &["second"], CaptureMode::Split)?;
    fixture.build_tasks(&[("First", &[first]), ("Second", &[second])])?;

    let missing = fixture.why(&[], &["kizz.md:11"])?;
    assert_eq!(missing.status, Some(2), "{missing:?}");
    assert_eq!(missing.stdout, "", "{missing:?}");
    assert_eq!(
        missing.stderr,
        "error: no recorded task of `kizz.md` opens on line 11; its recorded tasks open on \
         lines 3 and 10\n",
        "{missing:?}"
    );

    let malformed = fixture.why(&[], &["kizz.md:x"])?;
    assert_eq!(malformed.status, Some(2), "{malformed:?}");
    assert_eq!(malformed.stdout, "", "{malformed:?}");
    assert_eq!(
        malformed.stderr,
        "error: `kizz.md:x` is neither an existing path nor `<kizz.md>:<line>` with a line \
         number\n",
        "{malformed:?}"
    );
    assert!(!fixture.cache.path().join("kizz.lock").exists());
    Ok(())
}

/// `kizz why sub/kizz.md:3` from the project and `kizz why kizz.md:3` from `sub`
/// select the same task, the one of `sub/kizz.md`, with paths shown relative to
/// where each runs.
#[test]
fn why_selects_the_same_task_from_any_directory() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "sub/kizz.md",
        "# Sub\n\n```starlark task-2 tags=[ci]\nrun(\"tool\")\n```\n",
    )?;
    let top = command_step(&fixture, &["top"], CaptureMode::Merged)?;
    let nested = command_step(&fixture, &["lines:1", "nested"], CaptureMode::Merged)?;
    fixture.build_tasks(&[("Top", &[top])])?;
    fixture.build_in("sub/kizz.md", &[("Nested", &[nested], Vec::new())])?;
    let report = |path: &str| {
        format!(
            "The most recent build ran 1 task under `{path}:3`.\n\n{}",
            task_report(
                &format!("{path}:3 (Nested)"),
                "tool lines:1 nested",
                "exit: 0",
                "",
                "    output:\n      line 1\n"
            )
        )
    };

    let from_project = fixture.why(&[], &["sub/kizz.md:3"])?;
    assert_eq!(from_project.status, Some(0), "{from_project:?}");
    assert_eq!(
        from_project.stdout,
        report("sub/kizz.md"),
        "{from_project:?}"
    );

    let from_sub = fixture.why_in("sub", &[], &["kizz.md:3"])?;
    assert_eq!(from_sub.status, Some(0), "{from_sub:?}");
    assert_eq!(from_sub.stdout, report("kizz.md"), "{from_sub:?}");
    Ok(())
}

/// `kizz why <name>` selects the task in `./kizz.md` first, or disambiguates
/// multiple subdirectory tasks as `<subdir1>/<name> <subdir2>/<name>`.
#[test]
fn why_by_task_name_and_subdir_disambiguation() -> TestResult {
    let fixture = Fixture::new()?;
    let step_a = command_step(&fixture, &["lines:1", "a"], CaptureMode::Merged)?;
    let step_b = command_step(&fixture, &["lines:1", "b"], CaptureMode::Merged)?;
    let step_top = command_step(&fixture, &["lines:1", "top"], CaptureMode::Merged)?;
    fixture.build_tasks(&[("Top", &[step_top])])?;
    fixture.build_in("subdir1/kizz.md", &[("dup", &[step_a], Vec::new())])?;
    fixture.build_in("subdir2/kizz.md", &[("dup", &[step_b], Vec::new())])?;

    // Root task by name (case-insensitive)
    let top = fixture.why(&[], &["top"])?;
    assert_eq!(top.status, Some(0), "{top:?}");
    assert!(top.stdout.contains("tool lines:1 top"), "{top:?}");

    // Ambiguous subdirectory task lists subdir1/dup subdir2/dup
    let ambiguous = fixture.why(&[], &["dup"])?;
    assert_eq!(ambiguous.status, Some(2), "{ambiguous:?}");
    assert!(
        ambiguous.stderr.contains("subdir1/dup subdir2/dup"),
        "{ambiguous:?}"
    );

    // Explicit subdir1/dup selects the first one cleanly
    let one = fixture.why(&[], &["subdir1/dup"])?;
    assert_eq!(one.status, Some(0), "{one:?}");
    assert!(one.stdout.contains("tool lines:1 a"), "{one:?}");
    Ok(())
}

/// The fixture's step with the arguments `args` after `tool` and the
/// `inline_shell_reason` `reason`.
fn reasoned_step(
    fixture: &Fixture,
    arguments: &[&str],
    reason: Option<&str>,
) -> TestResult<StepSpec> {
    Ok(StepSpec {
        inline_shell_reason: reason.map(str::to_owned),
        ..command_step(fixture, arguments, CaptureMode::Split)?
    })
}

/// `kizz why` shows the `inline_shell_reason` of a step under its command, and
/// `kizz why --inline-shell-reasons` lists exactly the steps with reasons, with
/// file, line, task name, step number, command and reason, sorted by file and
/// line; with a target it lists that task only, and with no reason anywhere it
/// says so and exits with status 0.
#[test]
fn why_shows_and_lists_the_inline_shell_reasons() -> TestResult {
    let fixture = Fixture::new()?;
    let build_reason = "the build step needs a shell pipeline";
    let lint_reason = "the lint step needs a shell loop here";
    let build = [
        reasoned_step(&fixture, &["lines:1"], None)?,
        reasoned_step(&fixture, &["lines:2"], Some(build_reason))?,
    ];
    let lint = [reasoned_step(&fixture, &["lines:3"], Some(lint_reason))?];
    let test = [reasoned_step(&fixture, &["lines:4"], None)?];
    fixture.build_tasks(&[
        ("Build", &build[..]),
        ("Lint", &lint[..]),
        ("Test", &test[..]),
    ])?;

    let shown = fixture.why(&[], &["kizz.md:3"])?;
    assert_eq!(shown.status, Some(0), "{shown:?}");
    assert!(
        shown.stdout.contains(&format!(
            "  step 2: `tool lines:2`\n    inline shell reason: {build_reason}\n    exit: 0\n"
        )),
        "{shown:?}"
    );
    assert_eq!(
        shown.stdout.matches("inline shell reason").count(),
        1,
        "{shown:?}"
    );

    let listed = fixture.why(&[], &["--inline-shell-reasons"])?;
    assert_eq!(listed.status, Some(0), "{listed:?}");
    assert_eq!(
        listed.stdout,
        format!(
            "In the most recent build under `.`, 2 steps gave an inline shell reason.\n\nkizz.md:3 \
             (Build), task `Build`, step 2: `tool lines:2`\n  reason: {build_reason}\nkizz.md:10 \
             (Lint), task `Lint`, step 1: `tool lines:3`\n  reason: {lint_reason}\n"
        )
    );
    assert_eq!(listed.stderr, "", "{listed:?}");

    let one = fixture.why(&[], &["--inline-shell-reasons", "lint"])?;
    assert_eq!(one.status, Some(0), "{one:?}");
    assert_eq!(
        one.stdout,
        format!(
            "In the most recent build under `kizz.md:10`, 1 step gave an inline shell \
             reason.\n\nkizz.md:10 (Lint), task `Lint`, step 1: `tool lines:3`\n  reason: \
             {lint_reason}\n"
        )
    );

    let none = fixture.why(&[], &["--inline-shell-reasons", "kizz.md:17"])?;
    assert_eq!(none.status, Some(0), "{none:?}");
    assert_eq!(
        none.stdout,
        "No step of the most recent build under `kizz.md:17` gave an inline shell reason.\n"
    );

    let empty = Fixture::new()?;
    empty.build(&[])?;
    let nothing = empty.why(&[], &["--inline-shell-reasons"])?;
    assert_eq!(nothing.status, Some(0), "{nothing:?}");
    assert_eq!(
        nothing.stdout,
        "No step of the most recent build under `.` gave an inline shell reason.\n"
    );
    Ok(())
}
