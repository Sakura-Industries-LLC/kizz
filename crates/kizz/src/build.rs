// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `kizz build` command: build the tasks that a target expression selects in the
//! current directory and below, with the Linux tracer ("Command line", "Order of
//! execution", "Failure and interruption", "Lock file", "Cache clones").
//!
//! Without a target, the command lists the available targets and exits with
//! [`USAGE_ERROR`]. Otherwise it starts a session on a private clone of the cache
//! database (the `session` module): it takes the cache lock only to recover the clones
//! that crashed runs left and to clone the database, saying what it waits for while
//! another process holds it; discovers and selects the tasks; and runs the build of
//! `kizz_core` with the Linux tracer, which only this binary wires in, against the
//! clone. At the end it closes the clone's database, takes the cache lock again,
//! merges the clone into the cache, and releases and deletes the lock file; a merge
//! that fails prints a notice and leaves the exit status as the build's own.
//!
//! Output ("Output of a build", [`kizz_core::progress`]): when a run of a task that
//! ran ends, its task line, `task  file:line  [pass N]  status  OK|FAIL  time`,
//! then one line for each fetch that changed files and each step that ran; a task
//! that never ran is fully cached, and one line after the last progress line counts
//! those, `ok: N tasks unchanged  T`; with `--verbose`, each fully cached task has
//! its `unchanged` line in its place, and each cached step of a task that ran has
//! its line. With `--explain`, each pass after the first starts with a line that
//! says what the pass before did, each step that ran and each cached step the first
//! time the build reaches it has its line with its full reasons under it, and every
//! fetch, remote modules included, gets its full decision the first time the build
//! reaches it, unchanged ones included. A failure is held: while the build runs,
//! only `FAIL` on the task and step lines shows it. When the build ends, after the
//! `ok:` line, each task failing then has one block on standard output, in the
//! order the tasks failed in the last pass ([`progress::failure_block`]): its
//! command, working directory, how it ended, the paths it looked for and did not
//! find, its `print()` lines, the last 40 lines of its output with a pointer to
//! `kizz why file:line`, and the Starlark error; a task that failed and passed
//! later has none, and counts as an intermediate failure. A build that does not
//! settle says why in the same place, on standard output. The final line,
//! `VERDICT: T tasks, F failed, R ran, C cached[; intermediate failures: N]  time`,
//! is the last line of standard output. Warnings are held too: none is printed while
//! the build runs. When the build ends, after the failure blocks and before the final
//! line, on standard output, each warning that belongs to no task is printed whole,
//! `warning: <message>`: the discovery warnings and a target expression that selects
//! no task. Then one line for each kind of warning that occurred, in the fixed order
//! of [`WarningKind`], with its count, the `file:line` of the first task of that kind
//! and a pointer to `kizz why` ([`warning_line`]):
//! `warning: <N> <kind text>; first: <file:line>; details: kizz why <file:line>`.
//! With `--verbose`, every warning of the kind follows its line whole, indented by
//! two spaces. No warning is repeated after the build.
//!
//! The kinds, in order: unchecked non-zero exits; network or socket connections;
//! steps with DNS lookups refused, under `network = False`;
//! self-inflicted reruns, steps that re-ran in consecutive builds for the same
//! self-inflicted reason; commands traced incompletely, such as by a system call
//! that kizz cannot trace; files changed by something else during a run, after the
//! command read them; system calls the tracer does not know, once per step and
//! build, whose whole warning says whether the result was cached and, without
//! `--cache-unknown-syscalls`, that the command runs again on the next build; fetch
//! warnings: a stored copy that the `"warn"` failure policy used because upstream
//! gave no answer, and the other notices of fetches and remote `load()`s (a
//! destination used unverified offline, a mirror file overwritten, a vendored file
//! that does not match, a fragment option that took its built-in default); and
//! remote modules whose content changed since the previous build. A connection
//! warning, once per step and build, names each address or socket, says that kizz
//! cannot see what came back and that the result is still cached, and that
//! `network = True` acknowledges it. A command that rewrote its own input gets no
//! warning, because its reason says so, and a cache hit warns about none of these.
//! A refused lookups warning, once per step and build, names the command and each
//! name it looked up, and says that its result is still cached; a refused
//! unlisted name under a list of rules gives no warning.
//!
//! A build never streams ("No streaming in a build"): no command's output is echoed
//! live, whatever `stream` says. The lines that `print()` prints are held with the
//! task's run, for its failure block. With `--verbose`, a step that starts prints
//! `task  step N  command  started`; its step line, the names its command looked
//! up and the calls the tracer refused softly ([`progress::lookup_lines`]), and
//! its captured output, each line prefixed with `task: `, follow when it ends,
//! once kizz knows whether it failed: when the next step starts or the run ends.
//! Then the run's `print()` lines, and its task line, then its other lines. A
//! fully cached task's
//! `unchanged` line, under `--verbose`, follows the `print()` lines of its latest
//! run. A `print(..., debug=True)` line
//! goes to standard error at once, in every pass, as `<task>  <file>:<line>  pass N:
//! <text>`, and is never held ([`PrintSink::debug_line`]).
//!
//! Terminal handling ([`ui::Screen`]): lines are styled when the color policy says
//! so, and on a terminal their time field is right-aligned to its width. When
//! standard output is a terminal, each step that starts draws the live status line
//! `running <task>: <command>`, which the next line printed erases; piped output
//! never has it.
//!
//! Machine format ([`kizz_core::records`]): `--json` writes the build's records,
//! JSON Lines, to standard output in place of the text, with no banner, no status
//! line and no color; `--output=FILE` writes the same records into FILE in
//! place when it exists, or to a new file renamed to FILE, when the build ends,
//! whether it succeeded, failed, did not settle or was interrupted, while standard output
//! keeps the text; both together write them to both. The records come from the
//! same [`BuildReport`], counts and held failures and warnings as the text. An
//! `--output` that names a directory or a file in a directory that does not exist
//! is a usage error, checked before the cache lock is taken. A file that cannot be
//! written is an error, and a build that otherwise succeeded then exits with
//! [`USAGE_ERROR`].
//!
//! Once the build settles, a step whose non-zero exit or signal its task program
//! left unchecked, with no `expect` and without reading `rc` or `signal` or
//! encoding the result, gets a warning, which names the task, the command and how
//! it ended ("Exit codes and failure"). Only the results that stand warn, each
//! task's latest run in the build ([`BuildReport::unchecked`]), so a result that a
//! later pass replaced never warns. A warning says that the result came from the
//! cache only when the build ran no command under the step's key, so a result
//! replayed from the cache of an earlier build warns again with that note. A build
//! that does not settle, or that is interrupted, warns about no unchecked exit.
//! With `--fail-unchecked`, such a task fails when its program ends, and its
//! failure block lists each unchecked command, its exit status and its captured
//! output. `kizz run` without `--quiet` prints its warnings as they come, on
//! standard error, and repeats them in a summary.
//!
//! Preload file ([`kizz_core::preload`]): against its clone, the build reads
//! the run directory's `.kizz.json` and uses the list for the current target
//! expression to order selected tasks whose dependencies are unknown to that
//! expression's cache. Errors in the file produce warnings.
//!
//! After a successful build with selected tasks, kizz saves a list derived from
//! the cache's learned dependencies for that expression. Other expressions keep
//! their saved lists. `--no-preload` disables reading hints for scheduling and
//! `--no-save-preload` disables writes. A failed save gives a warning.
//!
//! Exit status: 0 on success, [`TASK_FAILED`] when a task fails or the build does not
//! settle, [`USAGE_ERROR`] for usage and configuration errors and for a cache that
//! cannot be used, and [`INTERRUPTED`] when interrupted. On Ctrl-C (`SIGINT`) the
//! build starts nothing new, and the tracer interrupts the running command, which
//! receives `SIGINT` exactly once, and kills whatever of it still runs 2 seconds
//! later; its result is not cached, however it ends. Kizz then closes the clone's
//! database, merges it into the cache under the lock, which it then releases and
//! deletes, and exits with [`INTERRUPTED`].
//!
//! Threads ("Kizz never panics"): the thread that handles Ctrl-C starts through
//! `kizz_threads`, which waits and retries while the system cannot start a thread for
//! the moment; when it still cannot start, kizz prints the error, which names the
//! thread and the system's error, merges its clone, releases and deletes the lock
//! file, and exits with
//! [`USAGE_ERROR`]. Discovery and the build's parallel work run on one
//! [`WorkerPool`], whose workers start the same way; a pool that cannot start is an
//! error with the same status. A thread of a command's tracer that cannot start fails
//! that command's step, and so its task.
//!
//! Other calls that could panic ("Kizz never panics"): the delivery of Ctrl-C is
//! made only for a signal that `signal_hook` accepts, which `Signals::new` would
//! otherwise answer with a panic, and its thread looks for signals with
//! `Signals::pending`, never with `Signals::forever`, whose iterator panics when
//! reading the delivery fails. What the build printed so far lives in `Cell`s, never
//! in `RefCell`s, whose borrows panic. Engine state that stays locked when the
//! warnings are read is an error that kizz prints once, and the build then exits
//! with [`USAGE_ERROR`] instead of success. Every line goes through the `ui`
//! helpers, which drop a write that fails.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::c_int,
    fs, io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use kizz_core::{
    BuildEvents, BuildOutcome, BuildReport, ChangingInput, Detail, Engine, Entry, FailedTask,
    FileReason, Found, LoadError, LoadNotice, PRELOAD_FILE_NAME, Pass, PrintSink, ProgramWrite,
    Project, Render, RunReport, StepConnections, StepDecision, StepError, StepLookupsRefused,
    StepOutcome, TargetExpr, TaskFailure, TaskInfo, TaskResult, UncheckedStep, UnknownCalls,
    Unsettled, Warning, WorkerPool, build_scoped, cache_knowledge, detail_lines, identities, load,
    order_to_write, preload,
    progress::{self, BuildCounts, LineKind},
    records::{self, BuildFacts, Record, WarningGroup},
    task_id, task_label,
    why::{lookup_note, omitted_text},
};
use kizz_store::{
    NotCachedReason, StepKey, StepRecord, Store, TaskId, Verdict, cache_dir_from_env,
    system_call_numbers,
};
use kizz_threads::{LockError, StartError};
use kizz_trace::{AbsolutePath, Cancellation, CapturedOutput, StdioEcho};
use kizz_trace_linux::LinuxTracer;
use signal_hook::{
    consts::{FORBIDDEN, SIGINT},
    iterator::{Handle, Signals},
};

use crate::{
    cli::{INTERRUPTED, TASK_FAILED, USAGE_ERROR},
    execute::{checked_output, replace},
    fetchers,
    resolvers::{ResolverSet, with_resolver_set},
    session,
    signals::InteractiveSignals,
    ui,
};

/// What `kizz build` prints beyond the lines of the tasks that ran.
#[derive(Debug, Clone)]
pub(crate) struct Options {
    /// Print the full reason for every command, cached ones included.
    pub explain: bool,
    /// List the fully cached tasks and the cached steps of tasks that ran, and show
    /// environment values in reasons.
    pub verbose: bool,
    /// What the engine does beyond the defaults.
    pub engine: EngineOptions,
}

