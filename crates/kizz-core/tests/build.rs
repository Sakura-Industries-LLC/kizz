// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of builds in passes: the default and learned order, failed tasks that run
//! again once a path they looked for appears, failures from the cache, the pass
//! limit, `always` commands, tasks marked `cache=never`, named tasks without
//! targets, task options that change no step key, interruption, task programs
//! whose `fs.write` changes a file, which is work in its pass and makes the task the
//! file's last writer, and writes to a device, which are no output.
//!
//! Each test writes `kizz.md` files into a temporary project directory and opens
//! the store in a temporary cache directory. A build loads the project, selects the
//! tasks of target `ci`, and runs them with one [`Engine`] through [`build`]. Every
//! task inherits `PATH` from the caller environment, which holds the project's
//! `bin` directory with an executable `tool`, except the task of a `run()` without
//! `PATH`, which inherits nothing. The fake tracer performs the file operations
//! that a command's arguments name on real files and reports them:
//!
//! * `read:PATH` reads a file, which may be missing;
//! * `need:PATH` reads a file and exits with status 1 when it is missing;
//! * `write:PATH=TEXT` writes `TEXT` to a file;
//! * `bump:PATH` reads a file and writes it back with one more `+`;
//! * `exe:PATH` writes an executable program;
//! * `list:PATH` lists a directory;
//! * `interrupt` requests cancellation, as Ctrl-C does, and a signal kills the command;
//! * `tracer-fail` makes the run fail with a tracer failure, `TRACER_FAILED`;
//! * `connect` connects to `127.0.0.1:9`: as the Linux tracer does, a request with
//!   [`NetworkAccess::Deny`], or until the tracer checks allow-lists with
//!   [`NetworkAccess::Allow`], gets the denial of the call and a command killed by
//!   `SIGKILL`, and one with [`NetworkAccess::AllowAll`] records the connection;
//! * `connect-interrupted` does the same after it requests cancellation, as an interrupt
//!   at the same moment would, and `connect-if:PATH` does the same as `connect` only when
//!   the file exists;
//! * `unix` connects to the Unix socket `/run/fake.sock`: as the Linux tracer does, it is
//!   recorded when the request's [`kizz_trace::SocketAccess`] allows it, and otherwise
//!   refused softly, with no connection;
//!
//! and any other argument does nothing. Relative paths are relative to the
//! command's working directory, the task directory. As the Linux tracer does, the
//! fake notes the metadata of each file that a command reads or runs before it
//! writes it, at the moment of the read, and the file's state before the first
//! write of it, so a `bump` rewrites what the command read with other content: the
//! result is cached, and the next check of the step runs it again.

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
    num::NonZeroUsize,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use kizz_core::{
    BuildEvents, BuildOutcome, BuildReport, ChangingInput, Engine, INTERRUPTED, NoPathError, Pass,
    PrintSink, Render, StepDecision, StepError, StepOutcome, TargetExpr, TaskFailure, TaskInfo,
    TaskResult, UncheckedStep, Unsettled, WhyReport, WorkerPool, build, load, task_id, why,
};
use kizz_store::{
    AccessBits, BuildId, Change, Explanation, LastWriter, LearnedOrder, MachineChange, Reason,
    RunReason, StepRecord, Store, TaskId, TaskLabel, TaskRecord, Verdict, Writer,
};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, BeforeWrite, Cancellation, CapturedOutput, Connection,
    DenialReason, EchoSink, FirstReads, MachineState, Memory, NetworkAccess, NetworkDenial,
    OutputStream, ProcessTree, RefusalKind, RunRequest, RunResult, SoftRefusal, Termination,
    TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A tracer failure from `error`.
fn tracer_failure(error: &dyn Error) -> TraceError {
    TraceError::Tracer {
        message: error.to_string(),
        source: None,
    }
}

/// The message of the tracer failure of a run with the argument `tracer-fail`.
const TRACER_FAILED: &str = "the fake tracer failed";

/// What a run of `request` does to real files and reports, as the module
/// documentation describes; `cancel` is the build's cancellation flag.
#[allow(
    clippy::too_many_lines,
    reason = "test code: one arm for each operation of the module documentation"
)]
fn script(
    request: &RunRequest,
    cancel: &Cancellation,
) -> Result<RunResult, TraceError> {
    let cwd = request.cwd.as_path();
    let mut accesses = Accesses::new();
    let mut first_reads = FirstReads::new();
    first_reads.note_at(&request.program, &accesses);
    accesses.record(request.program.clone(), AccessKind::Exec);
    let mut termination = Termination::Exited(0);
    let mut connections = BTreeSet::new();
    let mut denial = None;
    let mut refusals = BTreeSet::new();
    // `before` is the state of the path before a write, read before the write.
    let mut record =
        |path: PathBuf, kind: AccessKind, before: Option<BeforeWrite>| -> Result<(), TraceError> {
            let path = AbsolutePath::new(path).map_err(|error| tracer_failure(&error))?;
            if matches!(kind, AccessKind::Read | AccessKind::Exec) {
                first_reads.note_at(&path, &accesses);
            }
            if let Some(before) = before {
                first_reads.note_before_write(&path, before);
            }
            accesses.record(path, kind);
            Ok(())
        };
    for arg in request.args.iter().skip(1) {
        let arg = arg.to_str().unwrap_or_default();
        let (op, rest) = arg.split_once(':').unwrap_or((arg, ""));
        let (path, text) = rest.split_once('=').unwrap_or((rest, ""));
        let path = cwd.join(path);
        let failed = |error: io::Error| tracer_failure(&error);
        match op {
            "read" => {
                let _content: Vec<u8> = fs::read(&path).unwrap_or_default();
                record(path, AccessKind::Read, None)?;
            },
            "need" => {
                if fs::read(&path).is_err() {
                    termination = Termination::Exited(1);
                }
                record(path, AccessKind::Read, None)?;
            },
            "write" => {
                let before = BeforeWrite::at(&path);
                fs::write(&path, text).map_err(failed)?;
                record(path, AccessKind::Write, Some(before))?;
            },
            "bump" => {
                let mut content = fs::read_to_string(&path).unwrap_or_default();
                record(path.clone(), AccessKind::Read, None)?;
                let before = BeforeWrite::at(&path);
                content.push('+');
                fs::write(&path, content).map_err(failed)?;
                record(path, AccessKind::Write, Some(before))?;
            },
            "exe" => {
                let before = BeforeWrite::at(&path);
                fs::write(&path, "#!/bin/sh\n").map_err(failed)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(failed)?;
                record(path, AccessKind::Write, Some(before))?;
            },
            "list" => {
                let _entries: Vec<fs::DirEntry> = fs::read_dir(&path)
                    .map_or_default(|entries| entries.filter_map(Result::ok).collect());
                record(path, AccessKind::List, None)?;
            },
            "interrupt" => {
                cancel.cancel();
                termination = Termination::Signaled(2);
            },
            "tracer-fail" => {
                return Err(TraceError::Tracer {
                    message: TRACER_FAILED.to_owned(),
                    source: None,
                });
            },
            "connect" | "connect-interrupted" | "connect-if" => {
                if op == "connect-if" && !path.exists() {
                    continue;
                }
                if op == "connect-interrupted" {
                    cancel.cancel();
                }
                let destination = std::net::SocketAddr::from(([127, 0, 0, 1], 9));
                if request.network != NetworkAccess::AllowAll {
                    denial = Some(NetworkDenial {
                        system_call: "connect".to_owned(),
                        protocol: None,
                        destination: Some(destination),
                        peer: None,
                        program: Some(request.program.clone()),
                        pid: 42,
                        reason: DenialReason::NotAllowed,
                    });
                    termination = Termination::Signaled(9);
                    break;
                }
                connections.insert(Connection::Ip(destination, None));
            },
            "unix" => {
                let socket = Connection::UnixPath(
                    AbsolutePath::new("/run/fake.sock").map_err(|error| tracer_failure(&error))?,
                    None,
                );
                if request.sockets.allows(&socket) {
                    connections.insert(socket);
                } else {
                    refusals.insert(SoftRefusal {
                        kind: RefusalKind::UnixSocket,
                        target: socket,
                    });
                }
            },
            _ => {},
        }
    }
    Ok(RunResult {
        termination,
        output: CapturedOutput::empty(request.capture),
        tree: request
            .tree
            .then(|| ProcessTree::of_request(request, &accesses, Some(termination))),
        accesses,
        incomplete: None,
        first_reads,
        unknown_system_calls: BTreeSet::new(),
        connections,
        denial,
        refusals,
    })
}

/// A tracer that runs nothing, follows [`script`], and keeps every command it was
/// asked to run; its machine query reports one more byte of available memory at
/// each query, and knows no other part.
#[derive(Default)]
struct FakeTracer {
    /// The argument vector of every run so far, joined with spaces.
    runs: Mutex<Vec<String>>,
    /// The argument vector of every run so far that had a call refused softly,
    /// joined with spaces.
    refused: Mutex<Vec<String>>,
    /// The number of machine queries so far.
    machine_queries: AtomicU64,
}

