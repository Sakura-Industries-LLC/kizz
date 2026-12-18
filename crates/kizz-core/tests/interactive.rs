// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of interactive tasks in the runtime and the engine, with a fake tracer
//! that needs no terminal ("Interactive commands", "Interactive tasks"):
//! `run(..., interactive=True)` and its errors, every command of an interactive
//! task untraced and never cached, the terminal kept only by a marked command, the
//! empty result of a marked command, and the terminal check, which a test answers
//! through [`TerminalCheck`] instead of kizz's real standard input.
//!
//! Each test writes a `kizz.md` into a temporary project directory and opens the
//! store in a temporary cache directory. Every task inherits `PATH` from the caller
//! environment, which holds the project's `bin` directory with an executable
//! `tool`. The fake tracer keeps every request, traced or untraced, and reads the
//! command's arguments: `out:TEXT` writes `TEXT` and a line break to standard
//! output, unless the request keeps the terminal, and `exit:N` makes the command
//! exit with status `N`. No test reads the standard input of the test process.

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
    fmt::Write as _,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use kizz_core::{
    Engine, NetworkPolicy, NoEvents, NoTerminal, PrintSink, ProgramHash, RunReport, SocketsPolicy,
    StepExecutor as _, StepSpec, TaskFailure, TaskInfo, TerminalCheck, WorkerPool, build, load,
    run, select_by_name,
};
use kizz_store::{
    Explanation, Reason, RecordedOutput, RunReason, StepKey, StepRecord, Store, Verdict,
};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, Cancellation, CaptureMode, CapturedOutput, EchoSink,
    ExtendedAttributes, FirstReads, IncompleteReason, MachineState, OutputStream, RunRequest,
    RunResult, Termination, TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The first line of every task's body, so its commands find `tool`.
const INHERIT_PATH: &str = "env.inherit(\"PATH\")";

/// The reason that the test's terminal check gives when it fails.
const NO_TERMINAL: &str = "kizz's standard input is not a terminal (test)";

/// One request that the fake tracer received.
#[derive(Debug, Clone)]
struct Seen {
    /// Whether it came through the untraced runner.
    untraced: bool,
    /// The request.
    request: RunRequest,
}

impl Seen {
    /// The command of the request, its arguments joined with spaces.
    fn command(&self) -> String {
        self.request
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A tracer that runs nothing, follows the module documentation's arguments, and
/// keeps every request it received.
#[derive(Default)]
struct FakeTracer {
    /// Every request so far.
    seen: Mutex<Vec<Seen>>,
}

impl FakeTracer {
    /// Every request so far, which the tracer then forgets.
    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Keep `request` and give the result that its arguments ask for.
    fn answer(
        &self,
        request: &RunRequest,
        untraced: bool,
    ) -> RunResult {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                untraced,
                request: request.clone(),
            });
        let mut stdout = Vec::new();
        let mut termination = Termination::Exited(0);
        for arg in request.args.iter().skip(1) {
            let arg = arg.to_string_lossy();
            let (op, rest) = arg.split_once(':').unwrap_or((arg.as_ref(), ""));
            match op {
                "out" if !request.terminal => {
                    stdout.extend_from_slice(format!("{rest}\n").as_bytes());
                },
                "exit" => termination = Termination::Exited(rest.parse().unwrap_or(1)),
                _ => {},
            }
        }
        let output = match request.capture {
            CaptureMode::Split => {
                CapturedOutput::Split {
                    stdout,
                    stderr: Vec::new(),
                }
            },
            CaptureMode::Merged => CapturedOutput::Merged { output: stdout },
        };
        let mut accesses = Accesses::new();
        if !untraced {
            accesses.record(request.program.clone(), AccessKind::Exec);
        }
        RunResult {
            termination,
            output,
            tree: None,
            accesses,
            incomplete: untraced.then(|| {
                IncompleteReason::Other {
                    detail: "dependency tracing explicitly disabled with untraced=True".to_owned(),
                }
            }),
            first_reads: FirstReads::new(),
            unknown_system_calls: BTreeSet::new(),
            connections: BTreeSet::new(),
            denial: None,
            refusals: BTreeSet::new(),
        }
    }
}

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Ok(self.answer(request, false))
    }

    fn run_untraced(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Ok(self.answer(request, true))
    }

    /// The tests read no extended attributes, so there are none.
    fn extended_attributes(
        &self,
        _path: &Path,
        _follow: bool,
    ) -> io::Result<ExtendedAttributes> {
        Ok(ExtendedAttributes::new())
    }

    /// The tests compare no machine state that changes.
    fn machine_state(
        &self,
        _cwd: &Path,
    ) -> MachineState {
        MachineState::default()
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

/// Keeps the lines that task programs print.
#[derive(Default)]
struct Printed {
    /// The lines, in order.
    lines: Mutex<Vec<String>>,
}

impl Printed {
    /// Every line so far, which the sink then forgets.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.lines.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl PrintSink for Printed {
    fn print_line(
        &self,
        line: &str,
    ) {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line.to_owned());
    }
}