/// The `kizz build` options that change what the engine does: none is in any
/// step key or record.
#[derive(Clone)]
pub(crate) struct EngineOptions {
    /// Cache the results of commands that made system calls that the tracer does
    /// not know, `--cache-unknown-syscalls`.
    pub cache_unknown_syscalls: bool,
    /// Fail a task whose program leaves a non-zero exit unchecked,
    /// `--fail-unchecked`.
    pub fail_unchecked: bool,
    /// Never check upstream for kizz's own fetches, and use what the fetch store
    /// holds, `--offline`.
    pub offline: bool,
    /// The resolvers of the engine's name lookups, from `--dns-server` and
    /// `KIZZ_DNS_SERVERS` ([`crate::resolvers`]); none starts until the engine
    /// asks for them. The set also gives the nameservers of `/etc/resolv.conf`,
    /// the system's DNS servers of each traced command's DNS endpoint, which no
    /// allow-list holds.
    pub resolvers: Arc<dyn ResolverSet>,
}

impl std::fmt::Debug for EngineOptions {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        formatter
            .debug_struct("EngineOptions")
            .field("cache_unknown_syscalls", &self.cache_unknown_syscalls)
            .field("fail_unchecked", &self.fail_unchecked)
            .field("offline", &self.offline)
            .finish_non_exhaustive()
    }
}

/// Where `kizz build` writes its records ("Machine format",
/// [`kizz_core::records`]): standard output with `--json`, and a file with
/// `--output`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Records {
    /// Write the records to standard output in place of the text, `--json`.
    pub json: bool,
    /// The file that the records are written to when the build ends, `--output`, if any.
    pub output: Option<PathBuf>,
}

/// What `kizz build` does with `.kizz.json`, and how many passes it may
/// take: none of it is in a step key, a program hash or a record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Preload {
    /// Read the file for the build order and report its warnings; off with
    /// `--no-preload`.
    pub read: bool,
    /// Save the file after a build that succeeded; off with `--no-save-preload`.
    pub save: bool,
    /// The pass limit, `--max-passes`, in place of the default one.
    pub max_passes: Option<NonZeroUsize>,
}

/// Where the records of a build go once its options are checked: standard
/// output, a file whose path is absolute, or both, with the target expression
/// that the `build` record names.
#[derive(Debug, Clone)]
struct RecordSink {
    /// The target expression, as given.
    targets: String,
    /// Whether standard output holds the records.
    json: bool,
    /// The absolute path of the file that the records are written to, if any.
    file: Option<PathBuf>,
}

/// Build the tasks that `tags` selects under the current directory, and return
/// the exit status.
pub(crate) fn run(
    tags: &[String],
    options: Options,
    records: &Records,
    preload: Preload,
) -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            return failure(&format!("cannot read the current directory: {error}"));
        },
    };
    // `--output` is checked before the cache lock is taken, so a usage error never
    // waits for another process.
    let file = match records
        .output
        .as_ref()
        .map(|output| checked_output(&cwd, output))
    {
        Some(Ok(file)) => Some(file),
        Some(Err(message)) => return failure(&message),
        None => None,
    };
    if tags.is_empty() {
        return missing_target(&cwd);
    }
    let expression = match TargetExpr::from_tags(tags) {
        Ok(expression) => expression,
        Err(error) => return failure(&error.to_string()),
    };
    let sink = (records.json || file.is_some()).then(|| {
        RecordSink {
            targets: expression.to_string(),
            json: records.json,
            file,
        }
    });
    let cache = match cache_dir_from_env() {
        Ok(cache) => cache,
        Err(error) => return failure(&error.to_string()),
    };
    let session = match session::start(&cache) {
        Ok(session) => session,
        Err(message) => return failure(&message),
    };
    // From here on, Ctrl-C cancels the build instead of killing kizz, so kizz can
    // close the clone's database and merge it into the cache. The tracer forwards
    // the interrupt to the running command, which runs in a process group of its
    // own, so a terminal's Ctrl-C reaches it only this way; another Ctrl-C sets the
    // same flag again and sends nothing more.
    let signals = match interrupt_signals(SIGINT) {
        Ok(signals) => signals,
        Err(error) => {
            ui::print_error(&format!("cannot handle Ctrl-C: {error}"));
            return ExitCode::from(session.end(USAGE_ERROR));
        },
    };
    let cancel = Cancellation::new();
    // When the signal thread cannot start, the build never runs: the session still
    // ends, so its clone is merged and deleted, and kizz exits with
    // [`USAGE_ERROR`], its status for its own errors.
    let mut pending = Some(session);
    let status = match with_interrupts(signals, &cancel, || {
        pending.take().map_or(USAGE_ERROR, |session| {
            let status = build_selected(
                session.store(),
                &cwd,
                &expression,
                options,
                preload,
                sink.as_ref(),
                &cancel,
            );
            session.end(status)
        })
    }) {
        Ok(status) => status,
        Err(error) => {
            ui::print_error(&error.to_string());
            pending
                .take()
                .map_or(USAGE_ERROR, |session| session.end(USAGE_ERROR))
        },
    };
    ExitCode::from(status)
}

/// The largest signal number, plus one, that `signal_hook`'s delivery accepts: its
/// `Handle::add_signal` panics at or above it. `kizz execute` checks its signals
/// against it too.
pub(crate) const SIGNAL_LIMIT: c_int = 128;

/// How long the thread that handles Ctrl-C, or the one of `kizz execute` that
/// forwards signals, sleeps between its looks for signals.
pub(crate) const SIGNAL_POLL: Duration = Duration::from_millis(20);

/// A delivery of `signal`, or the error of a signal that cannot be handled.
///
/// `Signals::new` "panics" "if the given signal is forbidden" or "if the signal
/// number is negative or larger than internal limit" (`signal_hook`'s documentation
/// of `Handle::add_signal`, whose restrictions `Signals::new` shares), so this
/// refuses such a signal first, with an error, and calls `Signals::new` only for
/// one that it accepts ("Kizz never panics").
///
/// # Errors
///
/// A message for a signal that `signal_hook` would panic on, or the error of
/// `Signals::new`.
pub(crate) fn interrupt_signals(signal: c_int) -> Result<Signals, String> {
    if signal <= 0 || signal >= SIGNAL_LIMIT || FORBIDDEN.contains(&signal) {
        return Err(format!("signal {signal} cannot be handled"));
    }
    Signals::new([signal]).map_err(|error| error.to_string())
}

/// [`with_interrupts_unless`] with no command marked interactive, as in every
/// build: each signal that `signals` delivers cancels `cancel`.
///
/// # Errors
///
/// The error of a signal thread that cannot start, as
/// [`with_interrupts_unless`] says.
pub(crate) fn with_interrupts<T>(
    signals: Signals,
    cancel: &Cancellation,
    work: impl FnOnce() -> T,
) -> Result<T, StartError> {
    with_interrupts_unless(signals, cancel, &InteractiveSignals::new(), work)
}

/// Run `work` while a thread cancels `cancel` at each signal that `signals`
/// delivers, unless `interactive` says that it belongs to a command marked
/// interactive of `kizz run` ([`InteractiveSignals::takes_interrupt`]), and return
/// what `work` returns.
///
/// The thread starts through `kizz_threads`, which waits and retries while the
/// system cannot start a thread for the moment. When it still cannot start, `work`
/// never runs and is dropped, and the error names the thread and the system's error.
///
/// The thread looks for signals with `Signals::pending`, which never blocks and
/// cannot panic, every [`SIGNAL_POLL`], until the delivery is closed; it does not
/// use `Signals::forever` or `Signals::wait`, whose code panics with "Unexpected
/// error" when reading the delivery fails. The scope that runs it waits for it
/// before it returns, also when `work` panics. A [`CloseOnDrop`] therefore closes
/// the delivery whichever way `work` ends, and the thread ends at its next look.
pub(crate) fn with_interrupts_unless<T>(
    signals: Signals,
    cancel: &Cancellation,
    interactive: &InteractiveSignals,
    work: impl FnOnce() -> T,
) -> Result<T, StartError> {
    let handle = signals.handle();
    thread::scope(|scope| {
        let _close = CloseOnDrop(handle);
        let watcher = cancel.clone();
        kizz_threads::spawn_scoped(
            scope,
            "kizz-signals",
            "the thread that handles Ctrl-C",
            move || {
                let mut signals = signals;
                while !signals.is_closed() {
                    for _signal in signals.pending() {
                        if interactive.takes_interrupt() {
                            watcher.cancel();
                        }
                    }
                    thread::sleep(SIGNAL_POLL);
                }
            },
        )?;
        Ok(work())
    })
}

/// Closes a signal delivery when dropped, which ends the thread that looks for its
/// signals; dropped at the end of [`with_interrupts`]'s scope, and while a panic
/// unwinds out of it, before the scope waits for that thread. `kizz execute` uses
/// it the same way.
pub(crate) struct CloseOnDrop(pub(crate) Handle);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// `status`, or [`USAGE_ERROR`] in place of success, after an error in using the
/// cache.
pub(crate) const fn worse(status: u8) -> u8 {
    if status == 0 { USAGE_ERROR } else { status }
}

/// Discover the tasks under `cwd`, select those of `expression`, and build them with
/// `store`, writing the build's records to `sink`, if any; return the exit status.
fn build_selected(
    store: &Store,
    cwd: &Path,
    expression: &TargetExpr,
    options: Options,
    preload: Preload,
    sink: Option<&RecordSink>,
    cancel: &Cancellation,
) -> u8 {
    let Some(pool) = worker_pool() else {
        return USAGE_ERROR;
    };
    let Some(project) = load_project(cwd, &pool) else {
        return USAGE_ERROR;
    };
    // Warnings that belong to no task are held, and printed whole when the build
    // ends, before the line of each kind.
    let mut loose: Vec<String> = project.warnings.iter().map(ToString::to_string).collect();
    let mut found = if preload.read {
        read_preload(cwd, &mut loose)
    } else {
        Found::Absent
    };
    let selected = expression.select(&project.tasks);
    let targets = expression.to_string();
    let ids = identities(&project.tasks);
    let preload_edges = preload_edges(&found, &targets, &project, &ids, &selected);
    if selected.is_empty() {
        loose.push(format!(
            "`{expression}` selects no task under `.`; {}",
            available_targets(&project)
        ));
    }
    let Some(tasks) = selected_tasks(&selected, &loose) else {
        return USAGE_ERROR;
    };
    let home = env::var_os(kizz_store::location::HOME)
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    let caller: BTreeMap<String, String> = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let tracer = LinuxTracer::new();
    // The options move into the output below, while the engine borrows the set.
    let resolvers = Arc::clone(&options.engine.resolvers);
    let engine = Engine::new(
        &tracer,
        store,
        &StdioEcho,
        cancel.clone(),
        home.as_deref()
            .and_then(|home| AbsolutePath::new(home).ok()),
        &pool,
    )
    .with_run_directory(cwd)
    .with_cache_unknown_system_calls(options.engine.cache_unknown_syscalls)
    .with_fail_unchecked(options.engine.fail_unchecked)
    .with_offline(options.engine.offline)
    .with_fetchers(fetchers::registry(&caller, &store.fetch_files().git_dir()))
    .with_refused_sockets(crate::environment::refused_sockets_from_environment());
    let engine = with_resolver_set(engine, &*resolvers);
    let output = Output::new(
        Render {
            base: cwd.to_path_buf(),
            home,
            verbose: options.verbose,
        },
        options,
        &engine,
        store,
        Vec::new(),
        "kizz build",
    )
    .holding_warnings(loose)
    .with_records(sink.map(|sink| sink.targets.clone()));
    match build_scoped(
        &engine,
        &tasks,
        &preload_edges,
        preload.max_passes,
        &caller,
        &output,
        &output,
        Some(&targets),
    ) {
        Ok(report) => {
            if report.outcome == BuildOutcome::Succeeded && preload.save && !tasks.is_empty() {
                // With `--no-preload`, the file is read now only to compare and to
                // preserve, and nothing about it is reported.
                if !preload.read {
                    found = read_preload(cwd, &mut Vec::new());
                }
                let selected: Vec<_> = selected.iter().map(|task| task.task).collect();
                if let Some(warning) = save_preload(store, cwd, &selected, &ids, &found, &targets) {
                    output.hold_loose(warning);
                }
            }
            let status = output.finish(&report);
            match sink {
                Some(sink) => write_records(sink, &output.take_records(), status),
                None => status,
            }
        },
        Err(error) => {
            ui::print_error(&format!("cannot use the cache: {error}"));
            output.print_held_warnings();
            USAGE_ERROR
        },
    }
}