impl FakeTracer {
    /// The argument vector of every run so far, joined with spaces.
    fn runs(&self) -> Vec<String> {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The argument vector of every run so far that had a call refused softly,
    /// joined with spaces, sorted.
    fn refused(&self) -> Vec<String> {
        let mut refused = self
            .refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        refused.sort();
        refused
    }
}

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        let command: Vec<String> = request
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(command.join(" "));
        let result = script(request, cancel)?;
        if !result.refusals.is_empty() {
            self.refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(command.join(" "));
        }
        Ok(result)
    }

    /// The tests of builds read no extended attributes, so there are none.
    fn extended_attributes(
        &self,
        _path: &std::path::Path,
        _follow: bool,
    ) -> io::Result<kizz_trace::ExtendedAttributes> {
        Ok(kizz_trace::ExtendedAttributes::new())
    }

    /// The available memory is the number of queries so far, this one included,
    /// so it differs at every query.
    fn machine_state(
        &self,
        _cwd: &std::path::Path,
    ) -> MachineState {
        let queries = self
            .machine_queries
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        MachineState {
            memory: Some(Memory {
                total: 1_000,
                available: queries,
            }),
            ..MachineState::default()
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

/// Prints nothing.
struct NoPrint;

impl PrintSink for NoPrint {
    fn print_line(
        &self,
        _line: &str,
    ) {
    }
}

/// Keeps what a build reported as it ran.
#[derive(Default)]
struct Events {
    /// Each pass that started, then each task run that ended, as text.
    seen: Mutex<Vec<String>>,
}

impl Events {
    /// What the build reported, in order.
    fn seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Keep `line`.
    fn push(
        &self,
        line: String,
    ) {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

impl BuildEvents for Events {
    fn pass_started(
        &self,
        pass: usize,
    ) {
        self.push(format!("pass {pass}"));
    }

    fn task_finished(
        &self,
        pass: usize,
        result: &TaskResult,
    ) {
        self.push(format!("pass {pass}: {}", describe(result)));
    }
}

/// A task run as text: its heading, whether a command ran, and whether it failed.
fn describe(result: &TaskResult) -> String {
    format!(
        "{} {} {}",
        result.task.heading.as_deref().unwrap_or("?"),
        if result.ran() { "ran" } else { "cached" },
        if result.failed() { "failed" } else { "ok" },
    )
}

/// Each task run of `pass`, as [`describe`] shows it.
fn summary(pass: &Pass) -> Vec<String> {
    pass.tasks.iter().map(describe).collect()
}

/// Each pass of `report`, as [`summary`] shows it.
fn passes(report: &BuildReport) -> Vec<Vec<String>> {
    report.passes.iter().map(summary).collect()
}

/// Lines from string slices.
fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|&line| line.to_owned()).collect()
}

/// What one build reported.
struct Built {
    /// The report.
    report: BuildReport,
    /// The identity of the build.
    id: BuildId,
}

/// A project and a cache, each in a temporary directory, with an executable `tool`
/// in the project's `bin` directory.
struct Fixture {
    /// The project directory.
    project: TempDir,
    /// The cache directory.
    cache: TempDir,
}

impl Fixture {
    /// A new fixture.
    fn new() -> TestResult<Self> {
        let fixture = Self {
            project: tempfile::tempdir()?,
            cache: tempfile::tempdir()?,
        };
        fixture.write("bin/tool", "#!/bin/sh\n")?;
        fs::set_permissions(fixture.path("bin/tool"), fs::Permissions::from_mode(0o755))?;
        Ok(fixture)
    }

    /// The absolute path of `relative` in the project.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        self.project.path().join(relative)
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        Ok(())
    }

    /// Write the `kizz.md` in the directory `dir` of the project with one task of
    /// target `ci` for each heading and program in `tasks`; each program inherits
    /// `PATH` first.
    fn kizz(
        &self,
        dir: &str,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut markdown = String::from("# Tasks\n");
        for (index, (heading, program)) in tasks.iter().enumerate() {
            let fence = format!("```starlark task-{index} tags=[ci]");
            let block = [fence.as_str(), "env.inherit(\"PATH\")", program, "```"].join("\n");
            write!(markdown, "\n## {heading}\n\n{block}\n")?;
        }
        let file = if dir.is_empty() {
            "kizz.md".to_owned()
        } else {
            format!("{dir}/kizz.md")
        };
        self.write(&file, &markdown)
    }

    /// The task of the `kizz.md` in `dir`, relative to the project, with index
    /// `index`.
    fn id(
        &self,
        dir: &str,
        index: u32,
    ) -> TaskId {
        TaskId {
            file: self.project.path().join(dir).join("kizz.md"),
            index,
        }
    }

    /// The tasks of target `ci`, in the default order.
    fn tasks(&self) -> TestResult<Vec<TaskInfo>> {
        let project = load(self.project.path(), &WorkerPool::new()?)?;
        let target: TargetExpr = "ci".parse()?;
        let mut tasks = Vec::new();
        for selected in target.select(&project.tasks) {
            tasks.push(TaskInfo::new(selected.task, &selected.selected)?);
        }
        Ok(tasks)
    }

    /// Open the store in the cache.
    fn store(&self) -> TestResult<Store> {
        Ok(Store::open(self.cache.path())?)
    }

    /// Run one build of the tasks of target `ci` with `tracer` and `cancel`,
    /// reporting to `events`.
    fn build_with(
        &self,
        tracer: &FakeTracer,
        cancel: Cancellation,
        events: &dyn BuildEvents,
    ) -> TestResult<Built> {
        self.build_full(tracer, cancel, events, &[], &[], None)
    }

    /// Run one build of the tasks of target `ci` with `tracer` and `cancel`,
    /// reporting to `events`, with the variables `vars` in the caller environment
    /// besides `PATH`, with the preload edges `preload`, and with the pass limit
    /// `max_passes` in place of the default one.
    fn build_full(
        &self,
        tracer: &FakeTracer,
        cancel: Cancellation,
        events: &dyn BuildEvents,
        vars: &[(&str, &str)],
        preload: &[(TaskId, TaskId)],
        max_passes: Option<NonZeroUsize>,
    ) -> TestResult<Built> {
        let tasks = self.tasks()?;
        let mut caller: BTreeMap<String, String> = [(
            "PATH".to_owned(),
            self.path("bin").to_string_lossy().into_owned(),
        )]
        .into();
        for (name, value) in vars {
            caller.insert((*name).to_owned(), (*value).to_owned());
        }
        let store = self.store()?;
        let engine = Engine::new(tracer, &store, &NoEcho, cancel, None, &WorkerPool::new()?);
        let report = build(
            &engine, &tasks, preload, max_passes, &caller, &NoPrint, events,
        )?;
        let id = engine.build();
        drop(engine);
        store.close()?;
        Ok(Built { report, id })
    }

    /// Run one build of the tasks of target `ci` with `tracer`.
    fn build(
        &self,
        tracer: &FakeTracer,
    ) -> TestResult<Built> {
        self.build_with(tracer, Cancellation::new(), &Events::default())
    }

    /// Run one build of the tasks of target `ci` with `tracer`, with the variables
    /// `vars` in the caller environment besides `PATH`.
    fn build_vars(
        &self,
        tracer: &FakeTracer,
        vars: &[(&str, &str)],
    ) -> TestResult<BuildReport> {
        Ok(self
            .build_full(
                tracer,
                Cancellation::new(),
                &Events::default(),
                vars,
                &[],
                None,
            )?
            .report)
    }

    /// Run one build of the tasks of target `ci` with `tracer` and the preload edges
    /// `preload`, `(after, before)` pairs in the order the build takes them.
    fn build_preload(
        &self,
        tracer: &FakeTracer,
        preload: &[(TaskId, TaskId)],
    ) -> TestResult<BuildReport> {
        Ok(self
            .build_full(
                tracer,
                Cancellation::new(),
                &Events::default(),
                &[],
                preload,
                None,
            )?
            .report)
    }

    /// Run one build of the tasks of target `ci` with `tracer`, the preload edges
    /// `preload` and the pass limit `max_passes` (`--max-passes`).
    fn build_limited(
        &self,
        tracer: &FakeTracer,
        preload: &[(TaskId, TaskId)],
        max_passes: Option<usize>,
    ) -> TestResult<BuildReport> {
        Ok(self
            .build_full(
                tracer,
                Cancellation::new(),
                &Events::default(),
                &[],
                preload,
                max_passes.and_then(NonZeroUsize::new),
            )?
            .report)
    }

    /// Read `relative` in the project.
    fn read(
        &self,
        relative: &str,
    ) -> TestResult<String> {
        Ok(fs::read_to_string(self.path(relative))?)
    }

    /// The producers learned for the task `task`, if any were stored.
    fn learned(
        &self,
        task: &TaskId,
    ) -> TestResult<Option<Vec<TaskId>>> {
        let store = self.store()?;
        let learned = store
            .read()?
            .get::<LearnedOrder>(task)?
            .map(|order| order.producers.into_iter().collect());
        store.close()?;
        Ok(learned)
    }

    /// The task record of `task`.
    fn task_record(
        &self,
        task: &TaskId,
    ) -> TestResult<TaskRecord> {
        let store = self.store()?;
        let record = store.read()?.get::<TaskRecord>(task)?;
        store.close()?;
        Ok(record.ok_or("no task record")?)
    }

    /// Run one build of the tasks of target `ci` with `tracer`, failing task runs
    /// that leave a step unchecked when `fail` is set, as `kizz build
    /// --fail-unchecked` does; return the report, whose standing unchecked exits
    /// ([`BuildReport::unchecked`]) are the build's warnings.
    fn build_unchecked(
        &self,
        tracer: &FakeTracer,
        fail: bool,
    ) -> TestResult<BuildReport> {
        let tasks = self.tasks()?;
        let caller: BTreeMap<String, String> = [(
            "PATH".to_owned(),
            self.path("bin").to_string_lossy().into_owned(),
        )]
        .into();
        let store = self.store()?;
        let engine = Engine::new(
            tracer,
            &store,
            &NoEcho,
            Cancellation::new(),
            None,
            &WorkerPool::new()?,
        )
        .with_fail_unchecked(fail);
        assert_eq!(engine.fails_unchecked(), fail);
        let report = build(
            &engine,
            &tasks,
            &[],
            None,
            &caller,
            &NoPrint,
            &Events::default(),
        )?;
        drop(engine);
        store.close()?;
        Ok(report)
    }
}

/// The headings of the tasks in the order of `report`, from the fixture's
/// `kizz.md` files.
fn order_headings(report: &BuildReport) -> TestResult<Vec<String>> {
    let first = report.passes.first().ok_or("no pass")?;
    let mut headings = Vec::new();
    for id in &report.order {
        let task = first
            .tasks
            .iter()
            .find(|result| &task_id(&result.task) == id)
            .ok_or("a task in the order did not run")?;
        headings.push(task.task.heading.clone().unwrap_or_default());
    }
    Ok(headings)
}

/// The run of the task with heading `heading` in pass `pass` of `report`,
/// counting passes from 1.
fn task_in<'r>(
    report: &'r BuildReport,
    pass: usize,
    heading: &str,
) -> TestResult<&'r TaskResult> {
    let pass = report
        .passes
        .iter()
        .find(|candidate| candidate.number == pass)
        .ok_or("no such pass")?;
    Ok(pass
        .tasks
        .iter()
        .find(|result| result.task.heading.as_deref() == Some(heading))
        .ok_or("no such task in the pass")?)
}

/// Whether `label` names the task with heading `heading`.
fn is_task(
    label: &TaskLabel,
    heading: &str,
) -> bool {
    label.heading.as_deref() == Some(heading)
}

/// Two tasks in the wrong order settle in two passes on the first build, and in
/// one pass on the second, because the order has been learned; a later build that
/// changes the producer still takes one pass.
#[test]
fn two_tasks_in_the_wrong_order_settle_in_two_passes_then_one() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let tracer = FakeTracer::default();
    let events = Events::default();
    let first = fixture
        .build_with(&tracer, Cancellation::new(), &events)?
        .report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&first)?, lines(&["Use", "Make"]));
    assert_eq!(passes(&first), vec![
        lines(&["Use ran ok", "Make ran ok"]),
        lines(&["Use ran ok", "Make cached ok"]),
        lines(&["Use cached ok", "Make cached ok"]),
    ]);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(
        tracer.runs(),
        lines(&[
            "tool read:out.txt",
            "tool write:out.txt=made",
            "tool read:out.txt"
        ])
    );
    assert_eq!(
        events.seen(),
        lines(&[
            "pass 1",
            "pass 1: Use ran ok",
            "pass 1: Make ran ok",
            "pass 2",
            "pass 2: Use ran ok",
            "pass 2: Make cached ok",
            "pass 3",
            "pass 3: Use cached ok",
            "pass 3: Make cached ok",
        ])
    );

    // The consumer ran again in the second pass because the producer wrote its
    // input in this build.
    let rerun = task_in(&first, 2, "Use")?;
    let Some(Verdict::Ran(explanation)) = rerun.decisions.first().map(|step| &step.verdict) else {
        return Err("the consumer did not run in the second pass".into());
    };
    let [Reason::InputsChanged { inputs }] = explanation.reasons.as_slice() else {
        return Err(format!("unexpected reasons {:?}", explanation.reasons).into());
    };
    let [input] = inputs.as_slice() else {
        return Err(format!("unexpected inputs {inputs:?}").into());
    };
    assert_eq!(input.path, fixture.path("out.txt"));
    assert_eq!(input.change, Change::Appeared);
    assert!(
        matches!(&input.writer, Writer::ThisBuild { task, position: 0 } if is_task(task, "Make")),
        "{:?}",
        input.writer
    );

    // The learned order: the consumer's producer, and none for the producer.
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    assert_eq!(fixture.learned(&fixture.id("", 1))?, None);

    let second = fixture.build(&tracer)?.report;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&second)?, lines(&["Make", "Use"]));
    assert_eq!(passes(&second), vec![lines(&[
        "Make cached ok",
        "Use cached ok"
    ])]);
    assert_eq!(second.settled_in(), 1);
    assert_eq!(tracer.runs().len(), 3);

    // A change to the producer runs it and then its consumer, in one pass.
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=changed\")"),
    ])?;
    let third = fixture.build(&tracer)?.report;
    assert_eq!(third.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&third), vec![
        lines(&["Make ran ok", "Use ran ok"]),
        lines(&["Make cached ok", "Use cached ok"]),
    ]);
    assert_eq!(third.settled_in(), 1);
    assert_eq!(
        tracer.runs().get(3..),
        Some(&lines(&["tool write:out.txt=changed", "tool read:out.txt"])[..])
    );
    Ok(())
}

/// With an empty cache, a preload edge from the consumer to its producer runs the
/// producer first, and the build settles in one pass, where without it the build
/// settles in two.
#[test]
fn a_preload_edge_orders_tasks_that_the_cache_does_not_know() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let tracer = FakeTracer::default();
    let preloaded = fixture.build_preload(&tracer, &[(fixture.id("", 0), fixture.id("", 1))])?;
    assert_eq!(preloaded.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&preloaded)?, lines(&["Make", "Use"]));
    assert_eq!(passes(&preloaded), vec![
        lines(&["Make ran ok", "Use ran ok"]),
        lines(&["Make cached ok", "Use cached ok"]),
    ]);
    assert_eq!(preloaded.settled_in(), 1);

    let without = Fixture::new()?;
    without.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let plain = without.build(&FakeTracer::default())?.report;
    assert_eq!(plain.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&plain)?, lines(&["Use", "Make"]));
    assert_eq!(plain.settled_in(), 2);
    Ok(())
}

/// A task that the cache knows, which has a task record, keeps the order the cache
/// learned, here none, and a preload edge with it as `after` is not used.
#[test]
fn a_preload_edge_of_a_task_the_cache_knows_is_not_used() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"nothing\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    fixture.task_record(&fixture.id("", 0))?;
    assert_eq!(fixture.learned(&fixture.id("", 0))?, None);
    let second = fixture.build_preload(&tracer, &[(fixture.id("", 0), fixture.id("", 1))])?;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&second)?, lines(&["Use", "Make"]));
    assert_eq!(second.order, first.order);
    Ok(())
}

/// A preload edge that the cache's learned order reverses would close a cycle, so
/// it is left out and the order is the cache's, even for tasks the cache does not
/// otherwise know.
#[test]
fn a_preload_edge_never_reverses_the_learned_order() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    // The cache learned that `Make` runs after `Use`, and holds no task record.
    let store = fixture.store()?;
    let mut txn = store.write()?;
    txn.put(&fixture.id("", 1), &LearnedOrder {
        producers: [fixture.id("", 0)].into(),
        ..LearnedOrder::default()
    })?;
    txn.commit()?;
    store.close()?;
    let report = fixture.build_preload(&FakeTracer::default(), &[(
        fixture.id("", 0),
        fixture.id("", 1),
    )])?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&report)?, lines(&["Use", "Make"]));
    Ok(())
}