/// The test's answer to the terminal check, which counts the questions.
struct Answer {
    /// Whether the check passes.
    terminal: bool,
    /// How many times the engine asked.
    asked: AtomicUsize,
}

impl Answer {
    /// An answer that passes when `terminal` is set, and otherwise fails with
    /// [`NO_TERMINAL`].
    const fn new(terminal: bool) -> Self {
        Self {
            terminal,
            asked: AtomicUsize::new(0),
        }
    }

    /// How many times the engine asked so far, which the answer then forgets.
    fn take(&self) -> usize {
        self.asked.swap(0, Ordering::SeqCst)
    }
}

impl TerminalCheck for Answer {
    fn check(&self) -> Result<(), NoTerminal> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.terminal {
            Ok(())
        } else {
            Err(NoTerminal {
                reason: NO_TERMINAL.to_owned(),
            })
        }
    }
}

/// What a run does beyond the defaults.
#[derive(Debug, Clone, Copy, Default)]
struct Options {
    /// Whether the terminal check fails.
    no_terminal: bool,
    /// `--fail-unchecked`.
    fail_unchecked: bool,
    /// `--no-cache`.
    no_cache: bool,
}

/// A project and a cache, each in a temporary directory, with an executable `tool`
/// in the project's `bin` directory.
struct Fixture {
    /// The project directory.
    project: TempDir,
    /// The cache directory.
    cache: TempDir,
    /// The tracer of every run.
    tracer: FakeTracer,
    /// The lines that every run printed.
    printed: Printed,
}

impl Fixture {
    /// A new fixture whose `kizz.md` has one task for each info string and body of
    /// `tasks`, each under a heading of its own; each body follows
    /// `env.inherit("PATH")`.
    fn new(tasks: &[(&str, &str)]) -> TestResult<Self> {
        let fixture = Self {
            project: tempfile::tempdir()?,
            cache: tempfile::tempdir()?,
            tracer: FakeTracer::default(),
            printed: Printed::default(),
        };
        fs::create_dir_all(fixture.path("bin"))?;
        fs::write(fixture.path("bin/tool"), "#!/bin/sh\n")?;
        fs::set_permissions(fixture.path("bin/tool"), fs::Permissions::from_mode(0o755))?;
        let mut markdown = String::new();
        for (index, (info, body)) in tasks.iter().enumerate() {
            write!(
                markdown,
                "# Task {index}\n\n```starlark {info}\n{INHERIT_PATH}\n{body}\n```\n\n"
            )?;
        }
        fs::write(fixture.path("kizz.md"), markdown)?;
        Ok(fixture)
    }

    /// The absolute path of `relative` in the project.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        self.project.path().join(relative)
    }

    /// The caller environment: `PATH` holds the project's `bin` directory.
    fn caller(&self) -> BTreeMap<String, String> {
        [(
            "PATH".to_owned(),
            self.path("bin").to_string_lossy().into_owned(),
        )]
        .into()
    }

    /// Run the task named `name` once, as `kizz run` does, with `options`, and
    /// return the report and how many times the engine asked the terminal check.
    fn run(
        &self,
        name: &str,
        options: Options,
    ) -> TestResult<(RunReport, usize)> {
        let pool = WorkerPool::new()?;
        let project = load(self.project.path(), &pool)?;
        let task = TaskInfo::for_run(select_by_name(&project.tasks, name)?, Vec::new())?;
        let store = Store::open(self.cache.path())?;
        let answer = Answer::new(!options.no_terminal);
        let engine = Engine::new(
            &self.tracer,
            &store,
            &NoEcho,
            Cancellation::new(),
            None,
            &pool,
        )
        .with_command_name("kizz run")
        .with_echo_every_step(true)
        .with_no_cache(options.no_cache)
        .with_fail_unchecked(options.fail_unchecked)
        .with_terminal_check(&answer);
        let report = run(
            &engine,
            &task,
            &self.caller(),
            &self.printed,
            &kizz_core::NoStepEvents,
        )?;
        drop(engine);
        store.close()?;
        Ok((report, answer.take()))
    }

    /// Every step record in the cache, by step key.
    fn records(&self) -> TestResult<Vec<(StepKey, StepRecord)>> {
        let store = Store::open(self.cache.path())?;
        let records = store.read()?.scan::<StepRecord>(&[])?;
        store.close()?;
        Ok(records)
    }
}