/// Convert the selected tasks, reporting held warnings if any task is invalid.
fn selected_tasks(
    selected: &[kizz_core::Selected<'_>],
    loose: &[String],
) -> Option<Vec<TaskInfo>> {
    let tasks: Result<Vec<_>, _> = selected
        .iter()
        .map(|chosen| TaskInfo::new(chosen.task, &chosen.selected))
        .collect();
    match tasks {
        Ok(tasks) => Some(tasks),
        Err(error) => {
            for message in loose {
                ui::print_warning(message);
            }
            ui::print_error(&error.to_string());
            None
        },
    }
}

/// Read the preload of the run directory and collect any warnings.
fn read_preload(
    cwd: &Path,
    loose: &mut Vec<String>,
) -> Found {
    let parsed = match fs::read(cwd.join(PRELOAD_FILE_NAME)) {
        Ok(bytes) => preload::parse(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Found::Absent;
        },
        Err(error) => Err(FileReason::Unreadable(error.to_string())),
    };
    match parsed {
        Ok(content) => {
            loose.extend(content.warnings());
            Found::Usable(content)
        },
        Err(reason) => {
            loose.push(reason.warning());
            Found::Ignored(reason)
        },
    }
}

/// Consecutive selected tasks in the saved list supply ordering hints to the
/// scheduler. Skip missing identities and repeated tasks before making pairs.
fn preload_edges(
    found: &Found,
    targets: &str,
    project: &Project,
    identities: &BTreeMap<String, usize>,
    selected: &[kizz_core::Selected<'_>],
) -> Vec<(TaskId, TaskId)> {
    let Found::Usable(preload) = found else {
        return Vec::new();
    };
    let selected: BTreeSet<_> = selected.iter().map(|task| &task.task.id).collect();
    let mut seen = BTreeSet::new();
    let mut ordered = preload
        .task_order(targets)
        .iter()
        .filter_map(|identity| project.tasks.get(*identities.get(identity)?))
        .map(|task| &task.id)
        .filter(|id| selected.contains(id) && seen.insert(*id));
    let Some(mut previous) = ordered.next() else {
        return Vec::new();
    };
    let mut edges = Vec::new();
    for next in ordered {
        edges.push((next.clone(), previous.clone()));
        previous = next;
    }
    edges
}

/// Save the cache-derived list for the current target expression.
fn save_preload(
    store: &Store,
    cwd: &Path,
    selected: &[&kizz_core::Task],
    identities: &BTreeMap<String, usize>,
    found: &Found,
    targets: &str,
) -> Option<String> {
    let failed =
        |error: &dyn std::fmt::Display| format!("`{PRELOAD_FILE_NAME}` was not saved: {error}");
    let known = match cache_knowledge(store, selected, targets) {
        Ok(known) => known,
        Err(error) => return Some(failed(&error)),
    };
    let order = order_to_write(selected, &known, identities);
    match preload::rewrite(found, targets, &order) {
        Ok(Some(text)) => {
            replace(&cwd.join(PRELOAD_FILE_NAME), text.as_bytes())
                .err()
                .map(|error| failed(&error))
        },
        Ok(None) => None,
        Err(error) => Some(failed(&error)),
    }
}

/// Write the records `lines` of a build, one JSON object each, to `sink`: to
/// standard output with `--json`, and into `--output` with [`replace`]: in
/// place when it exists, else to a new file renamed to it. Return the exit
/// status: `status`, the build's own, or, when the file cannot be written,
/// after kizz prints the error,
/// [`USAGE_ERROR`] for a build that succeeded and `status` otherwise.
fn write_records(
    sink: &RecordSink,
    lines: &[String],
    status: u8,
) -> u8 {
    if sink.json {
        for line in lines {
            ui::print_record(line);
        }
    }
    let Some(file) = &sink.file else {
        return status;
    };
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    match replace(file, text.as_bytes()) {
        Ok(()) => status,
        Err(error) => {
            ui::print_error(&format!(
                "cannot write the records to {}: {error}",
                file.display()
            ));
            worse(status)
        },
    }
}

/// The worker pool of a command, which runs its parallel work, or `None` after
/// printing why a worker could not start.
pub(crate) fn worker_pool() -> Option<WorkerPool> {
    match WorkerPool::new() {
        Ok(pool) => Some(pool),
        Err(error) => {
            ui::print_error(&error.to_string());
            None
        },
    }
}

/// Load the project under `cwd`, walking on `pool`, printing its configuration
/// errors and warnings when it has errors.
pub(crate) fn load_project(
    cwd: &Path,
    pool: &WorkerPool,
) -> Option<Project> {
    match load(cwd, pool) {
        Ok(project) => Some(project),
        Err(LoadError::Config { errors, warnings }) => {
            let warnings = print_warnings(&warnings);
            for error in &errors {
                ui::print_error(&error.to_string());
            }
            ui::print_warning_summary(&warnings);
            None
        },
        Err(error) => {
            ui::print_error(&error.to_string());
            None
        },
    }
}

/// Fail because no target was given, listing the available targets under `cwd`.
fn missing_target(cwd: &Path) -> ExitCode {
    let Some(pool) = worker_pool() else {
        return ExitCode::from(USAGE_ERROR);
    };
    let Some(project) = load_project(cwd, &pool) else {
        return ExitCode::from(USAGE_ERROR);
    };
    let warnings = print_warnings(&project.warnings);
    ui::print_error(&format!(
        "no tag given; give one or more tags, such as `kizz build fix ci`; {}",
        available_targets(&project)
    ));
    ui::print_warning_summary(&warnings);
    ExitCode::from(USAGE_ERROR)
}

/// The targets of the tasks of `project`, sorted, as a clause of a message.
fn available_targets(project: &Project) -> String {
    let targets: BTreeSet<&str> = project
        .tasks
        .iter()
        .flat_map(|task| task.targets.iter().map(String::as_str))
        .collect();
    if targets.is_empty() {
        "there is no build task under `.`".to_owned()
    } else {
        let targets: Vec<&str> = targets.into_iter().collect();
        format!("the available tags are: {}", targets.join(", "))
    }
}

/// Print each warning loudly and return their messages for the final summary.
pub(crate) fn print_warnings(warnings: &[Warning]) -> Vec<String> {
    let messages: Vec<String> = warnings.iter().map(ToString::to_string).collect();
    for message in &messages {
        ui::print_warning(message);
    }
    messages
}

/// Print `message` as an error and return the usage-error status.
pub(crate) fn failure(message: &str) -> ExitCode {
    ui::print_error(message);
    ExitCode::from(USAGE_ERROR)
}

/// What a pass did, as the build output says it: `a command ran`, `a task program
/// changed a file`, or both; `ran` says whether a command ran in it, and `changed`
/// whether a task program changed a file in it.
const fn work_done(
    ran: bool,
    changed: bool,
) -> &'static str {
    match (ran, changed) {
        (true, true) => "a command ran and a task program changed a file",
        (false, true) => "a task program changed a file",
        (_, false) => "a command ran",
    }
}

/// The line at the start of pass `pass`, a pass after the first, which says what
/// the pass before did: `ran` says whether a command ran in it, and `changed`
/// whether a task program changed a file in it.
fn pass_line(
    pass: usize,
    ran: bool,
    changed: bool,
) -> String {
    format!(
        "pass {pass}: {} in pass {}, so every selected task is checked again",
        work_done(ran, changed),
        pass.saturating_sub(1)
    )
}

/// A kind of warning of a build, which has one line when the build ends; the kinds
/// are declared, and their lines printed, in their fixed order ("Warnings").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarningKind {
    /// A non-zero exit or signal that its task program left unchecked.
    Unchecked,
    /// A command that connected to the network or to Unix sockets.
    Connections,
    /// A command under `network=False` whose DNS lookups kizz refused.
    LookupsRefused,
    /// A step that re-ran in consecutive builds for the same self-inflicted reason.
    SelfInflicted,
    /// A command that was traced incompletely.
    Incomplete,
    /// A file that something other than the command changed while it ran.
    ChangedOutside,
    /// A command that made system calls that the tracer does not know.
    UnknownCalls,
    /// A warning of a fetch: the `"warn"` failure policy, and the other notices of
    /// fetches and remote `load()`s.
    Fetch,
    /// A remote module whose content changed since the previous build.
    RemoteModule,
}

impl WarningKind {
    /// Every kind, in the order of their lines.
    pub(crate) const ALL: [Self; 9] = [
        Self::Unchecked,
        Self::Connections,
        Self::LookupsRefused,
        Self::SelfInflicted,
        Self::Incomplete,
        Self::ChangedOutside,
        Self::UnknownCalls,
        Self::Fetch,
        Self::RemoteModule,
    ];

    /// The kind as the `kind` field of a `warning` record names it ("Machine
    /// format").
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Connections => "connections",
            Self::LookupsRefused => "lookups_refused",
            Self::SelfInflicted => "self_inflicted",
            Self::Incomplete => "incomplete",
            Self::ChangedOutside => "changed_outside",
            Self::UnknownCalls => "unknown_syscalls",
            Self::Fetch => "fetch",
            Self::RemoteModule => "remote_module",
        }
    }

    /// The count `count` of warnings of the kind with the kind's text, singular
    /// when `count` is 1, such as `2 unchecked non-zero exits (--fail-unchecked
    /// fails them)`.
    pub(crate) fn counted(
        self,
        count: usize,
    ) -> String {
        let one = count == 1;
        match self {
            Self::Unchecked => {
                format!(
                    "{} (--fail-unchecked fails {})",
                    ui::count(count, "unchecked non-zero exit"),
                    if one { "it" } else { "them" }
                )
            },
            Self::Connections => ui::count(count, "network or socket connection"),
            Self::LookupsRefused => {
                ui::count_as(
                    count,
                    "step with DNS lookups refused",
                    "steps with DNS lookups refused",
                )
            },
            Self::SelfInflicted => ui::count(count, "self-inflicted rerun"),
            Self::Incomplete => {
                ui::count_as(
                    count,
                    "command traced incompletely",
                    "commands traced incompletely",
                )
            },
            Self::ChangedOutside => {
                ui::count_as(
                    count,
                    "file changed by something else during a run",
                    "files changed by something else during a run",
                )
            },
            Self::UnknownCalls => {
                format!(
                    "{} (cached only with --cache-unknown-syscalls)",
                    ui::count_as(
                        count,
                        "system call the tracer does not know",
                        "system calls the tracer does not know",
                    )
                )
            },
            Self::Fetch => ui::count(count, "fetch warning"),
            Self::RemoteModule => {
                ui::count_as(
                    count,
                    "remote module that changed",
                    "remote modules that changed",
                )
            },
        }
    }
}