/// A preload edge whose task is not selected changes nothing.
#[test]
fn a_preload_edge_to_a_task_not_selected_changes_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let report = fixture.build_preload(&FakeTracer::default(), &[
        (fixture.id("", 0), fixture.id("other", 0)),
        (fixture.id("other", 0), fixture.id("", 0)),
    ])?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&report)?, lines(&["Use", "Make"]));
    assert_eq!(report.settled_in(), 2);
    Ok(())
}

/// Of two preload edges that form a cycle, only the first in sorted order is used:
/// `kizz.md#Consume` after `kizz.md#Produce` sorts before the reverse edge.
#[test]
fn of_two_preload_edges_in_a_cycle_only_the_first_is_used() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Consume", "run(\"tool\", \"read:out.txt\")"),
        ("Produce", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let consume = fixture.id("", 0);
    let produce = fixture.id("", 1);
    let report = fixture.build_preload(&FakeTracer::default(), &[
        (consume.clone(), produce.clone()),
        (produce, consume),
    ])?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&report)?, lines(&["Produce", "Consume"]));
    assert_eq!(report.settled_in(), 1);
    Ok(())
}

/// A task that fails because a file it looks for does not exist yet runs again,
/// and succeeds, once a later task creates it; its task record holds the program
/// hash and the summary of its last run.
#[test]
fn a_task_that_fails_for_a_missing_file_runs_again_once_a_later_task_creates_it() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Check", "run(\"tool\", \"need:gen.txt\", expect = [0])"),
        ("Generate", "run(\"tool\", \"write:gen.txt=data\")"),
    ])?;
    let tracer = FakeTracer::default();
    let built = fixture.build(&tracer)?;
    let report = &built.report;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(report), vec![
        lines(&["Check ran failed", "Generate ran ok"]),
        lines(&["Check ran ok", "Generate cached ok"]),
        lines(&["Check cached ok", "Generate cached ok"]),
    ]);
    assert_eq!(report.settled_in(), 2);
    let failed = task_in(report, 1, "Check")?;
    assert!(
        matches!(&failed.result, Err(TaskFailure::UnexpectedExit { .. })),
        "{:?}",
        failed.result
    );
    assert_eq!(failed.missing, vec![fixture.path("gen.txt")]);
    assert_eq!(task_in(report, 2, "Check")?.missing, Vec::<PathBuf>::new());
    assert_eq!(
        tracer.runs(),
        lines(&[
            "tool need:gen.txt",
            "tool write:gen.txt=data",
            "tool need:gen.txt"
        ])
    );

    let record = fixture.task_record(&fixture.id("", 0))?;
    assert!(record.succeeded);
    assert_eq!(record.build, built.id);
    assert_eq!(record.steps, 1);
    assert_eq!(record.heading.as_deref(), Some("Check"));
    assert_ne!(record.program_hash, [0; 32]);
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    Ok(())
}

/// A task whose program a later task builds fails, listing the program's missing
/// locations, and runs again once the program exists.
#[test]
fn a_task_whose_program_a_later_task_builds_runs_again_once_it_exists() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"gen\", \"go\")"),
        ("Compile", "run(\"tool\", \"exe:bin/gen\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&report), vec![
        lines(&["Use ran failed", "Compile ran ok"]),
        lines(&["Use ran ok", "Compile cached ok"]),
        lines(&["Use cached ok", "Compile cached ok"]),
    ]);
    assert_eq!(report.settled_in(), 2);
    let failed = task_in(&report, 1, "Use")?;
    let Err(TaskFailure::Program { message }) = &failed.result else {
        return Err(format!("unexpected result {:?}", failed.result).into());
    };
    assert!(message.contains("`gen`"), "{message}");
    assert_eq!(failed.missing, vec![fixture.path("bin/gen")]);
    assert_eq!(
        tracer.runs(),
        lines(&["tool exe:bin/gen", "gen go"]),
        "the program that was missing is never started until it exists"
    );
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    Ok(())
}

/// A task that keeps failing with unchanged inputs runs once, then fails from the
/// cache; the build fails after the pass that runs nothing, listing each failed
/// task with the paths it looked for and did not find. Once those paths appear,
/// the tasks run again.
#[test]
fn a_task_that_keeps_failing_runs_once_then_fails_from_the_cache() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Check", "run(\"tool\", \"need:never.txt\", expect = [0])"),
        (
            "Flag",
            "if not fs.exists(\"flag.txt\"):\n    fail(\"flag.txt is missing\")",
        ),
        ("Fine", "run(\"tool\", \"write:ok.txt=1\")"),
    ])?;
    let tracer = FakeTracer::default();
    let built = fixture.build(&tracer)?;
    let report = &built.report;
    assert_eq!(passes(report), vec![
        lines(&["Check ran failed", "Flag cached failed", "Fine ran ok"]),
        lines(&[
            "Check cached failed",
            "Flag cached failed",
            "Fine cached ok"
        ]),
    ]);
    assert_eq!(report.settled_in(), 1);
    assert_eq!(
        tracer.runs(),
        lines(&["tool need:never.txt", "tool write:ok.txt=1"]),
        "the failing command runs once"
    );
    let from_cache = task_in(report, 2, "Check")?;
    assert!(
        from_cache
            .decisions
            .iter()
            .all(|decision| decision.verdict == Verdict::Cached)
    );
    let BuildOutcome::Failed { failures } = &report.outcome else {
        return Err(format!("unexpected outcome {:?}", report.outcome).into());
    };
    let listed: Vec<(Option<&str>, &[PathBuf])> = failures
        .iter()
        .map(|failure| (failure.task.heading.as_deref(), failure.missing.as_slice()))
        .collect();
    assert_eq!(listed, vec![
        (Some("Check"), &[fixture.path("never.txt")][..]),
        (Some("Flag"), &[fixture.path("flag.txt")][..]),
    ]);
    let flag = failures.get(1).ok_or("no second failure")?;
    assert!(
        flag.failure.to_string().contains("flag.txt is missing"),
        "{}",
        flag.failure
    );
    let record = fixture.task_record(&fixture.id("", 0))?;
    assert!(!record.succeeded);
    assert_eq!(record.build, built.id);

    // A second build has nothing new to try either.
    let again = fixture.build(&tracer)?.report;
    assert_eq!(passes(&again), vec![lines(&[
        "Check cached failed",
        "Flag cached failed",
        "Fine cached ok"
    ])]);
    assert_eq!(again.settled_in(), 1);
    assert!(matches!(again.outcome, BuildOutcome::Failed { .. }));
    assert_eq!(tracer.runs().len(), 2);

    // Once the looked-for paths appear, the failed tasks run again and succeed.
    fixture.write("never.txt", "here")?;
    fixture.write("flag.txt", "here")?;
    let fixed = fixture.build(&tracer)?.report;
    assert_eq!(fixed.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&fixed), vec![
        lines(&["Check ran ok", "Flag cached ok", "Fine cached ok"]),
        lines(&["Check cached ok", "Flag cached ok", "Fine cached ok"]),
    ]);
    assert_eq!(fixed.settled_in(), 1);
    assert_eq!(tracer.runs().len(), 3);
    Ok(())
}

/// Tasks that keep changing each other's inputs work in every pass, so pass 3 leaves
/// the same tasks unsettled as pass 2 and the build stops by the early stop, before
/// any limit, with the paths that keep changing and their writers.
#[test]
fn tasks_that_keep_changing_each_others_inputs_stop_when_the_same_tasks_stay_unsettled()
-> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Ping", "run(\"tool\", \"read:b.txt\", \"bump:a.txt\")"),
        ("Pong", "run(\"tool\", \"read:a.txt\", \"bump:b.txt\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(passes(&report), vec![
        lines(&["Ping ran ok", "Pong ran ok"]),
        lines(&["Ping ran ok", "Pong ran ok"]),
        lines(&["Ping ran ok", "Pong ran ok"]),
    ]);
    assert_eq!(tracer.runs().len(), 6);
    let BuildOutcome::NotSettled {
        stop,
        changing,
        written,
        worked,
    } = &report.outcome
    else {
        return Err(format!("unexpected outcome {:?}", report.outcome).into());
    };
    assert_eq!(*stop, Unsettled::Same {
        pass: 3,
        previous: 2
    });
    assert_eq!(report.settled_in(), 3);
    let described: Vec<(PathBuf, Option<&str>, Option<&str>)> = changing
        .iter()
        .map(|input: &ChangingInput| {
            let writer = if let Writer::ThisBuild { task, .. } = &input.writer {
                task.heading.as_deref()
            } else {
                None
            };
            (input.path.clone(), input.reader.heading.as_deref(), writer)
        })
        .collect();
    // Each task also rewrites its own input, `bump`, with other content, so it reads
    // what it wrote too, written by itself rather than by another task.
    assert_eq!(described, vec![
        (fixture.path("a.txt"), Some("Ping"), None),
        (fixture.path("a.txt"), Some("Pong"), Some("Ping")),
        (fixture.path("b.txt"), Some("Ping"), Some("Pong")),
        (fixture.path("b.txt"), Some("Pong"), None),
    ]);
    assert!(written.is_empty(), "{written:?}");
    let worked: Vec<Option<&str>> = worked.iter().map(|task| task.heading.as_deref()).collect();
    assert_eq!(worked, vec![Some("Ping"), Some("Pong")]);
    Ok(())
}

/// The program of an oscillating task, `Osc`: it appends a `+` to `b.txt` on every
/// run, and writes `m.txt` with a text that changes on every second run, so the
/// task `Reader`, which reads `m.txt`, works in every second pass only.
const OSCILLATOR: &str = "b = fs.read(\"b.txt\")\nfs.write(\"b.txt\", b + \"+\")\nfs.write(\"m.txt\", \
                          str(len(b) // 2))";

/// Write the tasks `Reader` and `Osc`, whose working tasks differ from pass to pass,
/// and then `idle` tasks that run one command once, all in the root `kizz.md`.
fn oscillation(
    fixture: &Fixture,
    idle: usize,
) -> TestResult {
    fixture.write("b.txt", "")?;
    let names: Vec<String> = (0..idle).map(|index| format!("Idle{index}")).collect();
    let commands: Vec<String> = (0..idle)
        .map(|index| format!("run(\"tool\", \"idle{index}\")"))
        .collect();
    let mut tasks = vec![
        ("Reader", "run(\"tool\", \"read:m.txt\")"),
        ("Osc", OSCILLATOR),
    ];
    tasks.extend(
        names
            .iter()
            .map(String::as_str)
            .zip(commands.iter().map(String::as_str)),
    );
    fixture.kizz("", &tasks)
}

/// The limit that stopped the build of `report`, which must have stopped by the
/// limit after exactly that many passes.
fn stopped_at_limit(report: &BuildReport) -> TestResult<usize> {
    let BuildOutcome::NotSettled {
        stop: Unsettled::Limit { limit },
        ..
    } = report.outcome
    else {
        return Err(format!("unexpected outcome {:?}", report.outcome).into());
    };
    assert_eq!(report.passes.len(), limit);
    Ok(limit)
}

/// Two tasks whose working tasks differ from pass to pass never meet the early
/// stop, so `--max-passes` stops them: after pass 4 with a limit of 4.
#[test]
fn an_oscillation_stops_at_the_limit_of_max_passes() -> TestResult {
    let fixture = Fixture::new()?;
    oscillation(&fixture, 0)?;
    let tracer = FakeTracer::default();
    let report = fixture.build_limited(&tracer, &[], Some(4))?;
    assert_eq!(stopped_at_limit(&report)?, 4);
    let worked: Vec<Vec<String>> = report
        .passes
        .iter()
        .map(|pass| {
            pass.tasks
                .iter()
                .filter(|result| result.did_work())
                .map(|result| result.task.heading.clone().unwrap_or_default())
                .collect()
        })
        .collect();
    assert_eq!(worked, vec![
        vec!["Reader".to_owned(), "Osc".to_owned()],
        vec!["Reader".to_owned(), "Osc".to_owned()],
        vec!["Osc".to_owned()],
        vec!["Reader".to_owned(), "Osc".to_owned()],
    ]);
    // A larger limit than the default replaces it too.
    let fixture = Fixture::new()?;
    oscillation(&fixture, 0)?;
    let report = fixture.build_limited(&FakeTracer::default(), &[], Some(13))?;
    assert_eq!(stopped_at_limit(&report)?, 13);
    Ok(())
}