/// The verdicts of the steps of `report`, in order.
fn verdicts(report: &RunReport) -> Vec<Verdict> {
    report
        .result
        .decisions
        .iter()
        .map(|decision| decision.verdict.clone())
        .collect()
}

/// The verdict of a command of an interactive task.
fn interactive() -> Verdict {
    Verdict::Ran(Explanation {
        reasons: vec![Reason::Interactive],
        repeated: Vec::new(),
    })
}

/// The message of the failure of `report`.
fn failure(report: &RunReport) -> TestResult<String> {
    match &report.result.result {
        Err(failure) => Ok(failure.to_string()),
        Ok(()) => Err(format!("the task did not fail: {report:?}").into()),
    }
}

/// `run(..., interactive=True)` in a task that is not marked `interactive=true`
/// fails the task under `kizz run` and in a build, names the call with its file
/// and line, and says that the task is not marked; nothing runs, the tracer sees no
/// request, and the terminal check is never asked.
#[test]
fn the_mark_in_a_task_not_marked_interactive_fails_the_task() -> TestResult {
    let fixture = Fixture::new(&[
        (
            "plain runnable",
            "run(\"tool\", \"out:x\", interactive = True)",
        ),
        (
            "build tags=[ci]",
            "run(\"tool\", \"out:y\", interactive = True)",
        ),
    ])?;
    let (report, asked) = fixture.run("plain", Options::default())?;
    let message = failure(&report)?;
    assert!(
        message.contains(
            "run(): interactive=True is allowed only in a task marked `interactive=true`, and \
             the task `plain` is not marked `interactive=true`"
        ),
        "{message}"
    );
    assert!(message.contains("kizz.md"), "{message}");
    assert_eq!(report.result.decisions, Vec::new());
    assert_eq!(asked, 0);

    let pool = WorkerPool::new()?;
    let project = load(fixture.project.path(), &pool)?;
    let tasks: Vec<TaskInfo> = project
        .tasks
        .iter()
        .filter(|task| !task.targets.is_empty())
        .map(|task| TaskInfo::new(task, &["ci".to_owned()]))
        .collect::<Result<_, _>>()?;
    let store = Store::open(fixture.cache.path())?;
    let answer = Answer::new(true);
    let engine = Engine::new(
        &fixture.tracer,
        &store,
        &NoEcho,
        Cancellation::new(),
        None,
        &pool,
    )
    .with_terminal_check(&answer);
    let built = build(
        &engine,
        &tasks,
        &[],
        None,
        &fixture.caller(),
        &fixture.printed,
        &NoEvents,
    )?;
    drop(engine);
    store.close()?;
    let failed = built
        .passes
        .iter()
        .flat_map(|pass| &pass.tasks)
        .find_map(|task| task.result.as_ref().err())
        .ok_or("the build did not fail")?
        .to_string();
    assert!(
        failed.contains("the task `build` is not marked `interactive=true`"),
        "{failed}"
    );
    assert_eq!(answer.take(), 0);
    assert_eq!(fixture.tracer.take().len(), 0);
    assert_eq!(fixture.records()?.len(), 0);
    Ok(())
}