/// `number` with `one` for one and `many` otherwise: `1 file`, `3 files`.
fn plural(
    number: usize,
    one: &str,
    many: &str,
) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

/// The line of the kind `kind` of warning, which occurred `count` times, first in
/// the task at `first`, a `file:line`: `warning: <N> <kind text>; first:
/// <file:line>; details: kizz why <file:line>`, or `warning: <N> <kind text>` when
/// no task of the kind is known.
pub(crate) fn warning_line(
    kind: WarningKind,
    count: usize,
    first: Option<&str>,
) -> String {
    let counted = kind.counted(count);
    match first {
        Some(first) => format!("warning: {counted}; first: {first}; details: kizz why {first}"),
        None => format!("warning: {counted}"),
    }
}

/// A warning of a build, held until the build ends.
#[derive(Debug, Clone)]
struct HeldWarning {
    /// Its kind.
    kind: WarningKind,
    /// The `file:line` of its task, when it belongs to one.
    location: Option<String>,
    /// The whole warning.
    message: String,
}

/// The held warnings of a build: those that belong to no task, then those of
/// each kind that occurred, in the order of [`WarningKind::ALL`].
type HeldWarnings = (Vec<String>, Vec<(WarningKind, Vec<HeldWarning>)>);

/// The held warnings `loose`, which belong to no task, and `kinds`, as `warning`
/// records group them: one group of kind `general` for `loose`, when there is one,
/// then one for each kind, with the `kizz.md` and line of its first task.
fn warning_groups(
    loose: &[String],
    kinds: &[(WarningKind, Vec<HeldWarning>)],
) -> Vec<WarningGroup> {
    let mut groups = Vec::new();
    if !loose.is_empty() {
        groups.push(WarningGroup {
            kind: "general",
            first: None,
            messages: loose.to_vec(),
        });
    }
    for (kind, of_kind) in kinds {
        let first = of_kind
            .iter()
            .find_map(|warning| warning.location.as_deref())
            .and_then(|location| {
                let (file, line) = location.rsplit_once(':')?;
                Some((file.to_owned(), line.parse().ok()?))
            });
        groups.push(WarningGroup {
            kind: kind.name(),
            first,
            messages: of_kind
                .iter()
                .map(|warning| warning.message.clone())
                .collect(),
        });
    }
    groups
}

/// A step of a task as the build output tells steps apart: the task, the position
/// of the step in the task's run, and its command.
type StepId = (TaskId, u32, String);

/// The step `decision` of the task `task`.
fn step_id(
    task: &TaskInfo,
    decision: &StepDecision,
) -> StepId {
    (task_id(task), decision.position, decision.command.clone())
}

/// Change the value in `cell` with `change`, and return what `change` returns: the
/// value is taken out, changed and put back with `Cell::take` and `Cell::set`,
/// which cannot fail, where a `RefCell` borrow would panic while the cell is
/// borrowed ("Kizz never panics"). No `change` here reaches its own cell.
fn update<T: Default, R>(
    cell: &Cell<T>,
    change: impl FnOnce(&mut T) -> R,
) -> R {
    let mut value = cell.take();
    let result = change(&mut value);
    cell.set(value);
    result
}

/// Whether `key` is new to the set in `cell`, which then holds it.
fn first_time<K: Ord>(
    cell: &Cell<BTreeSet<K>>,
    key: K,
) -> bool {
    update(cell, |keys| keys.insert(key))
}

/// What the build printed so far, and how it prints; `kizz run` uses it for its
/// warnings.
///
/// The state that the build's callbacks change through `&self` lives in `Cell`s,
/// changed with [`update`], never in `RefCell`s, whose borrows panic while the cell
/// is borrowed ("Kizz never panics").
pub(crate) struct Output<'a> {
    /// The command as warnings name it with its options: `kizz build` or `kizz
    /// run`.
    invoked: &'static str,
    /// How paths, tasks, and reasons read.
    render: Render,
    /// What to print beyond the commands that run.
    options: Options,
    /// The engine of the build, for its warnings and its results that were not
    /// cached.
    engine: &'a Engine<'a>,
    /// The store of the build, for the commands of results that were not cached.
    store: &'a Store,
    /// Every step the build reached so far.
    seen: Cell<BTreeSet<StepId>>,
    /// Whether a command ran in the current pass.
    pass_ran: Cell<bool>,
    /// Whether a task program changed a file in the current pass.
    pass_changed: Cell<bool>,
    /// How many of the engine's warnings for repeated self-inflicted reasons are
    /// printed.
    repeated_shown: Cell<usize>,
    /// The incompletely traced steps already warned about.
    incomplete_shown: Cell<BTreeSet<StepKey>>,
    /// The steps already warned about because something other than the command
    /// changed a file it read while it ran.
    changed_shown: Cell<BTreeSet<StepKey>>,
    /// The steps already warned about because their command made system calls that
    /// the tracer does not know.
    unknown_shown: Cell<BTreeSet<StepKey>>,
    /// The steps already warned about because their command made connections.
    connections_shown: Cell<BTreeSet<StepKey>>,
    /// The steps already warned about because their command looked names up under
    /// `network=False`.
    lookups_shown: Cell<BTreeSet<StepKey>>,
    /// How many of the engine's warnings of the `"warn"` failure policy are
    /// printed.
    fetch_shown: Cell<usize>,
    /// How many of the engine's notices of remote `load()`s are printed.
    notices_shown: Cell<usize>,
    /// Every warning printed, for the final summary of `kizz run`.
    warnings: Cell<Vec<String>>,
    /// Whether warnings are held until the build ends and printed one line per
    /// kind, as `kizz build` prints them, rather than printed as they come.
    hold: bool,
    /// The held warnings that belong to no task, printed whole.
    loose: Cell<Vec<String>>,
    /// The held warnings of tasks, in the order they occurred.
    held: Cell<Vec<HeldWarning>>,
    /// The `file:line` of the task whose run ended last, to which the warnings of
    /// the engine found after it belong: tasks run one at a time.
    current: Cell<Option<String>>,
    /// The first error of engine state that stayed locked when the warnings were
    /// read, if any.
    unreadable: Cell<Option<LockError>>,
    /// The fetches the build reached so far, by task and position in the run.
    fetches_seen: Cell<BTreeSet<(TaskId, usize)>>,
    /// The failures of each task's runs so far, so a run that fails again as before
    /// has no new line.
    failures: Cell<BTreeMap<TaskId, Vec<TaskFailure>>>,
    /// The lines that task programs printed since the last task finished: those of
    /// the run in progress.
    printed: Cell<Vec<String>>,
    /// The lines that each task's program printed in its latest run, for its
    /// failure block.
    prints: Cell<BTreeMap<TaskId, Vec<String>>>,
    /// When the build started, for the time of its final line.
    started: Instant,
    /// The number of the pass that runs, counting from 1, for debug lines: `kizz
    /// run` has only pass 1.
    pass: Cell<usize>,
    /// Under `--verbose`, the step that ended last, whose line and output wait
    /// until the next step starts, when it passed, or until its run ends, which
    /// says whether it failed.
    pending: Cell<Option<PendingStep>>,
    /// How standard output shows lines: whether it is a terminal, its width, and
    /// whether lines are styled.
    screen: ui::Screen,
    /// The target expression of a build that writes records, `--json` or
    /// `--output`; `None` when it writes none.
    records: Option<String>,
    /// The records of the build, one JSON object each, once it ended.
    record_lines: Cell<Vec<String>>,
}

/// A step that ended, under `--verbose`, whose line and output are not printed
/// yet.
struct PendingStep {
    /// The step's decision, with how long its command ran.
    decision: StepDecision,
    /// Its captured output, one line each, prefixed with its task's name.
    output: Vec<String>,
}

/// The lines of the captured output `output` of a step of the task `task`, each
/// prefixed with `task: `: standard output, then standard error, for split
/// capture; invalid UTF-8 replaced, and nothing after a final newline.
fn output_lines(
    task: &str,
    output: &CapturedOutput,
) -> Vec<String> {
    let streams: Vec<&[u8]> = match output {
        CapturedOutput::Split { stdout, stderr } => vec![stdout, stderr],
        CapturedOutput::Merged { output } => vec![output],
    };
    let mut lines = Vec::new();
    for bytes in streams {
        if bytes.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        lines.extend(text.split('\n').map(|line| format!("{task}: {line}")));
    }
    lines
}

/// The line that `--verbose` prints when the step `decision` of the task `task`
/// starts: `task  step N  command  started`.
fn started_line(
    task: &str,
    decision: &StepDecision,
) -> String {
    [
        task.to_owned(),
        format!("step {}", decision.position.saturating_add(1)),
        progress::command_text(&decision.command),
        "started".to_owned(),
    ]
    .join(progress::SEPARATOR)
}

impl<'a> Output<'a> {
    /// The output of a run of `engine`, whose records are in `store`, invoked as
    /// `invoked`, such as `kizz build`, which renders with `render`, prints what
    /// `options` ask for, and starts with the warnings `warnings` already printed.
    pub(crate) fn new(
        render: Render,
        options: Options,
        engine: &'a Engine<'a>,
        store: &'a Store,
        warnings: Vec<String>,
        invoked: &'static str,
    ) -> Self {
        Self {
            invoked,
            render,
            options,
            engine,
            store,
            seen: Cell::new(BTreeSet::new()),
            pass_ran: Cell::new(false),
            pass_changed: Cell::new(false),
            repeated_shown: Cell::new(0),
            incomplete_shown: Cell::new(BTreeSet::new()),
            changed_shown: Cell::new(BTreeSet::new()),
            unknown_shown: Cell::new(BTreeSet::new()),
            connections_shown: Cell::new(BTreeSet::new()),
            lookups_shown: Cell::new(BTreeSet::new()),
            fetch_shown: Cell::new(0),
            notices_shown: Cell::new(0),
            warnings: Cell::new(warnings),
            hold: false,
            loose: Cell::new(Vec::new()),
            held: Cell::new(Vec::new()),
            current: Cell::new(None),
            unreadable: Cell::new(None),
            fetches_seen: Cell::new(BTreeSet::new()),
            failures: Cell::new(BTreeMap::new()),
            printed: Cell::new(Vec::new()),
            prints: Cell::new(BTreeMap::new()),
            started: Instant::now(),
            pass: Cell::new(1),
            pending: Cell::new(None),
            screen: ui::screen(),
            records: None,
            record_lines: Cell::new(Vec::new()),
        }
    }

    /// This output, with its warnings held until the build ends and printed one
    /// line per kind ([`Output::print_held_warnings`]), starting with `loose`, the
    /// warnings that belong to no task.
    pub(crate) fn holding_warnings(
        mut self,
        loose: Vec<String>,
    ) -> Self {
        self.hold = true;
        self.loose = Cell::new(loose);
        self
    }