/// The default limit: on a learning run it is 10 among 2 selected tasks, and one
/// more than the number of selected tasks among 11 or more; once every selected
/// task is known, by the cache or by the preload, it is 10 among 11 tasks too; and
/// when one selected task is unknown it is the learning limit again.
#[test]
fn the_default_limit_follows_whether_the_order_is_learned() -> TestResult {
    // A learning run of 2 tasks.
    let fixture = Fixture::new()?;
    oscillation(&fixture, 0)?;
    let tracer = FakeTracer::default();
    assert_eq!(stopped_at_limit(&fixture.build(&tracer)?.report)?, 10);

    // A learning run of 12 tasks, then the same tasks known by the cache.
    let fixture = Fixture::new()?;
    oscillation(&fixture, 10)?;
    assert_eq!(stopped_at_limit(&fixture.build(&tracer)?.report)?, 13);
    assert_eq!(stopped_at_limit(&fixture.build(&tracer)?.report)?, 10);

    // One more task, which the cache does not know: a learning run of 13 tasks.
    oscillation(&fixture, 11)?;
    assert_eq!(stopped_at_limit(&fixture.build(&tracer)?.report)?, 14);

    // A cold cache whose preload names every selected task in an edge.
    let fixture = Fixture::new()?;
    oscillation(&fixture, 10)?;
    let osc = fixture.id("", 1);
    let mut preload = vec![(fixture.id("", 0), osc.clone())];
    preload.extend((2..12).map(|index| (fixture.id("", index), osc.clone())));
    preload.sort();
    let report = fixture.build_limited(&tracer, &preload, None)?;
    assert_eq!(stopped_at_limit(&report)?, 10);

    // The same preload without the edge of one task leaves it unknown.
    let fixture = Fixture::new()?;
    oscillation(&fixture, 10)?;
    let partial: Vec<(TaskId, TaskId)> = preload
        .iter()
        .filter(|(after, _)| *after != fixture.id("", 11))
        .cloned()
        .collect();
    let report = fixture.build_limited(&tracer, &partial, None)?;
    assert_eq!(stopped_at_limit(&report)?, 13);
    Ok(())
}

/// When the early stop and the limit apply at the same pass, the early stop is
/// the one reported.
#[test]
fn the_early_stop_wins_over_the_limit_at_the_same_pass() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Ping", "run(\"tool\", \"read:b.txt\", \"bump:a.txt\")"),
        ("Pong", "run(\"tool\", \"read:a.txt\", \"bump:b.txt\")"),
    ])?;
    let report = fixture.build_limited(&FakeTracer::default(), &[], Some(3))?;
    assert_eq!(report.passes.len(), 3);
    assert!(
        matches!(report.outcome, BuildOutcome::NotSettled {
            stop: Unsettled::Same {
                pass: 3,
                previous: 2
            },
            ..
        }),
        "{:?}",
        report.outcome
    );
    Ok(())
}

/// With a limit of 1, a build that runs nothing succeeds, and one that runs a
/// command stops by the limit after its first pass.
#[test]
fn a_limit_of_one_pass_allows_only_a_build_that_runs_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[("Once", "run(\"tool\", \"once\")")])?;
    let tracer = FakeTracer::default();
    let first = fixture.build_limited(&tracer, &[], Some(1))?;
    assert_eq!(stopped_at_limit(&first)?, 1);
    let second = fixture.build_limited(&tracer, &[], Some(1))?;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(second.passes.len(), 1);
    Ok(())
}

/// A command marked `always` that a pass reaches in the first pass runs once in that
/// build, when the pass first reaches it; later passes reuse its result without
/// running it, and the next build runs it again.
#[test]
fn an_always_command_reached_in_the_first_pass_runs_once_per_build() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        (
            "Make",
            "run(\"tool\", \"write:out.txt=made\")\nrun(\"tool\", \"bump:count.txt\", always = True)",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&first), vec![
        lines(&["Use ran ok", "Make ran ok"]),
        lines(&["Use ran ok", "Make cached ok"]),
        lines(&["Use cached ok", "Make cached ok"]),
    ]);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(
        tracer.runs(),
        lines(&[
            "tool read:out.txt",
            "tool write:out.txt=made",
            "tool bump:count.txt",
            "tool read:out.txt",
        ])
    );
    let later = task_in(&first, 2, "Make")?;
    assert!(
        later
            .decisions
            .iter()
            .all(|decision| decision.verdict == Verdict::Cached)
    );
    assert_eq!(fs::read_to_string(fixture.path("count.txt"))?, "+");

    let second = fixture.build(&tracer)?.report;
    assert_eq!(passes(&second), vec![
        lines(&["Make ran ok", "Use cached ok"]),
        lines(&["Make cached ok", "Use cached ok"]),
    ]);
    assert_eq!(second.settled_in(), 1);
    let bumped = task_in(&second, 1, "Make")?;
    let verdicts: Vec<&Verdict> = bumped
        .decisions
        .iter()
        .map(|decision| &decision.verdict)
        .collect();
    assert!(
        matches!(verdicts.as_slice(), [Verdict::Cached, Verdict::Ran(explanation)]
            if explanation.reasons == [Reason::Always]),
        "{verdicts:?}"
    );
    assert_eq!(fs::read_to_string(fixture.path("count.txt"))?, "++");
    assert_eq!(tracer.runs().len(), 5);
    Ok(())
}

/// A step that names `memory`, whose available memory differs at every query, runs
/// at most once per build: a later pass of the build that ran it compares no
/// machine state again, so the build settles, and the next build compares it once,
/// finds it changed, and runs the step with a reason that names the value. A step
/// that names no part is queried only when it runs.
#[test]
fn a_step_that_names_changing_memory_runs_once_per_build_and_settles() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "Use",
            "run(\"tool\", \"read:out.txt\", machine = [\"memory\"])",
        ),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&first), vec![
        lines(&["Use ran ok", "Make ran ok"]),
        lines(&["Use ran ok", "Make cached ok"]),
        lines(&["Use cached ok", "Make cached ok"]),
    ]);
    // One query before each of the three runs, and none for a cache check.
    assert_eq!(tracer.machine_queries.load(Ordering::SeqCst), 3);

    let second = fixture.build(&tracer)?.report;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&second), vec![
        lines(&["Make cached ok", "Use ran ok"]),
        lines(&["Make cached ok", "Use cached ok"]),
    ]);
    // One query to compare, and one before the run.
    assert_eq!(tracer.machine_queries.load(Ordering::SeqCst), 5);
    let ran = task_in(&second, 1, "Use")?;
    let [decision] = ran.decisions.as_slice() else {
        return Err(format!("unexpected decisions {:?}", ran.decisions).into());
    };
    assert_eq!(
        decision.verdict,
        Verdict::Ran(kizz_store::Explanation {
            reasons: vec![Reason::MachineChanged {
                changes: vec![MachineChange {
                    value: "available memory".to_owned(),
                    old: "3 bytes".to_owned(),
                    new: "4 bytes".to_owned(),
                }],
            }],
            repeated: Vec::new(),
        })
    );
    Ok(())
}

/// A command marked `always` that a pass first reaches in a later pass runs exactly
/// once in that build, in the pass that first reaches it; later passes reuse that
/// result without running it, and the build settles.
#[test]
fn an_always_command_first_reached_in_a_later_pass_runs_once_then() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "Late",
            "if fs.exists(\"ready.txt\"):\n    run(\"tool\", \"bump:count.txt\", always = True)",
        ),
        ("Ready", "run(\"tool\", \"write:ready.txt=1\")"),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&first), vec![
        lines(&["Late cached ok", "Ready ran ok"]),
        lines(&["Late ran ok", "Ready cached ok"]),
        lines(&["Late cached ok", "Ready cached ok"]),
    ]);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(
        tracer.runs(),
        lines(&["tool write:ready.txt=1", "tool bump:count.txt"])
    );
    assert_eq!(task_in(&first, 1, "Late")?.decisions.len(), 0);
    let reached = task_in(&first, 2, "Late")?;
    assert!(
        matches!(
            reached.decisions.as_slice(),
            [decision] if matches!(&decision.verdict, Verdict::Ran(explanation)
                if explanation.reasons == [Reason::NeverRun])
        ),
        "{:?}",
        reached.decisions
    );
    let reused = task_in(&first, 3, "Late")?;
    assert!(
        matches!(reused.decisions.as_slice(), [decision] if decision.verdict == Verdict::Cached),
        "{:?}",
        reused.decisions
    );
    assert_eq!(fs::read_to_string(fixture.path("count.txt"))?, "+");
    Ok(())
}

/// A command marked `always` whose step key changes between passes, because its
/// arguments come from a file that a later task writes, runs once for each key, in
/// the pass that first reaches that key; later passes reuse that key's result.
#[test]
fn an_always_command_with_a_new_step_key_runs_once_for_each_key() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("arg.txt", "one")?;
    fixture.kizz("", &[
        (
            "Stamp",
            "run(\"tool\", \"bump:count.txt\", fs.read(\"arg.txt\"), always = True)",
        ),
        ("Rename", "run(\"tool\", \"write:arg.txt=two\")"),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&first), vec![
        lines(&["Stamp ran ok", "Rename ran ok"]),
        lines(&["Stamp ran ok", "Rename cached ok"]),
        lines(&["Stamp cached ok", "Rename cached ok"]),
    ]);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(
        tracer.runs(),
        lines(&[
            "tool bump:count.txt one",
            "tool write:arg.txt=two",
            "tool bump:count.txt two",
        ])
    );
    let reused = task_in(&first, 3, "Stamp")?;
    assert!(
        matches!(reused.decisions.as_slice(), [decision] if decision.verdict == Verdict::Cached),
        "{:?}",
        reused.decisions
    );
    assert_eq!(fs::read_to_string(fixture.path("count.txt"))?, "++");
    Ok(())
}

/// Without a learned order, parent directories come before their subdirectories,
/// sibling directories come in sorted order, and task blocks come in file order;
/// a pass that runs nothing ends the build at once.
#[test]
fn the_default_order_puts_parents_first_and_blocks_in_file_order() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("b", &[("B", "x = 1")])?;
    fixture.kizz("a/c", &[("AC", "x = 1")])?;
    fixture.kizz("a", &[("A", "x = 1")])?;
    fixture.kizz("", &[("Root one", "x = 1"), ("Root two", "x = 1")])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(
        order_headings(&report)?,
        lines(&["Root one", "Root two", "A", "AC", "B"])
    );
    assert_eq!(report.order, vec![
        fixture.id("", 0),
        fixture.id("", 1),
        fixture.id("a", 0),
        fixture.id("a/c", 0),
        fixture.id("b", 0),
    ]);
    assert_eq!(report.passes.len(), 1);
    assert_eq!(report.settled_in(), 1);
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.runs(), Vec::<String>::new());
    for id in &report.order {
        assert_eq!(fixture.learned(id)?, None);
    }
    Ok(())
}

/// A task that listed a directory another task wrote into learns that task as
/// its producer, and the next build runs the producer first.
#[test]
fn a_directory_another_task_wrote_into_is_learned() -> TestResult {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.path("out"))?;
    fixture.kizz("", &[
        ("List", "run(\"tool\", \"list:out\")"),
        ("Fill", "run(\"tool\", \"write:out/x.txt=1\")"),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(passes(&first), vec![
        lines(&["List ran ok", "Fill ran ok"]),
        lines(&["List ran ok", "Fill cached ok"]),
        lines(&["List cached ok", "Fill cached ok"]),
    ]);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    let second = fixture.build(&tracer)?.report;
    assert_eq!(order_headings(&second)?, lines(&["Fill", "List"]));
    assert_eq!(second.passes.len(), 1);
    assert_eq!(second.settled_in(), 1);
    Ok(())
}

/// Once cancellation is requested, the build starts no further command or task,
/// the interrupted command's result is not cached, and the build reports the
/// interruption without storing a learned order.
#[test]
fn an_interrupted_build_starts_nothing_new() -> TestResult {
    let fixture = Fixture::new()?;
    let after = ("After", "run(\"tool\", \"write:after.txt=1\")");
    let make = ("Make", "run(\"tool\", \"write:out.txt=made\")");
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        make,
        after,
    ])?;
    let tracer = FakeTracer::default();
    let learned = fixture.build(&tracer)?.report;
    assert_eq!(learned.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    fs::remove_file(fixture.path("after.txt"))?;

    // The consumer now interrupts the build and consumes nothing the producer
    // writes, which a finished build would learn.
    fixture.kizz("", &[
        (
            "Use",
            "run(\"tool\", \"interrupt\")\nrun(\"tool\", \"write:never.txt=1\")",
        ),
        make,
        after,
    ])?;
    let before = tracer.runs().len();
    let events = Events::default();
    let report = fixture
        .build_with(&tracer, Cancellation::new(), &events)?
        .report;
    assert_eq!(report.outcome, BuildOutcome::Interrupted);
    assert_eq!(passes(&report), vec![lines(&[
        "Make cached ok",
        "Use ran failed"
    ])]);
    assert_eq!(report.settled_in(), 1);
    assert_eq!(
        tracer.runs().get(before..),
        Some(&lines(&["tool interrupt"])[..])
    );
    let stopped = task_in(&report, 1, "Use")?;
    assert!(
        stopped
            .result
            .as_ref()
            .is_err_and(|failure| failure.to_string().contains(INTERRUPTED)),
        "{:?}",
        stopped.result
    );
    assert!(!fixture.path("never.txt").exists());
    assert!(!fixture.path("after.txt").exists());
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );

    // The next build runs the interrupted command again, because its result was
    // not cached.
    let next = fixture.build(&tracer)?.report;
    assert_eq!(next.outcome, BuildOutcome::Interrupted);
    assert_eq!(
        tracer.runs().get(before..),
        Some(&lines(&["tool interrupt", "tool interrupt"])[..])
    );
    Ok(())
}