/// `interactive=True` together with `stdin` fails the task with a message that
/// names both parameters, and nothing runs; `untraced=True` with or without the
/// mark is no error in an interactive task.
#[test]
fn stdin_with_the_mark_fails_and_untraced_is_no_error() -> TestResult {
    let fixture = Fixture::new(&[
        (
            "both interactive",
            "run(\"tool\", \"out:x\", interactive = True, stdin = \"y\")",
        ),
        (
            "untraced interactive",
            "a = run(\"tool\", \"out:a\", interactive = True, untraced = True)\nb = \
             run(\"tool\", \"out:b\", untraced = True)\nprint(a.stdout == \"\", b.stdout.strip())",
        ),
    ])?;
    let (report, _) = fixture.run("both", Options::default())?;
    let message = failure(&report)?;
    assert!(
        message.contains("run(): interactive=True and stdin cannot be used together"),
        "{message}"
    );
    assert_eq!(fixture.tracer.take().len(), 0);
    assert_eq!(fixture.records()?.len(), 0);

    let (report, _) = fixture.run("untraced", Options::default())?;
    assert!(report.succeeded(), "{report:?}");
    assert_eq!(verdicts(&report), [interactive(), interactive()]);
    let seen = fixture.tracer.take();
    assert_eq!(
        seen.iter()
            .map(|seen| (seen.untraced, seen.request.terminal))
            .collect::<Vec<_>>(),
        [(true, true), (true, false)]
    );
    assert_eq!(fixture.printed.take(), ["untraced: True b"]);
    Ok(())
}