    /// Hold the warning `message`, which belongs to no task, with the others, to be
    /// printed when the build ends.
    pub(crate) fn hold_loose(
        &self,
        message: String,
    ) {
        let mut loose = self.loose.take();
        loose.push(message);
        self.loose.set(loose);
    }

    /// This output, writing the records of the build when `targets`, the target
    /// expression of `--json` or `--output`, is given: [`Output::finish`] builds
    /// them, and [`Output::take_records`] takes them.
    pub(crate) fn with_records(
        mut self,
        targets: Option<String>,
    ) -> Self {
        self.records = targets;
        self
    }

    /// The records of the build, one JSON object each, which this takes: none
    /// before it ends or when it writes none.
    pub(crate) fn take_records(&self) -> Vec<String> {
        self.record_lines.take()
    }

    /// The warnings kept so far, for the final summary of `kizz run` without
    /// `--quiet`, which this takes. A network or socket connection warning is
    /// printed once and not kept, so it is not here.
    pub(crate) fn take_warnings(&self) -> Vec<String> {
        self.warnings.take()
    }
}

impl PrintSink for Output<'_> {
    /// A build holds the line with the task's run, for `--verbose` and the block
    /// of a failing task; `kizz run` prints it at once and keeps it too.
    fn print_line(
        &self,
        line: &str,
    ) {
        if !self.hold {
            ui::print_line(line);
        }
        update(&self.printed, |printed| printed.push(line.to_owned()));
    }

    fn debug_line(
        &self,
        task: &str,
        file: &Path,
        line: usize,
        text: &str,
    ) {
        ui::print_debug_line(&format!(
            "{task}{}{}:{line}{}pass {}: {text}",
            progress::SEPARATOR,
            self.render.path(file),
            progress::SEPARATOR,
            self.pass.get()
        ));
    }
}

impl BuildEvents for Output<'_> {
    fn pass_started(
        &self,
        pass: usize,
    ) {
        self.pass.set(pass);
        if pass > 1 && self.options.explain {
            ui::print_summary(&pass_line(
                pass,
                self.pass_ran.get(),
                self.pass_changed.get(),
            ));
        }
        self.pass_ran.set(false);
        self.pass_changed.set(false);
    }

    fn step_started(
        &self,
        _pass: usize,
        task: &TaskInfo,
        decision: &StepDecision,
    ) {
        if self.streams_steps() {
            // The step before passed: its program went on.
            self.flush_pending(None);
            ui::print_line(&started_line(&task.display_name(), decision));
        }
        if self.hold {
            // Only on a terminal; the next line printed erases it.
            ui::show_status(
                &task.display_name(),
                &progress::command_text(&decision.command),
                self.screen,
            );
        }
    }

    fn step_finished(
        &self,
        _pass: usize,
        task: &TaskInfo,
        decision: &StepDecision,
        result: &Result<StepOutcome, StepError>,
    ) {
        if self.streams_steps() {
            let output = result.as_ref().map_or_else(
                |_| Vec::new(),
                |outcome| output_lines(&task.display_name(), &outcome.output),
            );
            // The names its command looked up, and the calls refused softly,
            // come before its captured output.
            let mut lines: Vec<String> = progress::lookup_lines(decision)
                .into_iter()
                .map(|line| format!("{}: {line}", task.display_name()))
                .collect();
            lines.extend(output);
            self.pending.set(Some(PendingStep {
                decision: decision.clone(),
                output: lines,
            }));
        }
    }

    fn task_finished(
        &self,
        pass: usize,
        result: &TaskResult,
    ) {
        let task = self.render.task(&task_label(&result.task));
        self.pass_ran.set(self.pass_ran.get() || result.ran());
        self.pass_changed
            .set(self.pass_changed.get() || result.changed_files());
        let has_line = self.run_has_line(result);
        let printed = self.printed.take();
        if self.options.explain {
            self.print_explained(&task, pass, result, has_line, &printed);
        } else if self.streams_steps() {
            self.flush_pending(Some(result));
            if has_line {
                // The steps that ran have their lines already; the lines the
                // program printed come before the task line.
                for line in &printed {
                    ui::print_line(line);
                }
                for line in progress::task_block(&self.render, pass, result, true) {
                    match line.kind {
                        LineKind::Task | LineKind::Fetch | LineKind::Step { ran: false } => {
                            ui::print_progress(&line.text, self.screen);
                        },
                        LineKind::Detail { of_step: false } => ui::print_line(&line.text),
                        LineKind::Step { ran: true } | LineKind::Detail { of_step: true } => {},
                    }
                }
            }
        } else if has_line {
            for line in progress::task_block(&self.render, pass, result, self.options.verbose) {
                if matches!(line.kind, LineKind::Detail { .. }) {
                    ui::print_line(&line.text);
                } else {
                    ui::print_progress(&line.text, self.screen);
                }
            }
        }
        // A failure is held: the task's lines say `FAIL`, and its block is printed
        // once, when the build ends. The lines its program printed in this run are
        // kept for that block, in place of those of its earlier runs.
        update(&self.prints, |prints| {
            prints.insert(task_id(&result.task), printed);
        });
        // The warnings that the engine added during this run belong to its task.
        self.current
            .set(Some(progress::file_line(&self.render, &result.task)));
        if let Err(error) = self.check_warnings() {
            // Only the first such error of the build is printed.
            self.unreadable(&error);
        }
    }
}