/// No task program changed a file, as [`changed_in`] shows it.
const NO_CHANGES: [(String, Vec<String>); 0] = [];

/// The files that each task program changed in pass `pass` of `report`, counting
/// passes from 1, as `(heading, paths relative to the project)` for each task that
/// changed one, in the order the tasks ran.
fn changed_in(
    fixture: &Fixture,
    report: &BuildReport,
    pass: usize,
) -> TestResult<Vec<(String, Vec<String>)>> {
    let pass = report
        .passes
        .iter()
        .find(|candidate| candidate.number == pass)
        .ok_or("no such pass")?;
    Ok(pass
        .tasks
        .iter()
        .filter(|result| result.changed_files())
        .map(|result| {
            let paths = result
                .changed
                .iter()
                .map(|path| {
                    path.as_path()
                        .strip_prefix(fixture.project.path())
                        .unwrap_or(path.as_path())
                        .display()
                        .to_string()
                })
                .collect();
            (result.task.heading.clone().unwrap_or_default(), paths)
        })
        .collect())
}

/// The only changed input of the first step of the task with heading `heading` in
/// pass `pass` of `report`, which must have run for it.
fn only_input<'r>(
    report: &'r BuildReport,
    pass: usize,
    heading: &str,
) -> TestResult<&'r kizz_store::ChangedInput> {
    let rerun = task_in(report, pass, heading)?;
    let Some(Verdict::Ran(explanation)) = rerun.decisions.first().map(|step| &step.verdict) else {
        return Err(format!("{heading} did not run in pass {pass}").into());
    };
    let [Reason::InputsChanged { inputs }] = explanation.reasons.as_slice() else {
        return Err(format!("unexpected reasons {:?}", explanation.reasons).into());
    };
    let [input] = inputs.as_slice() else {
        return Err(format!("unexpected inputs {inputs:?}").into());
    };
    Ok(input)
}

/// The review's case without commands: a task earlier in the default order copies
/// `in.txt` to `out.txt` with `fs.read` and `fs.write`, and a later task's program
/// writes new text to `in.txt`. The write is work, so another pass copies the new
/// text, and the build settles in 2 passes and runs 3; the next build settles in 1
/// and changes nothing. The learned order runs the writer first, and it still does
/// after a build in which the program does not write the file, because the program
/// is stored as the file's last writer.
#[test]
fn a_task_program_write_is_work_that_another_pass_follows() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("in.txt", "old\n")?;
    fixture.kizz("", &[
        ("Copy", "fs.write(\"out.txt\", fs.read(\"in.txt\"))"),
        (
            "Update",
            "if env.caller(\"SKIP\", \"\") != \"1\":\n    fs.write(\"in.txt\", \"new\\n\")",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&first)?, lines(&["Copy", "Update"]));
    assert_eq!(first.passes.len(), 3);
    assert_eq!(first.settled_in(), 2);
    assert_eq!(changed_in(&fixture, &first, 1)?, vec![
        ("Copy".to_owned(), lines(&["out.txt"])),
        ("Update".to_owned(), lines(&["in.txt"])),
    ]);
    assert_eq!(changed_in(&fixture, &first, 2)?, vec![(
        "Copy".to_owned(),
        lines(&["out.txt"])
    )]);
    assert_eq!(changed_in(&fixture, &first, 3)?, NO_CHANGES);
    assert!(first.passes.iter().all(|pass| !pass.ran()));
    assert_eq!(tracer.runs(), Vec::<String>::new());
    assert_eq!(fixture.read("out.txt")?, "new\n");
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    assert_eq!(fixture.learned(&fixture.id("", 1))?, None);

    let second = fixture.build(&tracer)?.report;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&second)?, lines(&["Update", "Copy"]));
    assert_eq!(second.passes.len(), 1);
    assert_eq!(second.settled_in(), 1);
    assert_eq!(changed_in(&fixture, &second, 1)?, NO_CHANGES);
    assert_eq!(fixture.read("out.txt")?, "new\n");

    // A build in which the program does not write the file keeps the order,
    // because the program is still the file's last writer.
    let third = fixture.build_vars(&tracer, &[("SKIP", "1")])?;
    assert_eq!(third.outcome, BuildOutcome::Succeeded);
    assert_eq!(order_headings(&third)?, lines(&["Update", "Copy"]));
    assert_eq!(third.settled_in(), 1);
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );
    let fourth = fixture.build_vars(&tracer, &[("SKIP", "1")])?;
    assert_eq!(order_headings(&fourth)?, lines(&["Update", "Copy"]));
    assert_eq!(fourth.settled_in(), 1);
    assert_eq!(tracer.runs(), Vec::<String>::new());
    Ok(())
}

/// A cached command whose input a later task's program changes runs again in the
/// next pass, and its reason names the input and the writing task's program, in
/// this build; a program write of an earlier build is named as such. The learned
/// order then runs the writer first.
#[test]
fn a_cached_command_runs_again_when_a_task_program_changes_its_input() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("in.txt", "old\n")?;
    let user = (
        "Use",
        "if env.caller(\"SKIP\", \"\") != \"1\":\n    run(\"tool\", \"read:in.txt\")",
    );
    fixture.kizz("", &[user])?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.runs(), lines(&["tool read:in.txt"]));

    fixture.kizz("", &[
        user,
        (
            "Update",
            "fs.write(\"in.txt\", env.caller(\"TEXT\", \"new\\n\"))",
        ),
    ])?;
    let second = fixture.build(&tracer)?.report;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&second), vec![
        lines(&["Use cached ok", "Update cached ok"]),
        lines(&["Use ran ok", "Update cached ok"]),
        lines(&["Use cached ok", "Update cached ok"]),
    ]);
    assert_eq!(second.settled_in(), 2);
    assert_eq!(changed_in(&fixture, &second, 1)?, vec![(
        "Update".to_owned(),
        lines(&["in.txt"])
    )]);
    assert_eq!(
        tracer.runs(),
        lines(&["tool read:in.txt", "tool read:in.txt"])
    );
    let input = only_input(&second, 2, "Use")?;
    assert_eq!(input.path, fixture.path("in.txt"));
    assert_eq!(input.self_inflicted, None);
    let Writer::ProgramThisBuild { task } = &input.writer else {
        return Err(format!("unexpected writer {:?}", input.writer).into());
    };
    assert!(is_task(task, "Update"), "{task:?}");
    assert_eq!(task.task, fixture.id("", 1));
    let render = Render {
        base: fixture.project.path().to_path_buf(),
        home: None,
        verbose: false,
    };
    let named = render.writer(&input.writer);
    assert!(
        named.starts_with("the program of kizz.md:") && named.ends_with(" (Update) in this build"),
        "{named}"
    );
    assert_eq!(
        fixture.learned(&fixture.id("", 0))?,
        Some(vec![fixture.id("", 1)])
    );

    // The learned order runs the writer first, and nothing runs.
    let third = fixture.build(&tracer)?.report;
    assert_eq!(order_headings(&third)?, lines(&["Update", "Use"]));
    assert_eq!(third.settled_in(), 1);
    assert_eq!(tracer.runs().len(), 2);

    // The program changes the file in a build that does not run the command; the
    // next build runs it, naming the program of that earlier build.
    let fourth = fixture.build_vars(&tracer, &[("SKIP", "1"), ("TEXT", "newer\n")])?;
    assert_eq!(fourth.outcome, BuildOutcome::Succeeded);
    assert_eq!(fourth.settled_in(), 1);
    assert_eq!(tracer.runs().len(), 2);
    let fifth = fixture.build_vars(&tracer, &[("TEXT", "newer\n")])?;
    assert_eq!(fifth.settled_in(), 1);
    assert_eq!(tracer.runs().len(), 3);
    let input = only_input(&fifth, 1, "Use")?;
    assert_eq!(input.path, fixture.path("in.txt"));
    assert_eq!(input.self_inflicted, None);
    assert!(
        matches!(&input.writer, Writer::ProgramEarlierBuild { task } if is_task(task, "Update")),
        "{:?}",
        input.writer
    );
    let named = render.writer(&input.writer);
    assert!(named.ends_with(" (Update) in an earlier build"), "{named}");
    Ok(())
}

/// A program write that leaves its file as it was is no work and adds no pass.
#[test]
fn a_program_write_that_changes_nothing_adds_no_pass() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("same.txt", "same\n")?;
    fixture.kizz("", &[
        ("Same", "fs.write(\"same.txt\", \"same\\n\")"),
        ("Json", "fs.write_json(\"same.json\", {\"a\": 1})"),
    ])?;
    fixture.write("same.json", "{\n  \"a\": 1\n}\n")?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(report.passes.len(), 1);
    assert_eq!(report.settled_in(), 1);
    assert_eq!(changed_in(&fixture, &report, 1)?, NO_CHANGES);
    assert!(report.passes.iter().all(|pass| !pass.did_work()));
    Ok(())
}

/// A program that writes different text to a file it reads, on every pass, leaves
/// the same task unsettled in pass 3 as in pass 2, so the build stops by the early
/// stop, and the outcome names the file with that task's program as its writer.
#[test]
fn a_program_that_keeps_changing_a_file_stops_when_the_same_task_stays_unsettled() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("count.txt", "")?;
    fixture.kizz("", &[(
        "Count",
        "fs.write(\"count.txt\", fs.read(\"count.txt\") + \"+\")",
    )])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(report.passes.len(), 3);
    assert_eq!(report.settled_in(), 3);
    assert_eq!(fixture.read("count.txt")?, "+++");
    let BuildOutcome::NotSettled {
        stop,
        changing,
        written,
        worked,
    } = &report.outcome
    else {
        return Err(format!("unexpected outcome {:?}", report.outcome).into());
    };
    assert_eq!(*stop, Unsettled::Same {
        pass: 3,
        previous: 2
    });
    assert!(changing.is_empty(), "{changing:?}");
    let [write] = written.as_slice() else {
        return Err(format!("unexpected writes {written:?}").into());
    };
    assert_eq!(write.path, fixture.path("count.txt"));
    assert!(is_task(&write.writer, "Count"), "{write:?}");
    assert_eq!(write.writer.task, fixture.id("", 0));
    let worked: Vec<Option<&str>> = worked.iter().map(|task| task.heading.as_deref()).collect();
    assert_eq!(worked, vec![Some("Count")]);
    Ok(())
}

/// An unchecked step as the tests compare it: the heading of its task, its
/// command, how it ended, whether the build ran a command under its step key, and
/// whether its result came from the cache.
type Unchecked = (Option<String>, String, Termination, bool, bool);

/// The unchecked steps `steps`, as the tests compare them.
fn unchecked_steps(steps: &[UncheckedStep]) -> Vec<Unchecked> {
    steps
        .iter()
        .map(|step| {
            (
                step.task.heading.clone(),
                step.exit.command(),
                step.exit.termination,
                step.ran,
                step.exit.cached,
            )
        })
        .collect()
}

/// The number of unchecked steps of each task run of `report`, pass by pass.
fn unchecked_per_run(report: &BuildReport) -> Vec<Vec<usize>> {
    report
        .passes
        .iter()
        .map(|pass| {
            pass.tasks
                .iter()
                .map(|result| result.unchecked.len())
                .collect()
        })
        .collect()
}

/// A superseded result never warns (the final-state rule): `Use`, earlier in the
/// default order, fails unchecked in pass 1, because `Make` has not yet written
/// its input, and succeeds in pass 2; `Switch` fails unchecked in pass 1, and its
/// run in pass 2 no longer makes that command. Neither leaves a standing unchecked
/// exit, with or without `--fail-unchecked`; with the option their pass-1 runs
/// fail, and the build still succeeds, because its final pass decides.
#[test]
fn a_superseded_unchecked_exit_never_stands() -> TestResult {
    for fail in [false, true] {
        let fixture = Fixture::new()?;
        fixture.kizz("", &[
            ("Use", "run(\"tool\", \"need:out.txt\")"),
            (
                "Switch",
                "if fs.exists(\"flag.txt\"):\n    run(\"tool\", \"ok\")\nelse:\n    \
                 run(\"tool\", \"need:flag.txt\")",
            ),
            (
                "Make",
                "run(\"tool\", \"write:out.txt=made\")\nfs.write(\"flag.txt\", \"set\\n\")",
            ),
        ])?;
        let tracer = FakeTracer::default();
        let report = fixture.build_unchecked(&tracer, fail)?;
        let first = if fail { "failed" } else { "ok" };
        let use_line = format!("Use ran {first}");
        let switch_line = format!("Switch ran {first}");
        assert_eq!(passes(&report), [
            lines(&[use_line.as_str(), switch_line.as_str(), "Make ran ok"]),
            lines(&["Use ran ok", "Switch ran ok", "Make cached ok"]),
            lines(&["Use cached ok", "Switch cached ok", "Make cached ok"]),
        ]);
        assert_eq!(unchecked_per_run(&report), [
            vec![1, 1, 0],
            vec![0, 0, 0],
            vec![0, 0, 0]
        ]);
        assert_eq!(report.outcome, BuildOutcome::Succeeded, "fail: {fail}");
        let standing = report.unchecked();
        assert!(standing.is_empty(), "fail: {fail}: {standing:?}");
    }
    Ok(())
}