/// In an interactive task with a terminal, every command reaches only the untraced
/// runner, on every run, with the reason `Interactive` and `cached` false: the
/// marked one keeps the terminal, with no `stdin` and no echo, and returns empty
/// output, while the unmarked ones keep `/dev/null` or their `stdin` text and return
/// their captured output both times. The terminal check is asked once per run.
/// Each command leaves a record with `untraced` set and no observed access, the
/// flag and empty output for the marked one, and the captured output for the
/// others.
#[test]
fn every_command_of_an_interactive_task_is_untraced_and_runs_every_time() -> TestResult {
    let fixture = Fixture::new(&[(
        "shell interactive",
        "a = run(\"tool\", \"out:before\", stdin = \"text\")\nb = run(\"tool\", \"out:typed\", \
         interactive = True)\nc = run(\"tool\", \"out:after\")\nprint(a.stdout.strip(), \
         a.cached, b.stdout == \"\", b.stderr == \"\", b.rc, b.cached, c.stdout.strip(), c.cached)",
    )])?;
    for round in 0..2 {
        let (report, asked) = fixture.run("shell", Options::default())?;
        assert!(report.succeeded(), "{report:?}");
        assert_eq!(asked, 1, "round {round}");
        assert_eq!(
            verdicts(&report),
            [interactive(), interactive(), interactive()],
            "round {round}"
        );
        assert_eq!(report.command_counts(), (3, 0), "round {round}");
        assert_eq!(fixture.printed.take(), [
            "shell: before False True True 0 False after False"
        ]);
        let seen = fixture.tracer.take();
        assert_eq!(
            seen.iter().map(Seen::command).collect::<Vec<_>>(),
            ["tool out:before", "tool out:typed", "tool out:after"],
            "round {round}"
        );
        assert!(seen.iter().all(|seen| seen.untraced), "{seen:?}");
        let [before, typed, after] = seen.as_slice() else {
            return Err(format!("unexpected requests {seen:?}").into());
        };
        assert!(!before.request.terminal);
        assert_eq!(before.request.stdin.bytes(), Some(b"text".as_slice()));
        assert!(typed.request.terminal);
        assert_eq!(typed.request.stdin, kizz_trace::Stdin::Null);
        assert!(!typed.request.echo);
        assert!(!after.request.terminal);
        assert_eq!(after.request.stdin, kizz_trace::Stdin::Null);
        assert!(after.request.echo);
    }
    let mut records: Vec<StepRecord> = fixture
        .records()?
        .into_iter()
        .map(|(_, record)| record)
        .collect();
    records.sort_by_key(|record| record.spec.argv.join(" "));
    assert_eq!(records.len(), 3, "{records:?}");
    for record in &records {
        assert!(record.spec.untraced, "{record:?}");
        assert_eq!(record.observations, Vec::new(), "{record:?}");
        assert_eq!(record.reason, RunReason::Interactive, "{record:?}");
    }
    let outputs: Vec<(String, bool, RecordedOutput)> = records
        .iter()
        .map(|record| {
            (
                record.spec.argv.join(" "),
                record.spec.interactive,
                record.output.clone(),
            )
        })
        .collect();
    let split = |stdout: &str| {
        RecordedOutput::Split {
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    };
    assert_eq!(outputs, [
        ("tool out:after".to_owned(), false, split("after\n")),
        ("tool out:before".to_owned(), false, split("before\n")),
        ("tool out:typed".to_owned(), true, split("")),
    ]);
    Ok(())
}

/// Two identical unmarked commands of one interactive task both run, and the second
/// does not reuse the first; `--no-cache` changes nothing.
#[test]
fn identical_commands_of_an_interactive_task_both_run() -> TestResult {
    let fixture = Fixture::new(&[(
        "twice interactive",
        "run(\"tool\", \"out:same\")\nrun(\"tool\", \"out:same\")",
    )])?;
    for no_cache in [false, true] {
        let (report, _) = fixture.run("twice", Options {
            no_cache,
            ..Options::default()
        })?;
        assert_eq!(verdicts(&report), [interactive(), interactive()]);
        assert_eq!(fixture.tracer.take().len(), 2, "{no_cache}");
    }
    Ok(())
}

/// A marked command with `capture="merged"` returns `output` as the empty string.
#[test]
fn a_marked_command_with_merged_capture_has_empty_output() -> TestResult {
    let fixture = Fixture::new(&[(
        "merged interactive",
        "r = run(\"tool\", \"out:x\", interactive = True, capture = \"merged\")\nprint(r.output == \"\", \
         r.cached)",
    )])?;
    let (report, _) = fixture.run("merged", Options::default())?;
    assert!(report.succeeded(), "{report:?}");
    assert_eq!(fixture.printed.take(), ["merged: True False"]);
    Ok(())
}

/// `expect` works for a marked command: an exit code outside the list fails the
/// task with the existing error. Without `expect`, a non-zero exit that the program
/// never checks is unchecked, and `--fail-unchecked` fails the task.
#[test]
fn expect_and_unchecked_exits_work_for_a_marked_command() -> TestResult {
    let fixture = Fixture::new(&[
        (
            "expect interactive",
            "run(\"tool\", \"exit:3\", interactive = True, expect = [0])",
        ),
        (
            "unchecked interactive",
            "run(\"tool\", \"exit:3\", interactive = True)",
        ),
    ])?;
    let (report, _) = fixture.run("expect", Options::default())?;
    let message = failure(&report)?;
    assert!(
        message.contains("command `tool exit:3`: exit code 3, which `expect` does not accept"),
        "{message}"
    );

    let (report, _) = fixture.run("unchecked", Options::default())?;
    assert!(report.succeeded(), "{report:?}");
    assert_eq!(report.unchecked().len(), 1, "{report:?}");

    let (report, _) = fixture.run("unchecked", Options {
        fail_unchecked: true,
        ..Options::default()
    })?;
    assert!(
        matches!(report.result.result, Err(TaskFailure::Unchecked { .. })),
        "{report:?}"
    );
    Ok(())
}

/// Every other parameter of `run()` together with `interactive=True` is no error,
/// and the command keeps the terminal.
#[test]
fn every_other_parameter_works_with_the_mark() -> TestResult {
    let fixture = Fixture::new(&[(
        "all interactive",
        "r = run(\"tool\", \"out:x\", interactive = True, stream = True, always = True, untraced \
         = True, env = {\"A\": \"1\"}, cwd = \"bin\", network = True, ignore = [\"tmp/**\"], \
         track = [\"/proc/cpuinfo\"], timestamps = True, machine = [\"kernel\"], expect = [0])\n\
         print(r.rc, r.cached)",
    )])?;
    let (report, _) = fixture.run("all", Options::default())?;
    assert!(report.succeeded(), "{report:?}");
    assert_eq!(fixture.printed.take(), ["all: 0 False"]);
    let seen = fixture.tracer.take();
    let [only] = seen.as_slice() else {
        return Err(format!("unexpected requests {seen:?}").into());
    };
    assert!(only.untraced && only.request.terminal, "{only:?}");
    assert_eq!(only.request.cwd, AbsolutePath::new(fixture.path("bin"))?);
    Ok(())
}

/// Without a terminal, by the test's answer, an interactive task fails before any
/// of its program runs, whether or not it has an interactive command: the tracer
/// sees no request, a `fail()` placed first is never reached, no step record is
/// stored, and the message names the task, says that it is interactive and needs
/// a terminal, and gives the answer's reason. The check is asked once.
#[test]
fn without_a_terminal_an_interactive_task_fails_before_its_program() -> TestResult {
    let fixture = Fixture::new(&[
        (
            "shell interactive",
            "print(\"started\")\nrun(\"tool\", \"out:before\")\nrun(\"tool\", \"out:typed\", \
             interactive = True)",
        ),
        ("first interactive", "fail(\"the program ran\")"),
        ("quiet interactive", "run(\"tool\", \"out:plain\")"),
    ])?;
    let no_terminal = Options {
        no_terminal: true,
        ..Options::default()
    };
    for name in ["shell", "first", "quiet"] {
        let (report, asked) = fixture.run(name, no_terminal)?;
        assert_eq!(asked, 1, "{name}");
        let message = failure(&report)?;
        assert_eq!(
            message,
            format!("the task `{name}` is interactive and needs a terminal, but {NO_TERMINAL}")
        );
        assert_eq!(report.result.decisions, Vec::new(), "{name}");
        assert_eq!(fixture.tracer.take().len(), 0, "{name}");
        assert_eq!(fixture.printed.take(), Vec::<String>::new(), "{name}");
    }
    assert_eq!(fixture.records()?.len(), 0);
    Ok(())
}

/// The terminal check is never asked for a task that is not marked interactive.
#[test]
fn the_terminal_check_is_not_asked_for_other_tasks() -> TestResult {
    let fixture = Fixture::new(&[("plain runnable", "run(\"tool\", \"out:x\")")])?;
    let (report, asked) = fixture.run("plain", Options {
        no_terminal: true,
        ..Options::default()
    })?;
    assert!(report.succeeded(), "{report:?}");
    assert_eq!(asked, 0);
    let seen = fixture.tracer.take();
    assert!(seen.iter().all(|seen| !seen.untraced), "{seen:?}");
    Ok(())
}

/// The same command line with and without `interactive=True` gives two different
/// keys: in one run both are the first occurrence of their identity.
#[test]
fn the_mark_changes_the_step_key() -> TestResult {
    let fixture = Fixture::new(&[(
        "keys interactive",
        "run(\"tool\", \"out:x\")\nrun(\"tool\", \"out:x\", interactive = True)",
    )])?;
    fixture.run("keys", Options::default())?;
    let records = fixture.records()?;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(
        records
            .iter()
            .all(|(_, record)| record.spec.occurrence == 0),
        "{records:?}"
    );
    Ok(())
}

/// The engine's own guard: a step marked interactive that reaches a step executor
/// that does not run an interactive task, as every build's, is refused with an
/// error and never run.
#[test]
fn the_engine_refuses_an_interactive_step_outside_an_interactive_task() -> TestResult {
    let fixture = Fixture::new(&[])?;
    let pool = WorkerPool::new()?;
    let store = Store::open(fixture.cache.path())?;
    let engine = Engine::new(
        &fixture.tracer,
        &store,
        &NoEcho,
        Cancellation::new(),
        None,
        &pool,
    );
    let dir = AbsolutePath::new(fixture.project.path())?;
    let steps = engine.task(ProgramHash::from_bytes([7; 32]), dir.clone());
    let step = StepSpec {
        argv: vec!["tool".to_owned()],
        stdin: kizz_core::StepStdin::None,
        env: fixture.caller(),
        cwd: dir,
        capture: CaptureMode::Split,
        stream: false,
        always: false,
        untraced: true,
        interactive: true,
        network: NetworkPolicy::Deny,
        sockets: SocketsPolicy::Deny,
        ignore: Vec::new(),
        track: Vec::new(),
        timestamps: false,
        machine: Vec::new(),
        expect: None,
        inline_shell_reason: None,
    };
    let error = steps
        .execute(&step)
        .err()
        .ok_or("the interactive step ran")?;
    assert!(
        error
            .to_string()
            .contains("an interactive command runs only under `kizz run`"),
        "{error}"
    );
    drop(steps);
    drop(engine);
    store.close()?;
    assert_eq!(fixture.tracer.take().len(), 0);
    assert_eq!(fixture.records()?.len(), 0);
    Ok(())
}