impl Output<'_> {
    /// Whether each step of a build has its `started` line, its step line when it
    /// ends and its captured output, as `--verbose` asks of a build: not under
    /// `--explain`, whose step lines carry their reasons, and not under `kizz run`.
    const fn streams_steps(&self) -> bool {
        self.hold && self.options.verbose && !self.options.explain
    }

    /// Print the step that ended last, if any, under `--verbose`: its step line,
    /// `FAIL` when it is the failing step of `result`, the run of its task when the
    /// task ended, then the detail of its status, then its captured output. The
    /// task's one step line whose status is the task's ([`progress::bare_step`])
    /// has no status, and its detail follows the task line instead.
    fn flush_pending(
        &self,
        result: Option<&TaskResult>,
    ) {
        if let Some(step) = self.pending.take() {
            let failed_step = result.and_then(|result| result.failed_step);
            let bare = result.is_some_and(|result| {
                progress::bare_step(&self.render, result, true) == Some(step.decision.position)
            });
            ui::print_progress(
                &progress::step_line_with(&self.render, &step.decision, failed_step, !bare),
                self.screen,
            );
            if !bare {
                for line in progress::verbose_detail(&self.render, &step.decision, "    ") {
                    ui::print_line(&line);
                }
            }
            for line in &step.output {
                ui::print_line(line);
            }
        }
    }

    /// Print the fetches of `result`, a run of the task `task`: without
    /// `--explain`, one line for each fetch that changed files, with how many; with
    /// `--explain`, each fetch the first time the build reaches it, and each that
    /// changed files, with its full decision under it, unchanged ones included.
    pub(crate) fn print_fetches(
        &self,
        task: &str,
        result: &TaskResult,
    ) {
        for (index, fetch) in result.fetches.iter().enumerate() {
            let named = format!("{} in {task}", Render::fetch_named(fetch));
            let line = Render::fetch_line(fetch);
            let first = first_time(&self.fetches_seen, (task_id(&result.task), index));
            if self.options.explain {
                if first || line.is_some() {
                    ui::print_fetched(&named);
                    for detail in Render::fetch_full(fetch) {
                        ui::print_detail(&detail);
                    }
                }
            } else if let Some(line) = line {
                ui::print_fetched(&format!("{named}: {line}"));
            }
        }
    }

    /// Print the run `result` of a task in pass `pass` under `--explain`: its
    /// task line, when `has_line` says the run has one, or else its `unchanged`
    /// line when it has a step that the build reached for the first time, each
    /// after the lines `printed` that its program printed, under `--verbose`;
    /// the line of each step that ran and of each step that came from the cache
    /// the first time the build reaches it, each with its full reasons under it;
    /// then its fetches, as [`Output::print_fetches`] prints them.
    fn print_explained(
        &self,
        task: &str,
        pass: usize,
        result: &TaskResult,
        has_line: bool,
        printed: &[String],
    ) {
        let steps: Vec<&StepDecision> = result
            .decisions
            .iter()
            .filter(|decision| {
                let first = first_time(&self.seen, step_id(&result.task, decision));
                first || !matches!(decision.verdict, Verdict::Cached)
            })
            .collect();
        let line = if has_line {
            Some(progress::task_line(&self.render, pass, result))
        } else if steps.is_empty() {
            None
        } else {
            Some(progress::unchanged_task_line(&self.render, result))
        };
        if let Some(line) = line {
            if self.hold && self.options.verbose {
                for printed in printed {
                    ui::print_line(printed);
                }
            }
            ui::print_progress(&line, self.screen);
        }
        // A task's one step line whose status is the task's has no status: the
        // task line carries it ("Progress lines").
        let bare = has_line
            && steps.len() == 1
            && result
                .fetches
                .iter()
                .all(|fetch| fetch.changed_files() == 0);
        let task_status = progress::task_status(&self.render, result);
        for decision in steps {
            let carries = !bare || progress::decision_status(&self.render, decision) != task_status;
            ui::print_progress(
                &progress::step_line_with(&self.render, decision, result.failed_step, carries),
                self.screen,
            );
            for line in self.render.decision_full(decision) {
                ui::print_detail(&format!("  {line}"));
            }
        }
        self.print_fetches(task, result);
    }

    /// Whether the run `result` of a task has a progress line, given the failures
    /// of the task's earlier runs in the build ([`progress::run_has_line`]); the
    /// run's own failure is kept for its later runs.
    fn run_has_line(
        &self,
        result: &TaskResult,
    ) -> bool {
        update(&self.failures, |failures| {
            let earlier = failures.entry(task_id(&result.task)).or_default();
            let shown: Vec<&TaskFailure> = earlier.iter().collect();
            let has_line = progress::run_has_line(result, &shown);
            if let Err(failure) = &result.result {
                earlier.push(failure.clone());
            }
            has_line
        })
    }

    /// Take each warning the engine added since the last check, as
    /// [`Output::note`] takes it: steps that re-ran in consecutive builds for the
    /// same self-inflicted reason, runs that were traced incompletely, runs in
    /// which something other than the command changed a file after the command
    /// read it, runs that made system calls that the tracer does not know, runs
    /// that made connections, each step once per build, and the notices of remote
    /// `load()`s and the warnings of the `"warn"` failure policy, each once per
    /// build. Unchecked exits warn only once the build settles, in
    /// [`Output::finish`].
    ///
    /// # Errors
    ///
    /// The [`LockError`] of engine state that stayed locked, after the warnings that
    /// could be read.
    pub(crate) fn check_warnings(&self) -> Result<(), LockError> {
        let repeated = self.engine.warnings()?;
        for warning in repeated.iter().skip(self.repeated_shown.get()) {
            self.note(WarningKind::SelfInflicted, self.render.repeated(warning));
        }
        self.repeated_shown.set(repeated.len());
        for (key, why) in self.engine.not_cached()? {
            match why {
                NotCachedReason::Incomplete { detail } => {
                    if !self.engine.was_untraced(&key)? && first_time(&self.incomplete_shown, key) {
                        self.note(WarningKind::Incomplete, self.incomplete(&key, &detail));
                    }
                },
                NotCachedReason::ChangedAfterRead { files } => {
                    // A command that rewrote its own input gets no warning: its
                    // build line and explanations give the reason.
                    let outside: Vec<&Path> = files
                        .iter()
                        .filter(|file| !file.written)
                        .map(|file| file.path.as_path())
                        .collect();
                    if !outside.is_empty() && first_time(&self.changed_shown, key) {
                        self.note(
                            WarningKind::ChangedOutside,
                            self.changed_outside(&key, &outside),
                        );
                    }
                },
                NotCachedReason::Signaled { .. }
                | NotCachedReason::Interrupted { .. }
                | NotCachedReason::InterruptedExited { .. }
                | NotCachedReason::StartFailed { .. }
                | NotCachedReason::UnknownSystemCalls { .. } => {},
            }
        }
        for calls in self.engine.unknown_system_calls()? {
            if first_time(&self.unknown_shown, calls.key) {
                self.note(WarningKind::UnknownCalls, self.unknown_calls(&calls));
            }
        }
        for made in self.engine.connections()? {
            if first_time(&self.connections_shown, made.key) {
                self.note(WarningKind::Connections, self.connected(&made));
            }
        }
        for refused in self.engine.lookups_refused()? {
            if first_time(&self.lookups_shown, refused.key) {
                self.note(WarningKind::LookupsRefused, self.lookups_refused(&refused));
            }
        }
        let notices = self.engine.load_notices()?;
        for notice in notices.iter().skip(self.notices_shown.get()) {
            let kind = if matches!(notice, LoadNotice::ModuleChanged { .. }) {
                WarningKind::RemoteModule
            } else {
                WarningKind::Fetch
            };
            self.note(kind, notice.to_string());
        }
        self.notices_shown.set(notices.len());
        let fetch_warnings = self.engine.fetch_warnings()?;
        for warning in fetch_warnings.iter().skip(self.fetch_shown.get()) {
            self.note(WarningKind::Fetch, warning.to_string());
        }
        self.fetch_shown.set(fetch_warnings.len());
        Ok(())
    }

    /// Take the warning `message` of the kind `kind`, which belongs to the task
    /// whose run ended last: held for the end of the build when this output holds
    /// warnings; otherwise printed loudly at once, and kept for the final summary
    /// unless it names connections, whose socket destinations can make it long.
    fn note(
        &self,
        kind: WarningKind,
        message: String,
    ) {
        let location = self.current.take();
        self.current.set(location.clone());
        self.hold_or_warn(kind, location, message);
    }

    /// Take the warning `message` of the kind `kind`, of the task at `location`,
    /// as [`Output::note`] does.
    fn hold_or_warn(
        &self,
        kind: WarningKind,
        location: Option<String>,
        message: String,
    ) {
        if self.hold {
            update(&self.held, |held| {
                held.push(HeldWarning {
                    kind,
                    location,
                    message,
                });
            });
        } else if kind == WarningKind::Connections {
            ui::print_warning(&message);
        } else {
            self.warn(message);
        }
    }

    /// Print the held warnings, when this output holds them, on standard output,
    /// as [`Output::print_warning_groups`] prints them.
    pub(crate) fn print_held_warnings(&self) {
        if let Some((loose, kinds)) = self.take_held_warnings() {
            self.print_warning_groups(&loose, &kinds);
        }
    }

    /// The held warnings, which this takes, when this output holds them: those
    /// that belong to no task, and those of each kind that occurred, in the order
    /// of [`WarningKind::ALL`].
    fn take_held_warnings(&self) -> Option<HeldWarnings> {
        if !self.hold {
            return None;
        }
        let loose = self.loose.take();
        let held = self.held.take();
        let kinds = WarningKind::ALL
            .into_iter()
            .map(|kind| {
                let of_kind: Vec<HeldWarning> = held
                    .iter()
                    .filter(|warning| warning.kind == kind)
                    .cloned()
                    .collect();
                (kind, of_kind)
            })
            .filter(|(_, of_kind)| !of_kind.is_empty())
            .collect();
        Some((loose, kinds))
    }

    /// Print the held warnings on standard output: `loose`, those that belong to
    /// no task, whole, then one line for each kind of `kinds`, with its count and
    /// the `file:line` of its first task ([`warning_line`]); with `--verbose`, each
    /// warning of the kind follows its line whole, indented by two spaces.
    fn print_warning_groups(
        &self,
        loose: &[String],
        kinds: &[(WarningKind, Vec<HeldWarning>)],
    ) {
        for message in loose {
            ui::print_warning_line(&format!("warning: {message}"), self.screen);
        }
        for (kind, of_kind) in kinds {
            let first = of_kind
                .iter()
                .find_map(|warning| warning.location.as_deref());
            ui::print_warning_line(&warning_line(*kind, of_kind.len(), first), self.screen);
            if self.options.verbose {
                for warning in of_kind {
                    for line in warning.message.lines() {
                        ui::print_warning_line(&format!("  {line}"), self.screen);
                    }
                }
            }
        }
    }

    /// The command of the step `key` as warnings name it: its arguments and its
    /// working directory, or `a command` when its record cannot be read.
    fn command(
        &self,
        key: &StepKey,
    ) -> String {
        let record = self
            .store
            .read()
            .and_then(|txn| txn.get::<StepRecord>(key))
            .ok()
            .flatten();
        record.map_or_else(
            || "a command".to_owned(),
            |record| {
                format!(
                    "`{}` in {}",
                    record.spec.argv.join(" "),
                    self.render.path(&record.spec.cwd)
                )
            },
        )
    }

    /// The warning for the incompletely traced step `key`.
    fn incomplete(
        &self,
        key: &StepKey,
        detail: &str,
    ) -> String {
        format!(
            "{} was traced incompletely, so its result was not cached and it runs again on \
             the next build: {detail}",
            self.command(key)
        )
    }

    /// The warning for the step `key`, in which something other than the command
    /// changed the files `paths` while it ran, after the command read them: the
    /// reason, ending with `:`, then each path on its own indented line
    /// ([`detail_lines`]), the lines joined by line breaks.
    fn changed_outside(
        &self,
        key: &StepKey,
        paths: &[&Path],
    ) -> String {
        let it = if paths.len() == 1 { "it" } else { "them" };
        let detail = Detail {
            reason: format!(
                "something else changed {} while {} ran, after the command read {it}, so its \
                 result was not cached and it runs again on the next build",
                plural(paths.len(), "file", "files"),
                self.command(key)
            ),
            entries: paths
                .iter()
                .map(|path| Entry::plain(format!("`{}`", self.render.path(path))))
                .collect(),
        };
        detail_lines(&detail, None).join("\n")
    }

    /// The warning for the run `calls`, which made system calls that the tracer does
    /// not know: the command, each number, and whether its result was cached; when
    /// the build does not cache such results, also that the command runs again on
    /// the next build, and the option that would cache it.
    fn unknown_calls(
        &self,
        calls: &UnknownCalls,
    ) -> String {
        let invoked = self.invoked;
        let outcome = if calls.cached {
            format!(
                "; its result was cached because `{invoked} --cache-unknown-syscalls` was given"
            )
        } else if self.engine.caches_unknown_system_calls() {
            "; its result was not cached for another reason, and it runs again on the next build"
                .to_owned()
        } else {
            format!(
                ", so its result was not cached and it runs again on the next build; `{invoked} \
                 --cache-unknown-syscalls` caches the results of such commands"
            )
        };
        format!(
            "{} made {}, which the tracer does not know{outcome}",
            self.command(&calls.key),
            system_call_numbers(&calls.numbers)
        )
    }

    /// The warning for the run `made`, which connected to the network or to Unix
    /// sockets: the command, that kizz cannot see what came back, whether its result
    /// is still cached, and how to acknowledge it, ending with `:`; then each
    /// address or socket on its own indented line ([`detail_lines`]).
    fn connected(
        &self,
        made: &StepConnections,
    ) -> String {
        let outcome = if made.cached {
            "and its result is still cached"
        } else {
            "and its result was not cached for another reason"
        };
        let detail = Detail {
            reason: format!(
                "{} made socket calls to {}; kizz cannot see what came back, {outcome}; set \
                 `network = True` if this is expected",
                self.command(&made.key),
                plural(made.connections.len(), "target", "targets"),
            ),
            entries: made
                .connections
                .iter()
                .map(|connection| {
                    Entry::plain(connection.text(|path| format!("`{}`", self.render.path(path))))
                })
                .collect(),
        };
        detail_lines(&detail, None).join("\n")
    }

    /// The warning for the run `refused`, under `network=False`, whose command
    /// looked names up, each of which kizz answered with REFUSED: the command,
    /// how many names, whether its result is still cached, and how to allow them,
    /// ending with `:`; then each name with its note as `kizz why` writes it
    /// ([`lookup_note`]), and the line of the lookups past the cap, each on its
    /// own indented line ([`detail_lines`]).
    fn lookups_refused(
        &self,
        refused: &StepLookupsRefused,
    ) -> String {
        let outcome = if refused.cached {
            "and its result is still cached"
        } else {
            "and its result was not cached for another reason"
        };
        let mut entries: Vec<Entry> = refused
            .lookups
            .names
            .iter()
            .map(|looked_up| Entry::noted(looked_up.name.clone(), lookup_note(looked_up)))
            .collect();
        if refused.lookups.omitted != 0 {
            entries.push(Entry::plain(omitted_text(refused.lookups.omitted)));
        }
        let detail = Detail {
            reason: format!(
                "{} looked up {} under `network = False`, and kizz refused each lookup, \
                 {outcome}; list the names in `network` if the command needs them",
                self.command(&refused.key),
                plural(refused.lookups.names.len(), "name", "names"),
            ),
            entries,
        };
        detail_lines(&detail, None).join("\n")
    }

    /// The warning for the step `step`, whose non-zero exit or signal its task
    /// program left unchecked in a result that stands when the build settles: the
    /// task, the command and how it ended, that the program has no `expect` and
    /// never read `rc` or `signal`, and, when the build ran no command under the
    /// step's key, that the result came from the cache; then either that the task
    /// fails, with `--fail-unchecked`, or that the option would fail it.
    pub(crate) fn unchecked(
        &self,
        step: &UncheckedStep,
    ) -> String {
        let cached = if step.ran {
            ""
        } else {
            "; the result came from the cache"
        };
        let invoked = self.invoked;
        let outcome = if self.engine.fails_unchecked() {
            format!("the task fails because `{invoked} --fail-unchecked` was given")
        } else {
            format!("`{invoked} --fail-unchecked` makes this fail the task")
        };
        format!(
            "{} left {} unchecked: {}, but its `run()` has no `expect` and the task program never \
             read the result's `rc` or `signal`{cached}; {outcome}",
            self.render.task(&step.task),
            self.command(&step.key),
            step.exit.termination,
        )
    }

    /// Print `message` as a loud warning and keep it for the final summary.
    pub(crate) fn warn(
        &self,
        message: String,
    ) {
        ui::print_warning(&message);
        update(&self.warnings, |warnings| warnings.push(message));
    }

    /// Print, once, the error of engine state that stayed locked, so the build's
    /// warnings cannot be read, and keep it, so the build exits with
    /// [`USAGE_ERROR`] at the end instead of success; return whether this call
    /// printed it, which only the first error of a build does.
    pub(crate) fn unreadable(
        &self,
        error: &LockError,
    ) -> bool {
        update(&self.unreadable, |unreadable| {
            if unreadable.is_some() {
                return false;
            }
            ui::print_error(&format!("cannot read the build's warnings: {error}"));
            *unreadable = Some(error.clone());
            true
        })
    }

    /// Whether engine state stayed locked at some check, so warnings may be missing.
    pub(crate) fn had_unreadable(&self) -> bool {
        update(&self.unreadable, |unreadable| unreadable.is_some())
    }

    /// Print the fully cached tasks, then the block of each task failing when the
    /// build ends, then why a build that did not settle did not, then the held
    /// warnings, the unchecked exits that stand among them, then the interruption
    /// notice of an interrupted build, and the final line; return the exit status.
    fn finish(
        &self,
        report: &BuildReport,
    ) -> u8 {
        let counts = BuildCounts::of(report);
        self.print_unchanged(report, &counts);
        let prints = self.prints.take();
        self.print_failures(report, &prints);
        if let BuildOutcome::NotSettled {
            stop,
            changing,
            written,
            worked,
        } = &report.outcome
        {
            self.not_settled(*stop, changing, written, worked);
        }
        for step in report.unchecked() {
            let location = format!(
                "{}:{}",
                self.render.path(&step.task.task.file),
                step.task.line
            );
            self.hold_or_warn(
                WarningKind::Unchecked,
                Some(location),
                self.unchecked(&step),
            );
        }
        let held = self.take_held_warnings();
        if let Some((loose, kinds)) = &held {
            self.print_warning_groups(loose, kinds);
        }
        let noun = self.noun();
        let status = match &report.outcome {
            BuildOutcome::Succeeded => 0,
            BuildOutcome::Failed { .. } | BuildOutcome::NotSettled { .. } => TASK_FAILED,
            BuildOutcome::Denied { .. } => {
                ui::print_error(&format!(
                    "the {noun} stopped at a denied network call: it started nothing new, \
                     and the denied run was not recorded"
                ));
                TASK_FAILED
            },
            BuildOutcome::Interrupted => {
                ui::print_error(&format!(
                    "the {noun} was interrupted: it started nothing new, the running command \
                     was interrupted, and its result was not cached"
                ));
                INTERRUPTED
            },
        };
        let nanos = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let line = progress::final_line(&report.outcome, &counts, nanos);
        // `kizz run --quiet` ends with the same line, its verdict that of a run.
        let line = match line.strip_prefix("build ") {
            Some(rest) if noun == "run" => format!("run {rest}"),
            Some(_) | None => line,
        };
        ui::print_final(&line, self.screen);
        let status = if self.had_unreadable() {
            worse(status)
        } else {
            status
        };
        if let Some(targets) = &self.records {
            let warnings = held
                .as_ref()
                .map_or_default(|(loose, kinds)| warning_groups(loose, kinds));
            let lines = records::build_records(&self.render, report, &BuildFacts {
                targets,
                prints: &prints,
                warnings: &warnings,
                verdict: progress::verdict(&report.outcome),
                nanos,
                status,
            })
            .iter()
            .map(Record::line)
            .collect();
            self.record_lines.set(lines);
        }
        status
    }

    /// What this output reports on, as its verdicts and notices name it: `run`
    /// for `kizz run`, and `build` otherwise.
    fn noun(&self) -> &'static str {
        if self.invoked == "kizz run" {
            "run"
        } else {
            "build"
        }
    }

    /// Print the end of the run `report` of `kizz run --quiet` as a build of its
    /// one task in one pass prints it: its task line and step lines, as
    /// [`BuildEvents::task_finished`] prints them, then its failure block, the held
    /// warnings and the final line, whose verdict is `run succeeded`, `run failed`
    /// or `run interrupted`; return the exit status.
    pub(crate) fn finish_run(
        &self,
        report: &RunReport,
    ) -> u8 {
        let result = &report.result;
        self.task_finished(1, result);
        let outcome = if let Some(denial) = &report.denial {
            BuildOutcome::Denied {
                denial: Box::new(denial.clone()),
            }
        } else if report.interrupted {
            BuildOutcome::Interrupted
        } else if let Err(failure) = &result.result {
            BuildOutcome::Failed {
                failures: vec![FailedTask {
                    task: result.task.clone(),
                    failure: failure.clone(),
                    missing: result.missing.clone(),
                }],
            }
        } else {
            BuildOutcome::Succeeded
        };
        self.finish(&BuildReport {
            order: vec![task_id(&result.task)],
            passes: vec![Pass {
                number: 1,
                tasks: vec![result.clone()],
            }],
            outcome,
        })
    }

    /// Print the block of each task of `report` failing when the build ends, in
    /// failure order ([`progress::held_failures`]), with the lines its program
    /// printed in its latest run.
    fn print_failures(
        &self,
        report: &BuildReport,
        prints: &BTreeMap<TaskId, Vec<String>>,
    ) {
        for held in progress::held_failures(report) {
            let printed = prints
                .get(&task_id(&held.result.task))
                .map_or(&[][..], Vec::as_slice);
            let stored = self.stored_outputs(&held.result.task);
            let block = progress::failure_block(&self.render, held, printed, &|position| {
                stored.contains(&position)
            });
            for line in block {
                ui::print_failure_line(&line, self.screen);
            }
        }
    }

    /// The positions of the steps of the latest recorded run of `task` whose
    /// stored record holds their output, so `kizz why` can show it; none when the
    /// records cannot be read.
    fn stored_outputs(
        &self,
        task: &TaskInfo,
    ) -> BTreeSet<u32> {
        let id = task_id(task);
        let line = u32::try_from(task.line).unwrap_or(u32::MAX);
        let Ok(report) = kizz_core::why_at(self.store, task.file.as_path(), line) else {
            return BTreeSet::new();
        };
        report
            .tasks
            .into_iter()
            .filter(|recorded| recorded.id == id)
            .flat_map(|recorded| recorded.steps)
            .filter(|step| step.output.is_some())
            .map(|step| step.position)
            .collect()
    }

    /// Print the fully cached tasks of `report`, whose counts are `counts`, after
    /// the last progress line: with `--verbose` and without `--explain`, the
    /// `unchanged` line of each, in the build's order; otherwise one line that counts
    /// them, left out when there are none. `--explain` showed their steps already.
    fn print_unchanged(
        &self,
        report: &BuildReport,
        counts: &BuildCounts,
    ) {
        if !self.options.verbose || self.options.explain {
            if let Some(line) = progress::ok_line(counts.cached, counts.cached_nanos) {
                ui::print_progress(&line, self.screen);
            }
            return;
        }
        let ran: BTreeSet<TaskId> = progress::progress_runs(report)
            .into_iter()
            .map(|(_, result)| task_id(&result.task))
            .collect();
        let mut latest: BTreeMap<TaskId, &TaskResult> = BTreeMap::new();
        for result in report.passes.iter().flat_map(|pass| &pass.tasks) {
            latest.insert(task_id(&result.task), result);
        }
        for id in report.order.iter().filter(|id| !ran.contains(*id)) {
            if let Some(result) = latest.get(id) {
                // The lines its program printed in its latest run come first.
                let printed = update(&self.prints, |prints| prints.get(id).cloned());
                for line in printed.unwrap_or_default() {
                    ui::print_line(&line);
                }
                ui::print_progress(
                    &progress::unchanged_task_line(&self.render, result),
                    self.screen,
                );
            }
        }
    }

    /// Print, where failures are and on standard output, why a build that the rule
    /// `stop` stopped did not settle: which rule, the inputs `changing` that kept
    /// changing and who writes them, the files `written` that task programs kept
    /// changing, or else the tasks `worked` that kept running commands.
    fn not_settled(
        &self,
        stop: Unsettled,
        changing: &[ChangingInput],
        written: &[ProgramWrite],
        worked: &[TaskInfo],
    ) {
        match stop {
            Unsettled::Same { pass, previous } => {
                ui::print_line(&format!(
                    "the build did not settle: pass {pass} left the same tasks unsettled as \
                     pass {previous}"
                ));
            },
            Unsettled::Limit { limit } => {
                let what = match (self.pass_ran.get(), self.pass_changed.get()) {
                    (true, true) => "still ran a command, and a task program still changed a file",
                    (false, true) => "a task program still changed a file",
                    (_, false) => "still ran a command",
                };
                let passes = if limit == 1 { "pass" } else { "passes" };
                ui::print_line(&format!(
                    "the build did not settle: it reached the limit of {limit} {passes} \
                     (--max-passes), and pass {limit} {what}"
                ));
            },
        }
        if changing.is_empty() && written.is_empty() {
            for task in worked {
                ui::print_detail(&format!(
                    "{} kept running commands",
                    self.render.task(&task_label(task))
                ));
            }
            return;
        }
        if !changing.is_empty() {
            ui::print_detail("these inputs kept changing:");
        }
        for input in changing {
            ui::print_detail(&format!(
                "`{}`, read by step {} of {}, last written by {}",
                self.render.path(&input.path),
                input.position.saturating_add(1),
                self.render.task(&input.reader),
                self.render.writer(&input.writer)
            ));
        }
        if !written.is_empty() {
            ui::print_detail("task programs kept changing these files:");
        }
        for file in written {
            ui::print_detail(&format!(
                "`{}`, written by the program of {}",
                self.render.path(&file.path),
                self.render.task(&file.writer)
            ));
        }
    }
}