/// Exactly once, and again from the cache: `Ignore`, whose final result is
/// unchecked, in a first build that takes three passes, the final one included,
/// and reaches the step in each, gives exactly one standing unchecked exit, which
/// says that the build ran the command; the next build, which replays every step
/// from the cache, gives the same standing unchecked exit, which says that its
/// result came from the cache. `Check`, which reads `rc`, gives none.
#[test]
fn a_standing_unchecked_exit_stands_once_and_again_from_the_cache() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "Ignore",
            "run(\"tool\", \"need:absent.txt\")\nrun(\"tool\", \"read:in.txt\")",
        ),
        (
            "Check",
            "result = run(\"tool\", \"need:absent.txt\", \"checked\")\nif result.rc != 1:\n    \
             fail(\"unexpected\")",
        ),
        ("Make", "fs.write(\"in.txt\", \"in\\n\")"),
    ])?;
    let tracer = FakeTracer::default();

    let first = fixture.build_unchecked(&tracer, false)?;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&first), [
        lines(&["Ignore ran ok", "Check ran ok", "Make cached ok"]),
        lines(&["Ignore ran ok", "Check cached ok", "Make cached ok"]),
        lines(&["Ignore cached ok", "Check cached ok", "Make cached ok"]),
    ]);
    assert_eq!(
        unchecked_per_run(&first),
        [vec![1, 0, 0], vec![1, 0, 0], vec![1, 0, 0]],
        "every pass reaches the unchecked step"
    );
    let standing = first.unchecked();
    assert_eq!(unchecked_steps(&standing), [(
        Some("Ignore".to_owned()),
        "tool need:absent.txt".to_owned(),
        Termination::Exited(1),
        true,
        true,
    )]);
    let [step] = standing.as_slice() else {
        return Err(format!("unexpected steps {standing:?}").into());
    };
    assert_eq!(step.task.task, fixture.id("", 0));
    assert_eq!(step.exit.position, 0);
    let ran = tracer.runs().len();

    // The build learned that `Ignore` reads the file that `Make` writes, so `Make`
    // now runs first.
    let second = fixture.build_unchecked(&tracer, false)?;
    assert_eq!(second.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&second), [lines(&[
        "Make cached ok",
        "Ignore cached ok",
        "Check cached ok"
    ])]);
    assert_eq!(unchecked_steps(&second.unchecked()), [(
        Some("Ignore".to_owned()),
        "tool need:absent.txt".to_owned(),
        Termination::Exited(1),
        false,
        true,
    )]);
    assert_eq!(tracer.runs().len(), ran, "the second build ran nothing");
    Ok(())
}

/// A build that does not settle, and one that is interrupted, give no standing
/// unchecked exit, although their task runs left steps unchecked; the same report
/// with a settled outcome, built by hand, would give the final pass's.
#[test]
fn unsettled_and_interrupted_builds_have_no_standing_unchecked_exit() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("count.txt", "")?;
    fixture.kizz("", &[(
        "Count",
        "run(\"tool\", \"need:absent.txt\")\nfs.write(\"count.txt\", fs.read(\"count.txt\") + \
         \"+\")",
    )])?;
    let report = fixture.build_unchecked(&FakeTracer::default(), false)?;
    assert!(
        matches!(report.outcome, BuildOutcome::NotSettled { .. }),
        "{:?}",
        report.outcome
    );
    // One task that keeps working stops by the early stop, after pass 3.
    assert_eq!(unchecked_per_run(&report), [vec![1], vec![1], vec![1]]);
    assert!(report.unchecked().is_empty(), "{:?}", report.unchecked());
    let settled = BuildReport {
        outcome: BuildOutcome::Succeeded,
        ..report.clone()
    };
    assert_eq!(settled.unchecked().len(), 1);
    let failed = BuildReport {
        outcome: BuildOutcome::Failed {
            failures: Vec::new(),
        },
        ..report.clone()
    };
    assert_eq!(failed.unchecked().len(), 1);
    let interrupted = BuildReport {
        outcome: BuildOutcome::Interrupted,
        ..report
    };
    assert!(
        interrupted.unchecked().is_empty(),
        "{:?}",
        interrupted.unchecked()
    );

    // A build that the last command of its first task interrupts.
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "Stop",
            "run(\"tool\", \"need:absent.txt\")\nrun(\"tool\", \"interrupt\")",
        ),
        ("After", "run(\"tool\", \"need:absent.txt\", \"after\")"),
    ])?;
    let report = fixture.build_unchecked(&FakeTracer::default(), false)?;
    assert_eq!(report.outcome, BuildOutcome::Interrupted);
    assert_eq!(passes(&report), [lines(&["Stop ran ok"])]);
    assert_eq!(unchecked_per_run(&report), [vec![2]]);
    assert!(report.unchecked().is_empty(), "{:?}", report.unchecked());
    Ok(())
}

/// With `--fail-unchecked`, a task whose final run leaves a non-zero exit
/// unchecked fails when its program ends, with a failure that names the command,
/// and the build fails; a task that reads `rc` does not. In the first build the
/// command runs in pass 1 and its result comes from the cache in pass 2, which
/// ends the build; in the second build it comes from the cache and fails the same
/// way. Without the option, the same project builds, with the same standing
/// unchecked exit.
#[test]
fn fail_unchecked_fails_a_standing_unchecked_exit_and_the_build() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Ignore", "run(\"tool\", \"need:absent.txt\")"),
        (
            "Check",
            "result = run(\"tool\", \"need:absent.txt\", \"checked\")\nif result.rc != 1:\n    \
             fail(\"unexpected\")",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let expected_passes = [
        vec![
            lines(&["Ignore ran failed", "Check ran ok"]),
            lines(&["Ignore cached failed", "Check cached ok"]),
        ],
        vec![lines(&["Ignore cached failed", "Check cached ok"])],
    ];
    for expected in expected_passes {
        let report = fixture.build_unchecked(&tracer, true)?;
        assert_eq!(passes(&report), expected);
        let BuildOutcome::Failed { failures } = &report.outcome else {
            return Err(format!("unexpected outcome {:?}", report.outcome).into());
        };
        let [failed] = failures.as_slice() else {
            return Err(format!("unexpected failures {failures:?}").into());
        };
        assert_eq!(failed.task.heading.as_deref(), Some("Ignore"));
        let TaskFailure::Unchecked { exits, invoked } = &failed.failure else {
            return Err(format!("unexpected failure {:?}", failed.failure).into());
        };
        let commands: Vec<(String, Termination, bool)> = exits
            .iter()
            .map(|exit| (exit.command(), exit.termination, exit.cached))
            .collect();
        assert_eq!(commands, [(
            "tool need:absent.txt".to_owned(),
            Termination::Exited(1),
            true
        )]);
        assert_eq!(
            *invoked, "kizz build",
            "an engine without a command name is a build's"
        );
        let message = failed.failure.to_string();
        assert!(
            message.starts_with(
                "the task program left a non-zero exit unchecked, and `kizz build \
                 --fail-unchecked` makes that fail the task\n"
            ),
            "{message}"
        );
        assert!(
            message.contains("command `tool need:absent.txt`: exit code 1"),
            "{message}"
        );
        let standing = report.unchecked();
        assert_eq!(standing.len(), 1, "{standing:?}");
        assert!(
            !fixture.task_record(&fixture.id("", 0))?.succeeded,
            "the task record says that the run failed"
        );
        assert!(fixture.task_record(&fixture.id("", 1))?.succeeded);
    }
    assert_eq!(tracer.runs().len(), 2, "only the first build ran commands");
    let report = fixture.build_unchecked(&tracer, false)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let standing = report.unchecked();
    assert_eq!(standing.len(), 1, "{standing:?}");
    Ok(())
}

/// The task block of `info`, which follows `starlark`, under the heading `heading`;
/// its program inherits `PATH` and runs `tool` once for each of `args`.
fn block(
    heading: &str,
    info: &str,
    args: &[&str],
) -> String {
    let fence = format!("```starlark {info}");
    let mut block = [
        format!("## {heading}\n"),
        fence,
        "env.inherit(\"PATH\")\n".to_owned(),
    ]
    .join("\n");
    for arg in args {
        block.push_str("run(\"tool\", \"");
        block.push_str(arg);
        block.push_str("\")\n");
    }
    block.push_str("```\n");
    block
}

/// The report of `kizz why` for the whole project of `fixture`.
fn why_report(fixture: &Fixture) -> TestResult<WhyReport> {
    let store = fixture.store()?;
    let report = why(&store, fixture.project.path())?;
    store.close()?;
    Ok(report)
}

/// The stored reason of the step record of each step of the task with heading
/// `heading` in `report`, in order.
fn record_reasons(
    fixture: &Fixture,
    report: &WhyReport,
    heading: &str,
) -> TestResult<Vec<RunReason>> {
    let task = report
        .tasks
        .iter()
        .find(|task| task.record.heading.as_deref() == Some(heading))
        .ok_or("no such task in the report")?;
    let store = fixture.store()?;
    let mut reasons = Vec::new();
    for step in &task.steps {
        let record = store
            .read()?
            .get::<StepRecord>(&step.key)?
            .ok_or("no step record")?;
        reasons.push(record.reason);
    }
    store.close()?;
    Ok(reasons)
}

/// Every command of a task marked `cache=never` runs in each build, once per build,
/// with the reason that names the task option in its decision, its step record and
/// `kizz why`, while an unmarked task with the same command stays cached.
#[test]
fn every_command_of_a_cache_never_task_runs_in_each_build() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("in.txt", "input")?;
    fixture.write(
        "kizz.md",
        &format!(
            "# Tasks\n\n{}\n{}",
            block("Count", "count tags=[ci] cache=never", &[
                "read:in.txt",
                "read:other.txt"
            ]),
            block("Plain", "plain tags=[ci]", &["read:in.txt"])
        ),
    )?;
    let tracer = FakeTracer::default();
    let first = fixture.build(&tracer)?.report;
    assert_eq!(first.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        tracer.runs(),
        lines(&[
            "tool read:in.txt",
            "tool read:other.txt",
            "tool read:in.txt"
        ])
    );
    assert_eq!(
        passes(&first).last(),
        Some(&lines(&["Count cached ok", "Plain cached ok"]))
    );

    for (build, runs) in [(2, 5_usize), (3, 7)] {
        let report = fixture.build(&tracer)?.report;
        assert_eq!(report.outcome, BuildOutcome::Succeeded);
        assert_eq!(tracer.runs().len(), runs, "{build}");
        assert_eq!(
            summary(report.passes.first().ok_or("no pass")?),
            lines(&["Count ran ok", "Plain cached ok"])
        );
        let count = task_in(&report, 1, "Count")?;
        let never = Verdict::Ran(Explanation {
            reasons: vec![Reason::TaskCacheNever],
            repeated: Vec::new(),
        });
        let verdicts: Vec<&Verdict> = count.decisions.iter().map(|d| &d.verdict).collect();
        assert_eq!(verdicts, [&never, &never], "{build}");
        let render = Render {
            base: fixture.project.path().to_path_buf(),
            home: None,
            verbose: false,
        };
        assert_eq!(render.one_line(&never), "its task is marked `cache=never`");

        let report = why_report(&fixture)?;
        assert_eq!(record_reasons(&fixture, &report, "Count")?, [
            RunReason::TaskCacheNever,
            RunReason::TaskCacheNever
        ]);
        assert_eq!(record_reasons(&fixture, &report, "Plain")?, [
            RunReason::NeverRun
        ]);
        let text = render.why(&report);
        assert_eq!(
            text.matches("    ran because:\n      its task is marked `cache=never`\n")
                .count(),
            2,
            "{text}"
        );
    }
    Ok(())
}

/// A named task without targets is a task that `kizz build` never selects or runs,
/// and it draws no warning.
#[test]
fn a_named_task_without_targets_is_never_built() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "kizz.md",
        &format!(
            "# Tasks\n\n{}\n{}",
            block("Deploy", "deploy runnable", &["write:deployed.txt=yes"]),
            block("Check", "check tags=[ci]", &["read:in.txt"])
        ),
    )?;
    let project = load(fixture.project.path(), &WorkerPool::new()?)?;
    assert!(project.warnings.is_empty(), "{:?}", project.warnings);
    let named: Vec<(&str, usize)> = project
        .tasks
        .iter()
        .map(|task| (task.name.as_str(), task.targets.len()))
        .collect();
    assert_eq!(named, [("deploy", 0), ("check", 1)]);
    let selected: Vec<Option<String>> = fixture
        .tasks()?
        .into_iter()
        .map(|task| task.heading)
        .collect();
    assert_eq!(selected, [Some("Check".to_owned())]);

    let tracer = FakeTracer::default();
    for _ in 0..2 {
        let report = fixture.build(&tracer)?.report;
        assert_eq!(report.outcome, BuildOutcome::Succeeded);
        assert!(
            passes(&report)
                .iter()
                .flatten()
                .all(|task| task.starts_with("Check ")),
            "{:?}",
            passes(&report)
        );
    }
    assert_eq!(tracer.runs(), lines(&["tool read:in.txt"]));
    assert!(!fixture.path("deployed.txt").exists());
    Ok(())
}

/// Adding `name=` or `cache=never` to a block changes no step key: after `name=`,
/// the step is a cache hit, and after `cache=never` it runs because of the task
/// option, not because it never ran, under the same key.
#[test]
fn adding_task_options_changes_no_step_key() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("in.txt", "input")?;
    let tracer = FakeTracer::default();
    let mut keys = Vec::new();
    for (info, runs) in [
        ("count tags=[ci]", 1_usize),
        ("count tags=[ci] runnable", 1),
        ("count tags=[ci] runnable cache=never", 2),
    ] {
        fixture.write(
            "kizz.md",
            &format!("# Tasks\n\n{}", block("Count", info, &["read:in.txt"])),
        )?;
        let report = fixture.build(&tracer)?.report;
        assert_eq!(report.outcome, BuildOutcome::Succeeded, "{info}");
        assert_eq!(tracer.runs().len(), runs, "{info}");
        let report = why_report(&fixture)?;
        let task = report.tasks.first().ok_or("no task in the report")?;
        keys.extend(task.steps.iter().map(|step| step.key));
        if info.contains("cache=never") {
            assert_eq!(record_reasons(&fixture, &report, "Count")?, [
                RunReason::TaskCacheNever
            ]);
        }
    }
    assert_eq!(keys.len(), 3);
    assert!(
        keys.windows(2).all(|pair| pair.first() == pair.last()),
        "{keys:?}"
    );
    Ok(())
}

/// The message of the task failure of the task with heading `heading` in the build
/// that `report` reports, which must have failed with it.
fn failure_of(
    report: &BuildReport,
    heading: &str,
) -> TestResult<String> {
    let BuildOutcome::Failed { failures } = &report.outcome else {
        return Err(format!("the build did not fail: {:?}", report.outcome).into());
    };
    Ok(failures
        .iter()
        .find(|failed| failed.task.heading.as_deref() == Some(heading))
        .ok_or("the task did not fail")?
        .failure
        .to_string())
}

/// The project's `kizz.md` with the task `Bare` of target `ci`, whose `run("tool")`
/// has no `PATH`, because its program inherits nothing, then the blocks `others`.
fn bare_project(others: &[String]) -> String {
    let mut markdown =
        "# Tasks\n\n## Bare\n\n```starlark task-2 tags=[ci]\nrun(\"tool\")\n```\n".to_owned();
    for other in others {
        markdown.push('\n');
        markdown.push_str(other);
    }
    markdown
}

/// The error of the task `Bare` of [`bare_project`], as its task failure holds it
/// once: the runtime's prefix, then exactly the message of [`NoPathError`].
fn bare_error() -> String {
    let error = NoPathError {
        program: "tool".to_owned(),
    };
    format!("run(): {error}")
}

/// A task whose `run()` has a bare program name and no `PATH` fails before kizz
/// starts anything: it has no decision, so its run did no work, and the build of
/// that task alone ends after one pass, failed with that error, and not unsettled.
#[test]
fn a_run_without_path_fails_its_build_after_one_pass() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("kizz.md", &bare_project(&[]))?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert!(
        matches!(&report.outcome, BuildOutcome::Failed { failures } if failures.len() == 1),
        "{:?}",
        report.outcome
    );
    assert_eq!(passes(&report), vec![lines(&["Bare cached failed"])]);
    let bare = task_in(&report, 1, "Bare")?;
    assert_eq!(bare.decisions, Vec::new());
    assert!(!bare.ran() && !bare.did_work());
    assert_eq!(report.settled_in(), 1);
    let failure = failure_of(&report, "Bare")?;
    assert_eq!(failure.matches(&bare_error()).count(), 1, "{failure}");
    assert!(!failure.contains("run(): run():"), "{failure}");
    assert_eq!(tracer.runs(), Vec::<String>::new());
    Ok(())
}

/// With a second task whose command runs in the first pass, the build of a task
/// whose `run()` has no `PATH` ends after a second pass that runs nothing, failed
/// and not unsettled: the first task has no decision in either pass, and the tracer
/// got only the other task's request.
#[test]
fn a_run_without_path_does_not_keep_a_build_from_settling() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "kizz.md",
        &bare_project(&[block("Make", "make tags=[ci]", &["write:out.txt=made"])]),
    )?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert!(
        matches!(&report.outcome, BuildOutcome::Failed { failures } if failures.len() == 1),
        "{:?}",
        report.outcome
    );
    assert_eq!(passes(&report), vec![
        lines(&["Bare cached failed", "Make ran ok"]),
        lines(&["Bare cached failed", "Make cached ok"]),
    ]);
    for pass in [1, 2] {
        let bare = task_in(&report, pass, "Bare")?;
        assert_eq!(bare.decisions, Vec::new(), "pass {pass}");
        assert!(!bare.ran(), "pass {pass}");
    }
    assert_eq!(report.settled_in(), 1);
    let failure = failure_of(&report, "Bare")?;
    assert_eq!(failure.matches(&bare_error()).count(), 1, "{failure}");
    assert_eq!(tracer.runs(), lines(&["tool write:out.txt=made"]));
    Ok(())
}

/// A step whose request gets a tracer failure counts as a command that ran in the
/// first pass, with one request; the build keeps the failure, so the second pass,
/// which that run makes, returns it without a decision and without a new request,
/// for a step marked `always` too, which gets no cached decision. The build ends
/// failed with the tracer's error, not unsettled.
#[test]
fn a_tracer_failure_runs_once_per_build() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Broken", "run(\"tool\", \"tracer-fail\")"),
        (
            "Again",
            "run(\"tool\", \"tracer-fail\", \"again\", always = True)",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert!(
        matches!(&report.outcome, BuildOutcome::Failed { failures } if failures.len() == 2),
        "{:?}",
        report.outcome
    );
    assert_eq!(report.passes.len(), 2);
    for heading in ["Broken", "Again"] {
        let first = task_in(&report, 1, heading)?;
        let verdicts: Vec<&Verdict> = first.decisions.iter().map(|d| &d.verdict).collect();
        assert!(
            matches!(verdicts.as_slice(), [Verdict::Ran(_)]),
            "{heading}: {verdicts:?}"
        );
        let second = task_in(&report, 2, heading)?;
        assert_eq!(second.decisions, Vec::new(), "{heading}");
        let failure = failure_of(&report, heading)?;
        assert!(
            failure.contains(&format!("run(): tracer failure: {TRACER_FAILED}")),
            "{heading}: {failure}"
        );
    }
    assert_eq!(report.settled_in(), 1);
    assert_eq!(
        tracer.runs(),
        lines(&["tool tracer-fail", "tool tracer-fail again"])
    );
    Ok(())
}

/// Keeps the passes, the steps that start and end, and the task runs that end,
/// as text.
#[derive(Default)]
struct StepLog {
    /// What the build reported, in order.
    seen: Mutex<Vec<String>>,
}

impl StepLog {
    /// What the build reported, in order.
    fn seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Keep `line`.
    fn push(
        &self,
        line: String,
    ) {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

impl BuildEvents for StepLog {
    fn pass_started(
        &self,
        pass: usize,
    ) {
        self.push(format!("pass {pass}"));
    }

    fn step_started(
        &self,
        pass: usize,
        task: &TaskInfo,
        decision: &StepDecision,
    ) {
        self.push(format!(
            "pass {pass}: {} step {} started",
            task.heading.as_deref().unwrap_or("?"),
            decision.position
        ));
    }

    fn step_finished(
        &self,
        pass: usize,
        task: &TaskInfo,
        decision: &StepDecision,
        result: &Result<StepOutcome, StepError>,
    ) {
        self.push(format!(
            "pass {pass}: {} step {} ended {} {}",
            task.heading.as_deref().unwrap_or("?"),
            decision.position,
            if decision.duration_nanos.is_some() {
                "timed"
            } else {
                "no time"
            },
            if result.is_ok() { "ok" } else { "error" },
        ));
    }

    fn task_finished(
        &self,
        pass: usize,
        result: &TaskResult,
    ) {
        self.push(format!("pass {pass}: {}", describe(result)));
    }
}

/// A step that ran has the time its command took, and a cached step has none; a
/// step that runs again under the same key has, as its previous duration, the
/// duration that its first run recorded, and a step that never ran has none. A
/// task run's time covers the times of its steps.
#[test]
fn steps_that_ran_have_times_and_reruns_have_the_recorded_duration() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        ("Make", "run(\"tool\", \"write:out.txt=made\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(passes(&report), vec![
        lines(&["Use ran ok", "Make ran ok"]),
        lines(&["Use ran ok", "Make cached ok"]),
        lines(&["Use cached ok", "Make cached ok"]),
    ]);
    let step = |pass: usize, heading: &str| -> TestResult<StepDecision> {
        Ok(task_in(&report, pass, heading)?
            .decisions
            .first()
            .ok_or("no step")?
            .clone())
    };

    let first = step(1, "Use")?;
    let first_duration = first.duration_nanos.ok_or("the first run has no time")?;
    assert_eq!(first.previous_duration_nanos, None);
    assert!(step(1, "Make")?.duration_nanos.is_some());
    assert_eq!(step(1, "Make")?.previous_duration_nanos, None);

    // The consumer runs again under the same key, because its input appeared.
    let rerun = step(2, "Use")?;
    assert!(matches!(rerun.verdict, Verdict::Ran(_)), "{rerun:?}");
    assert!(rerun.duration_nanos.is_some());
    assert_eq!(rerun.previous_duration_nanos, Some(first_duration));

    let cached = step(2, "Make")?;
    assert_eq!(cached.verdict, Verdict::Cached);
    assert_eq!(cached.duration_nanos, None);
    assert_eq!(step(3, "Use")?.duration_nanos, None);

    for pass in &report.passes {
        for result in &pass.tasks {
            let steps: u64 = result
                .decisions
                .iter()
                .filter_map(|decision| decision.duration_nanos)
                .fold(0_u64, u64::saturating_add);
            assert!(result.duration_nanos >= steps, "{result:?}");
            assert_eq!(result.failed_step, None);
            assert_eq!(result.fetch_nanos.len(), result.fetches.len());
        }
    }
    Ok(())
}

/// In a two-pass build, every step that ran has one start and one end event, in
/// that order, after the events of the task before it and before the end of its
/// own task run; a cached step has no start event.
#[test]
fn steps_that_run_start_and_end_within_their_task_and_cached_steps_do_not_start() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Use", "run(\"tool\", \"read:out.txt\")"),
        (
            "Make",
            "run(\"tool\", \"write:out.txt=made\")\nrun(\"tool\", \"other\")",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let log = StepLog::default();
    let report = fixture
        .build_with(&tracer, Cancellation::new(), &log)?
        .report;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        log.seen(),
        lines(&[
            "pass 1",
            "pass 1: Use step 0 started",
            "pass 1: Use step 0 ended timed ok",
            "pass 1: Use ran ok",
            "pass 1: Make step 0 started",
            "pass 1: Make step 0 ended timed ok",
            "pass 1: Make step 1 started",
            "pass 1: Make step 1 ended timed ok",
            "pass 1: Make ran ok",
            "pass 2",
            "pass 2: Use step 0 started",
            "pass 2: Use step 0 ended timed ok",
            "pass 2: Use ran ok",
            "pass 2: Make cached ok",
            "pass 3",
            "pass 3: Use cached ok",
            "pass 3: Make cached ok",
        ])
    );
    Ok(())
}