/// Unit tests for the counts of the final line, for the line at the start of a
/// pass under `--explain`, for the thread that handles Ctrl-C, and for the cells
/// of the output.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: a plain std thread bounds how long a test waits, and the tests \
              assert"
)]
mod tests {
    use std::{
        cell::Cell,
        collections::BTreeSet,
        panic::{self, AssertUnwindSafe},
        path::PathBuf,
        sync::{Arc, mpsc},
        thread,
        time::{Duration, Instant},
    };

    use kizz_core::{
        BuildEvents as _, BuildOutcome, BuildReport, Engine, Pass, Render, StepDecision, TaskInfo,
        TaskResult, WorkerPool,
        progress::{self, BuildCounts},
        task_id,
    };
    use kizz_store::{Explanation, Reason, Store, Verdict};
    use kizz_threads::{
        LOCK_PATIENCE,
        testing::{Failure, fail_starts_named},
    };
    use kizz_trace::{AbsolutePath, Cancellation, StdioEcho};
    use kizz_trace_linux::LinuxTracer;
    use signal_hook::{
        consts::{SIGKILL, SIGSEGV, SIGUSR1, SIGUSR2},
        iterator::Signals,
        low_level,
    };

    use super::{
        EngineOptions, Options, Output, SIGNAL_LIMIT, USAGE_ERROR, WarningKind, first_time,
        interrupt_signals, pass_line, update, warning_line, with_interrupts,
    };