/// An unexpected exit and an unchecked exit carry the working directory of their
/// `run()`, its `cwd=` included, and a task that a step failed names the position
/// of the failing `run()`: by an exit that `expect` does not accept, or by a
/// program that is not found, in every pass, from the cache too.
#[test]
fn failures_carry_the_working_directory_and_the_failing_step() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("sub/keep", "")?;
    fixture.kizz("", &[
        (
            "Fail",
            "run(\"tool\")\nrun(\"tool\", \"need:missing.txt\", cwd = \"sub\", expect = [0])",
        ),
        (
            "Ignore",
            "run(\"tool\", \"need:missing.txt\", cwd = \"sub\")\nrun(\"tool\", \
             \"need:missing.txt\")",
        ),
        (
            "Lost",
            "run(\"tool\")\nrun(\"tool\", \"two\")\nrun(\"nope\")",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert!(
        matches!(report.outcome, BuildOutcome::Failed { .. }),
        "{:?}",
        report.outcome
    );
    assert_eq!(report.passes.len(), 2);
    for pass in 1..=2 {
        let failed = task_in(&report, pass, "Fail")?;
        assert_eq!(failed.failed_step, Some(1), "pass {pass}");
        let Err(TaskFailure::UnexpectedExit { exit, .. }) = &failed.result else {
            return Err(format!("pass {pass}: {:?}", failed.result).into());
        };
        assert_eq!(exit.cwd.as_path(), fixture.path("sub"), "pass {pass}");
        assert_eq!(exit.termination, Termination::Exited(1));

        let lost = task_in(&report, pass, "Lost")?;
        assert_eq!(lost.failed_step, Some(2), "pass {pass}");
        assert!(
            matches!(lost.result, Err(TaskFailure::Program { .. })),
            "{:?}",
            lost.result
        );

        let ignored = task_in(&report, pass, "Ignore")?;
        assert_eq!(ignored.failed_step, None, "pass {pass}");
        let directories: Vec<(u32, PathBuf)> = ignored
            .unchecked
            .iter()
            .map(|step| (step.exit.position, step.exit.cwd.as_path().to_path_buf()))
            .collect();
        assert_eq!(
            directories,
            vec![
                (0, fixture.path("sub")),
                (1, fixture.project.path().to_path_buf())
            ],
            "pass {pass}"
        );
    }
    Ok(())
}

/// The stored step records of the fixture's cache, in key order.
fn step_records(fixture: &Fixture) -> TestResult<Vec<StepRecord>> {
    let store = fixture.store()?;
    let records = store.read()?.scan::<StepRecord>(&[])?;
    store.close()?;
    Ok(records.into_iter().map(|(_, record)| record).collect())
}

/// `print(..., debug=True)` enters no step key and no stored record: a build of a
/// task whose program prints with `debug = True` stores the same step record as
/// one with `debug = False`, but for the program hash, which follows the source
/// text, as any edit does; the step key derives from the program hash, the
/// record's specification and the occurrence.
#[test]
fn print_debug_enters_no_step_record() -> TestResult {
    let mut stored = Vec::new();
    for debug in ["True", "False"] {
        let fixture = Fixture::new()?;
        fixture.kizz("", &[(
            "Show",
            &format!("print(\"x\", debug = {debug})\nrun(\"tool\", \"one\")"),
        )])?;
        let tracer = FakeTracer::default();
        let report = fixture.build(&tracer)?.report;
        assert!(
            matches!(report.outcome, BuildOutcome::Succeeded),
            "{:?}",
            report.outcome
        );
        let records = step_records(&fixture)?;
        let [record] = records.as_slice() else {
            return Err(format!("{records:?}").into());
        };
        let mut spec = record.spec.clone();
        spec.program_hash = kizz_store::ContentHash([0; 32]);
        // The working directory and the caller's `PATH` differ by fixture.
        spec.cwd = PathBuf::new();
        spec.env.clear();
        stored.push(spec);
    }
    assert_eq!(stored.first(), stored.get(1), "{stored:?}");
    Ok(())
}

/// A write to a device is no output (the "last writers" item under "Database" in
/// the architecture): `Step`'s command and
/// `Program`'s `fs.write` write `/dev/null`, a character device, and `Read`,
/// earlier in the default order, reads it. The build settles after the pass that
/// ran the commands, because the program's write is no file change; no task is the
/// last writer of `/dev/null`, so `Read` learns no producer; and `Step`'s record
/// still holds the write among its observations.
#[test]
fn a_write_to_a_device_is_no_output() -> TestResult {
    let device = PathBuf::from("/dev/null");
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Read", "run(\"tool\", \"read:/dev/null\")"),
        ("Step", "run(\"tool\", \"write:/dev/null=x\")"),
        ("Program", "fs.write(\"/dev/null\", \"x\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(passes(&report), vec![
        lines(&["Read ran ok", "Step ran ok", "Program cached ok"]),
        lines(&["Read cached ok", "Step cached ok", "Program cached ok"]),
    ]);
    assert_eq!(report.settled_in(), 1);
    assert_eq!(changed_in(&fixture, &report, 1)?, NO_CHANGES);
    for index in 0..3 {
        assert_eq!(fixture.learned(&fixture.id("", index))?, None);
    }
    let store = fixture.store()?;
    let writers = store.read()?.scan::<LastWriter>(&[])?;
    store.close()?;
    assert!(
        writers.iter().all(|(key, _)| key.0 != device),
        "{writers:?}"
    );
    let written = step_records(&fixture)?.into_iter().any(|record| {
        record.observations.iter().any(|observation| {
            observation.path == device && observation.access.contains(AccessBits::WRITE)
        })
    });
    assert!(
        written,
        "no step record holds the write to {}",
        device.display()
    );
    Ok(())
}

/// The denial of the build outcome `outcome`, or an error for any other outcome.
fn denial_of(outcome: &BuildOutcome) -> TestResult<&kizz_core::StepDenial> {
    match outcome {
        BuildOutcome::Denied { denial } => Ok(denial),
        other => Err(format!("not denied: {other:?}").into()),
    }
}

/// A renderer with the project `base`.
fn render_in(base: &std::path::Path) -> Render {
    Render {
        base: base.to_path_buf(),
        home: None,
        verbose: false,
    }
}

/// A step whose command's network call the tracer denies stops the build: the
/// outcome is `Denied` with the step's command and rules, no later step of its
/// task and no later task starts, the step's status is `denied`, no learned order
/// is stored, and the run stores no record, so the older record of the key stays
/// as it was, and the next build runs the step again.
#[test]
fn a_denied_network_call_stops_the_build_and_stores_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "First",
            "run(\"tool\", \"read:flag.txt\", \"connect-if:flag.txt\")\nrun(\"tool\", \
             \"read:flag.txt\", \"write:never.txt=1\")",
        ),
        (
            "Second",
            "run(\"tool\", \"read:flag.txt\", \"write:second.txt=1\")",
        ),
    ])?;
    let tracer = FakeTracer::default();
    let quiet = fixture.build(&tracer)?.report;
    assert_eq!(quiet.outcome, BuildOutcome::Succeeded);
    let older = step_records(&fixture)?;
    assert_eq!(older.len(), 3, "{older:?}");
    fs::remove_file(fixture.path("never.txt"))?;
    fs::remove_file(fixture.path("second.txt"))?;
    let learned = fixture.learned(&fixture.id("", 1))?;

    // The flag makes every step run again, and the first one connect.
    fixture.write("flag.txt", "1")?;
    let before = tracer.runs().len();
    let report = fixture.build(&tracer)?.report;
    let denial = denial_of(&report.outcome)?;
    assert_eq!(denial.command, "tool read:flag.txt connect-if:flag.txt");
    assert_eq!(denial.rules, "network=False");
    assert_eq!(denial.position, 0);
    assert!(
        denial
            .task
            .as_ref()
            .is_some_and(|task| is_task(task, "First"))
    );
    assert_eq!(
        denial.denial.destination,
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], 9)))
    );
    assert_eq!(
        tracer.runs().get(before..),
        Some(&lines(&["tool read:flag.txt connect-if:flag.txt"])[..])
    );
    assert_eq!(passes(&report), vec![lines(&["First ran failed"])]);
    assert!(!fixture.path("never.txt").exists());
    assert!(!fixture.path("second.txt").exists());
    let first = task_in(&report, 1, "First")?;
    assert_eq!(first.failed_step, Some(0));
    assert_eq!(
        kizz_core::progress::task_status(&render_in(fixture.project.path()), first),
        "denied"
    );
    assert_eq!(
        kizz_core::progress::verdict(&report.outcome),
        "build failed"
    );
    let message = first
        .result
        .as_ref()
        .err()
        .ok_or("the task did not fail")?
        .to_string();
    assert!(
        message.contains("network call denied: connect to 127.0.0.1:9")
            && message.contains("the step's network rules: network=False"),
        "{message}"
    );
    assert_eq!(fixture.learned(&fixture.id("", 1))?, learned);
    // The denied run stored no record, and the older record of its key is
    // still there, unchanged.
    assert_eq!(step_records(&fixture)?, older);
    let store = fixture.store()?;
    let kept = store.read()?.get::<StepRecord>(&denial.key)?;
    store.close()?;
    assert!(
        kept.as_ref().is_some_and(|record| older.contains(record)),
        "{kept:?}"
    );

    // The next build runs the denied step again, since nothing was stored.
    let next = fixture.build(&tracer)?.report;
    assert!(denial_of(&next.outcome).is_ok());
    assert_eq!(
        tracer.runs().get(before..),
        Some(
            &lines(&[
                "tool read:flag.txt connect-if:flag.txt",
                "tool read:flag.txt connect-if:flag.txt"
            ])[..]
        )
    );
    Ok(())
}

/// A denial that comes with an interrupt is still a denial: the outcome is
/// `Denied`, never `Interrupted`.
#[test]
fn a_denial_wins_over_a_simultaneous_interrupt() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Net", "run(\"tool\", \"connect-interrupted\")"),
        ("Later", "run(\"tool\", \"write:later.txt=1\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    assert!(denial_of(&report.outcome).is_ok(), "{:?}", report.outcome);
    assert_eq!(tracer.runs(), lines(&["tool connect-interrupted"]));
    assert!(!fixture.path("later.txt").exists());
    Ok(())
}

/// Until the tracer enforces allow-lists, a step with a list of rules is as strict
/// as `network=False`: its command's IP call is denied, even to a listed
/// destination, the build stops, and the denial names the rules in full. The
/// rules name addresses only, since this engine has no resolver.
#[test]
fn a_step_with_rules_is_denied_like_network_false() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        (
            "Net",
            "run(\"tool\", \"connect\", network = [\"tcp:127.0.0.1:9\", \"UDP:127.0.0.2:53\"])",
        ),
        ("Later", "run(\"tool\", \"write:later.txt=1\")"),
    ])?;
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer)?.report;
    let denial = denial_of(&report.outcome)?;
    assert_eq!(denial.command, "tool connect");
    assert_eq!(
        denial.rules,
        "network=[\"TCP:127.0.0.1:9\", \"UDP:127.0.0.2:53\"]"
    );
    assert_eq!(tracer.runs(), lines(&["tool connect"]));
    assert!(!fixture.path("later.txt").exists());
    assert_eq!(step_records(&fixture)?, Vec::new());
    Ok(())
}

/// Build target `ci` of `fixture` with `tracer`, and return the report with the
/// number of connections that the step records list.
fn build_sockets(
    fixture: &Fixture,
    tracer: &FakeTracer,
) -> TestResult<(BuildReport, usize)> {
    let report = fixture.build(tracer)?.report;
    let recorded: usize = step_records(fixture)?
        .iter()
        .map(|record| record.connections.len())
        .sum();
    Ok((report, recorded))
}

/// Each traced step runs under its own `sockets`: a step without it, and a step
/// with only `network=True`, have their Unix socket connection refused softly,
/// so their records list none; a step whose list matches the socket, and a step
/// with `sockets=True`, connect and their records list it. Every result is
/// cached, and the next build runs nothing.
#[test]
fn each_step_runs_under_its_own_sockets_policy() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz("", &[
        ("Unset", "run(\"tool\", \"unix\")"),
        (
            "Network",
            "run(\"tool\", \"unix\", \"network\", network = True)",
        ),
        (
            "Listed",
            "run(\"tool\", \"unix\", \"listed\", sockets = [\"/run/*.sock\"])",
        ),
        (
            "Other",
            "run(\"tool\", \"unix\", \"other\", sockets = [\"/tmp/*.sock\"])",
        ),
        ("All", "run(\"tool\", \"unix\", \"all\", sockets = True)"),
    ])?;
    let tracer = FakeTracer::default();
    let (report, recorded) = build_sockets(&fixture, &tracer)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        tracer.refused(),
        lines(&["tool unix", "tool unix network", "tool unix other",])
    );
    assert_eq!(recorded, 2);
    let records = step_records(&fixture)?;
    assert!(
        records.iter().all(|record| {
            record.connections.iter().all(|connection| {
                *connection
                    == kizz_store::Connection::UnixPath {
                        path: PathBuf::from("/run/fake.sock"),
                        resolved: None,
                    }
            })
        }),
        "{records:?}"
    );

    // Every result was cached: the next build runs nothing.
    let before = tracer.runs().len();
    let (again, _) = build_sockets(&fixture, &tracer)?;
    assert_eq!(again.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.runs().len(), before);
    Ok(())
}