    /// The kinds of warning have their lines in the fixed order of the spec, and
    /// each line counts its warnings in the singular for one and in the plural
    /// otherwise, with the `file:line` of the first task and the pointer to `kizz
    /// why`, or neither when no task of the kind is known.
    #[test]
    fn warning_lines_follow_the_kind_order_and_count_their_warnings() {
        let one: Vec<String> = WarningKind::ALL
            .iter()
            .map(|kind| warning_line(*kind, 1, Some("kizz.md:3")))
            .collect();
        let pointer = "; first: kizz.md:3; details: kizz why kizz.md:3";
        assert_eq!(one, [
            format!("warning: 1 unchecked non-zero exit (--fail-unchecked fails it){pointer}"),
            format!("warning: 1 network or socket connection{pointer}"),
            format!("warning: 1 step with DNS lookups refused{pointer}"),
            format!("warning: 1 self-inflicted rerun{pointer}"),
            format!("warning: 1 command traced incompletely{pointer}"),
            format!("warning: 1 file changed by something else during a run{pointer}"),
            format!(
                "warning: 1 system call the tracer does not know (cached only with \
                 --cache-unknown-syscalls){pointer}"
            ),
            format!("warning: 1 fetch warning{pointer}"),
            format!("warning: 1 remote module that changed{pointer}"),
        ]);
        let two: Vec<String> = WarningKind::ALL
            .iter()
            .map(|kind| warning_line(*kind, 2, None))
            .collect();
        assert_eq!(two, [
            "warning: 2 unchecked non-zero exits (--fail-unchecked fails them)",
            "warning: 2 network or socket connections",
            "warning: 2 steps with DNS lookups refused",
            "warning: 2 self-inflicted reruns",
            "warning: 2 commands traced incompletely",
            "warning: 2 files changed by something else during a run",
            "warning: 2 system calls the tracer does not know (cached only with \
             --cache-unknown-syscalls)",
            "warning: 2 fetch warnings",
            "warning: 2 remote modules that changed",
        ]);
    }

    /// A signal that `signal_hook` would panic on is an error before any
    /// registration: a forbidden signal, zero, a negative number, and a number at
    /// its limit; an ordinary signal gives a delivery.
    #[test]
    fn a_signal_that_would_panic_is_refused_with_an_error() {
        for signal in [SIGKILL, SIGSEGV, 0, -1, SIGNAL_LIMIT] {
            let error = interrupt_signals(signal).unwrap_err();
            assert_eq!(error, format!("signal {signal} cannot be handled"));
        }
        assert!(interrupt_signals(SIGUSR2).is_ok());
    }

    /// A signal that arrives while the build runs cancels it: the thread that
    /// handles Ctrl-C looks for signals with `Signals::pending`, which cannot panic.
    #[test]
    fn a_signal_during_the_build_cancels_it() {
        let signals = interrupt_signals(SIGUSR1).unwrap();
        let cancel = Cancellation::new();
        let seen = with_interrupts(signals, &cancel, || {
            low_level::raise(SIGUSR1).unwrap();
            let deadline = Instant::now().checked_add(PATIENCE).unwrap();
            while !cancel.is_cancelled() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            cancel.is_cancelled()
        })
        .unwrap();
        assert!(seen, "the signal did not cancel the build");
    }

    /// A change through a cell stays in it and returns its result, and a key is
    /// new only the first time.
    #[test]
    fn cells_change_in_place_without_a_borrow() {
        let cell = Cell::new(vec![1]);
        assert_eq!(
            update(&cell, |values| {
                values.push(2);
                values.len()
            }),
            2
        );
        assert_eq!(cell.take(), [1, 2]);
        let seen = Cell::new(BTreeSet::new());
        assert!(first_time(&seen, "a"));
        assert!(!first_time(&seen, "a"));
        assert!(first_time(&seen, "b"));
        assert_eq!(seen.take(), BTreeSet::from(["a", "b"]));
    }

    /// A task run whose steps have the verdicts `verdicts`, ran when `true`.
    fn result(verdicts: &[bool]) -> TaskResult {
        TaskResult {
            task: TaskInfo {
                dir: AbsolutePath::new("/w").unwrap(),
                file: AbsolutePath::new("/w/kizz.md").unwrap(),
                relative_file: "kizz.md".into(),
                line: 3,
                index: 0,
                name: "build".to_owned(),
                heading: Some("Build".to_owned()),
                targets: vec!["ci".to_owned()],
                selected: vec!["ci".to_owned()],
                args: Vec::new(),
                cache_never: false,
                interactive: false,
                source: String::new(),
            },
            decisions: verdicts
                .iter()
                .zip(0_u32..)
                .map(|(&ran, position)| {
                    StepDecision {
                        position,
                        command: format!("tool {position}"),
                        verdict: if ran {
                            Verdict::Ran(Explanation {
                                reasons: vec![Reason::NeverRun],
                                repeated: Vec::new(),
                            })
                        } else {
                            Verdict::Cached
                        },
                        duration_nanos: None,
                        previous_duration_nanos: None,
                        rewritten: Vec::new(),
                        interactive: false,
                        denied: false,
                        lookups: None,
                        refusals: std::collections::BTreeSet::new(),
                    }
                })
                .collect(),
            result: Ok(()),
            missing: Vec::new(),
            changed: Vec::new(),
            program_changed: false,
            unchecked: Vec::new(),
            fetches: Vec::new(),
            fetch_nanos: Vec::new(),
            duration_nanos: 0,
            failed_step: None,
        }
    }

    /// The line at the start of a pass says what the pass before did.
    #[test]
    fn the_pass_line_says_what_the_pass_before_did() {
        assert_eq!(
            pass_line(2, true, false),
            "pass 2: a command ran in pass 1, so every selected task is checked again"
        );
        assert_eq!(
            pass_line(3, false, true),
            "pass 3: a task program changed a file in pass 2, so every selected task is checked \
             again"
        );
        assert_eq!(
            pass_line(4, true, true),
            "pass 4: a command ran and a task program changed a file in pass 3, so every \
             selected task is checked again"
        );
    }

    /// The final line counts tasks, not commands: a task that ran commands in two
    /// passes and none in a third counts once, as ran, and not as cached.
    #[test]
    fn the_final_line_counts_tasks_that_ran() {
        let report = BuildReport {
            order: vec![task_id(&result(&[]).task)],
            passes: vec![
                Pass {
                    number: 1,
                    tasks: vec![result(&[true, false, false])],
                },
                Pass {
                    number: 2,
                    tasks: vec![result(&[true, true, false])],
                },
                Pass {
                    number: 3,
                    tasks: vec![result(&[false, false, false])],
                },
            ],
            outcome: BuildOutcome::Succeeded,
        };
        let counts = BuildCounts::of(&report);
        assert_eq!(
            (counts.tasks, counts.failed, counts.ran, counts.cached),
            (1, 0, 1, 0)
        );
        assert_eq!(
            progress::final_line(&report.outcome, &counts, 0),
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.0s"
        );
    }

    /// How long the test waits for a build that panicked to end.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// A build that panics while the signal thread waits for signals still ends:
    /// the delivery is closed while the panic unwinds, before the scope waits for
    /// that thread, and the panic reaches the caller. Without the close, the thread
    /// waits for a signal for good, and so does the scope, as kizz did when it could
    /// not start a thread during a build.
    #[test]
    fn a_panic_in_the_build_does_not_wait_for_the_signal_thread() {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            // A signal that nothing in the test process uses.
            let signals = Signals::new([SIGUSR2]).unwrap();
            let cancel = Cancellation::new();
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                with_interrupts(signals, &cancel, || -> u8 {
                    panic::resume_unwind(Box::new("the build could not start a thread"))
                })
            }));
            sender.send(outcome.is_err()).ok();
        });
        assert_eq!(
            receiver.recv_timeout(PATIENCE),
            Ok(true),
            "the build that panicked did not end"
        );
    }

    /// A build that ends normally returns its result after the signal thread ended.
    #[test]
    fn a_build_returns_its_result_after_the_signal_thread() {
        let signals = Signals::new([SIGUSR2]).unwrap();
        let cancel = Cancellation::new();
        assert_eq!(with_interrupts(signals, &cancel, || 7).unwrap(), 7);
        assert!(!cancel.is_cancelled());
    }

    /// When the signal thread cannot start, even after its retries, the build never
    /// runs, and the error names the thread and error 11 instead of a panic.
    #[test]
    fn a_signal_thread_that_cannot_start_is_an_error() {
        let signals = Signals::new([SIGUSR2]).unwrap();
        let cancel = Cancellation::new();
        let failures = fail_starts_named(11, Failure::Busy, "kizz-signals");
        let mut ran = false;
        let error = with_interrupts(signals, &cancel, || ran = true).unwrap_err();
        assert!(!ran);
        assert_eq!(failures.remaining(), 0);
        assert_eq!(error.error().raw_os_error(), Some(11));
        assert!(
            error.to_string().starts_with(
                "could not start the thread that handles Ctrl-C after 11 attempts in 22.3 seconds"
            ),
            "{error}"
        );
    }

    /// The short patience of the engine in the tests, in place of
    /// [`LOCK_PATIENCE`], so state that stays locked fails at once.
    const TEST_PATIENCE: Duration = Duration::from_millis(50);

    /// The output of a build of `engine`, which prints only the commands that run.
    fn output<'a>(
        engine: &'a Engine<'a>,
        store: &'a Store,
    ) -> Output<'a> {
        Output::new(
            Render {
                base: PathBuf::from("/w"),
                home: None,
                verbose: false,
            },
            Options {
                explain: false,
                verbose: false,
                engine: EngineOptions {
                    cache_unknown_syscalls: false,
                    fail_unchecked: false,
                    offline: false,
                    resolvers: Arc::new(crate::resolvers::NoResolvers),
                },
            },
            engine,
            store,
            Vec::new(),
            "kizz build",
        )
    }

    /// When the engine's state stays locked as a finished task's warnings are
    /// read, the reading is an error that names the state; the build prints it
    /// once, keeps the first error, and exits with [`USAGE_ERROR`] instead of
    /// success. A build whose warnings were read exits with 0. The engine waits
    /// only the tests' short patience, so the test takes a fraction of a second.
    #[test]
    fn warnings_that_stay_locked_are_printed_once_and_fail_the_build() {
        let started = Instant::now();
        let cache = tempfile::tempdir().unwrap();
        let store = Store::open(cache.path()).unwrap();
        let pool = WorkerPool::new().unwrap();
        let tracer = LinuxTracer::new();
        let engine = Engine::new(
            &tracer,
            &store,
            &StdioEcho,
            Cancellation::new(),
            None,
            &pool,
        )
        .with_lock_patience(TEST_PATIENCE);
        let report = BuildReport {
            order: Vec::new(),
            passes: Vec::new(),
            outcome: BuildOutcome::Succeeded,
        };

        let readable = output(&engine, &store);
        readable.task_finished(1, &result(&[]));
        assert!(!readable.had_unreadable());
        assert_eq!(readable.finish(&report), 0);

        let locked = output(&engine, &store);
        let held = engine.hold_warnings().unwrap();
        let error = locked.check_warnings().unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("could not lock the build's warnings for repeated reasons"),
            "{error}"
        );
        assert!(locked.unreadable(&error), "the first error was not printed");
        assert!(!locked.unreadable(&error), "the error was printed again");
        // A task that finishes while the state is still locked meets the error
        // again, which is neither printed nor kept.
        locked.task_finished(1, &result(&[]));
        drop(held);
        assert!(locked.had_unreadable());
        assert_eq!(locked.finish(&report), USAGE_ERROR);
        assert_eq!(locked.unreadable.take(), Some(error));
        assert!(
            started.elapsed() < LOCK_PATIENCE,
            "the test waited {:?}",
            started.elapsed()
        );
    }
}
