// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `kizz run` command: run one task by its name, once, with the Linux tracer
//! and the cache, showing each command and its output live ("Running one task
//! with `kizz run`").
//!
//! The command starts a session on a private clone of the cache database, as
//! `kizz build` does: it takes the cache lock only to recover the clones that
//! crashed runs left and to clone the database, saying what it waits for while
//! another process holds it. It then discovers the tasks under the current
//! directory, where a configuration error anywhere fails it with
//! [`USAGE_ERROR`]; selects the task named on the command line, the nearest one
//! winning, with an error for an unknown name or a tie; and runs it once through
//! `kizz_core::run` against the clone, with its arguments in `task.args`. No other
//! task runs, and no pass follows. At the end it closes the clone's database, takes
//! the cache lock again, merges the clone into the cache, and releases and deletes
//! the lock file; a merge that fails prints a notice and leaves the exit status as
//! the run's own.
//!
//! Output: for each command as it starts, a line tagged `run` with
//! `` `COMMAND` (step N): REASON ``, then its output live, as if every `run()` had
//! `stream = True`; for each cache hit, a line tagged `cached` with
//! `` `COMMAND` (step N) ``, then its stored output, standard error to standard
//! error and the rest to standard output. `--explain` prints the full reasons
//! under each of those lines instead of the one-line reason. A `fetch()` that
//! changed files gets a line that says how many once the run ends, and with
//! `--explain` every fetch, remote modules included, gets its full decision. The
//! task's `print()` lines print at once on standard output, its failure at once on
//! standard error, and each warning on standard error as it comes, the warnings
//! about unchecked exits once the run ends. The summary is one line,
//! `VERDICT: TASK; N commands ran, M cached`, and every warning is then repeated
//! in a summary on standard error. `--no-cache` runs every command, as
//! if each had `always = True`, and still records each result; nothing forces
//! caching.
//!
//! `--quiet` prints what a build prints instead ("Output of a build"): no live
//! output and no replay of stored output; when the run ends, the task line and the
//! lines of its steps that ran, or the `ok:` line when every step came from the
//! cache; the held failure block; the held warnings, one line per kind; and the
//! final line, `VERDICT: 1 task, F failed, R ran, C cached  time`, with the
//! verdict `run succeeded`, `run failed` or `run interrupted`. `--verbose` adds
//! what it adds to a build, `--no-cache` shows the status `always`, and the global
//! `kizz --quiet` still only leaves out the banner.
//!
//! Report: `--output=FILE` writes the observation report of `kizz execute` for the
//! commands of the run once it ends, in the form that `--json` and `--compact`
//! choose, as `kizz execute` writes its own: each command that ran is the root of
//! its own process tree, each cache hit is listed as cached, without
//! observations, and the task program's own accesses are an entry of their own,
//! named as output names the task, and the task's fetches, remote modules
//! included, are listed with how kizz decided each. Only then does the engine ask
//! the tracer for process trees. `--compact` or `--json` without `--output`, and an
//! `--output` that names a directory or a file in a directory that does not
//! exist, are usage
//! errors, checked before the cache lock is taken, so nothing waits and nothing
//! runs. The report is written into `--output` in place when it exists, or to a
//! new file in its directory renamed to it, whether the run succeeded, failed or
//! was interrupted; it is not written when kizz could not run the task at all,
//! such as for an unknown name or
//! a cache that cannot be used. A report that cannot be written is an error, and a
//! run that otherwise succeeded then exits with [`USAGE_ERROR`]; any other status
//! stays what the run gave.
//!
//! Exit status: 0 when the task succeeds, [`TASK_FAILED`] when it fails,
//! [`USAGE_ERROR`] for usage and configuration errors, an unknown name, a tie, and
//! a cache that cannot be used, and [`INTERRUPTED`] when interrupted. Ctrl-C works
//! as in a build: the running command receives the interrupt once, nothing new
//! starts, its result is not cached, and kizz merges its clone, releases the lock
//! and exits with [`INTERRUPTED`]. Every line goes through the `ui` helpers, which drop a
//! write that fails ("Kizz never panics").
//!
//! Interactive tasks ("Interactive tasks"): for a task marked `interactive=true`,
//! `--quiet` and then `--output` are usage errors, with [`USAGE_ERROR`], found
//! once the task is selected, after the session has started, and before anything
//! of the task runs; the global `kizz --quiet` is allowed. Then the engine checks
//! that kizz's standard input is a terminal, and fails the task with
//! [`TASK_FAILED`] before its program starts when it is not. While a command
//! marked interactive runs, kizz handles signals as `kizz execute` does, through
//! the `signals` module: Ctrl-C and `SIGQUIT` belong to the command and do not
//! cancel the run, and `SIGTERM` and `SIGHUP` are forwarded to it once and end
//! the run with [`INTERRUPTED`] once it has ended. Outside such a command, signals
//! act as in every task.

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};

use kizz_core::{
    BuildEvents, Engine, Render, ReportFormat, ReportMode, RunReport, StepDecision, StepError,
    StepEvents, StepOutcome, Task, TaskInfo, detail_lines, select_by_name, task_label,
};
use kizz_store::{Store, cache_dir_from_env};
use kizz_trace::{AbsolutePath, Cancellation, CapturedOutput, StdioEcho};
use kizz_trace_linux::LinuxTracer;
use signal_hook::consts::SIGINT;

use crate::{
    build::{
        self, Output, failure, interrupt_signals, load_project, print_warnings,
        with_interrupts_unless, worker_pool, worse,
    },
    cli::{INTERRUPTED, TASK_FAILED, USAGE_ERROR},
    execute::{checked_output, replace},
    fetchers,
    resolvers::with_resolver_set,
    session,
    signals::InteractiveSignals,
    ui,
};

/// The error of `--compact` or `--json` without `--output`.
const REPORT_NEEDS_OUTPUT: &str =
    "--compact and --json shape the report that --output writes, so they need --output";

/// What `kizz run` runs, and how.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command-line flags of `kizz run`"
)]
pub(crate) struct Options {
    /// The name of the task.
    pub name: String,
    /// The task's arguments, which its program reads as `task.args`.
    pub args: Vec<String>,
    /// Run every command of the task, as if each had `always = True`.
    pub no_cache: bool,
    /// Print what a build prints, with no live output and no replayed output,
    /// `kizz run --quiet`.
    pub quiet: bool,
    /// The file that the observation report is written to, `--output`, if any.
    pub output: Option<PathBuf>,
    /// Whether the report combines every process's observations, `--compact`.
    pub compact: bool,
    /// Whether the report is JSON, `--json`.
    pub json: bool,
    /// The options that `kizz run` shares with `kizz build`: `--explain`,
    /// `--fail-unchecked`, `--cache-unknown-syscalls`, and `--verbose`.
    pub build: build::Options,
}

/// Where and how `kizz run --output` writes its observation report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Destination {
    /// The absolute path of the file that the report is written to.
    path: PathBuf,
    /// Text or JSON, as `--json` chooses.
    format: ReportFormat,
    /// Hierarchical or compact, as `--compact` chooses.
    mode: ReportMode,
}

/// Where the report of `options` goes, checked against the working directory
/// `cwd`: `None` without `--output`.
///
/// # Errors
///
/// A message when `--compact` or `--json` is given without `--output`, or when
/// `--output` names a directory or a file in a directory that does not exist.
fn destination(
    cwd: &Path,
    options: &Options,
) -> Result<Option<Destination>, String> {
    let Some(output) = &options.output else {
        return if options.compact || options.json {
            Err(REPORT_NEEDS_OUTPUT.to_owned())
        } else {
            Ok(None)
        };
    };
    Ok(Some(Destination {
        path: checked_output(cwd, output)?,
        format: if options.json {
            ReportFormat::Json
        } else {
            ReportFormat::Text
        },
        mode: if options.compact {
            ReportMode::Compact
        } else {
            ReportMode::Hierarchical
        },
    }))
}

/// Run the task that `options` names under the current directory once, and return
/// the exit status.
pub(crate) fn run(options: &Options) -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            return failure(&format!("cannot read the current directory: {error}"));
        },
    };
    // The report's options are checked before the cache lock is taken, so a usage
    // error never waits for another process.
    let destination = match destination(&cwd, options) {
        Ok(destination) => destination,
        Err(message) => return failure(&message),
    };
    let cache = match cache_dir_from_env() {
        Ok(cache) => cache,
        Err(error) => return failure(&error.to_string()),
    };
    let session = match session::start(&cache) {
        Ok(session) => session,
        Err(message) => return failure(&message),
    };
    // From here on, Ctrl-C cancels the run instead of killing kizz, so kizz can
    // close the clone's database and merge it into the cache, as a build does.
    let signals = match interrupt_signals(SIGINT) {
        Ok(signals) => signals,
        Err(error) => {
            ui::print_error(&format!("cannot handle Ctrl-C: {error}"));
            return ExitCode::from(session.end(USAGE_ERROR));
        },
    };
    let cancel = Cancellation::new();
    // Ctrl-C while a command marked interactive runs belongs to that command
    // ("Interactive tasks"), which this tells the signal thread.
    let interactive = InteractiveSignals::new();
    // When the signal thread cannot start, the run never starts: the session still
    // ends, so its clone is merged and deleted.
    let mut pending = Some(session);
    let status = match with_interrupts_unless(signals, &cancel, &interactive, || {
        pending.take().map_or(USAGE_ERROR, |session| {
            let status = run_named(
                session.store(),
                &cwd,
                options,
                destination.as_ref(),
                Stops {
                    cancel: &cancel,
                    interactive: &interactive,
                },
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

/// How the run is stopped: the cancellation of its commands, and the state of
/// the signals around its commands marked interactive.
#[derive(Debug, Clone, Copy)]
struct Stops<'s> {
    /// Stops the running command and starts nothing new when set.
    cancel: &'s Cancellation,
    /// Which signals belong to a running command marked interactive.
    interactive: &'s InteractiveSignals,
}

/// Discover the tasks under `cwd`, select the one that `options` names, run it
/// once with `store`, and write its report to `destination`, if any; return the
/// exit status. For a task marked interactive, `--quiet` and `--output` are
/// usage errors, found before anything of the task runs; otherwise the handlers
/// of the signals of its interactive commands are installed before it runs.
fn run_named(
    store: &Store,
    cwd: &Path,
    options: &Options,
    destination: Option<&Destination>,
    stops: Stops<'_>,
) -> u8 {
    let Some(pool) = worker_pool() else {
        return USAGE_ERROR;
    };
    let Some(project) = load_project(cwd, &pool) else {
        return USAGE_ERROR;
    };
    // Under `--quiet`, the warnings that belong to no task are held, as a build
    // holds them, and printed whole when the run ends.
    let (warnings, loose) = if options.quiet {
        (
            Vec::new(),
            project.warnings.iter().map(ToString::to_string).collect(),
        )
    } else {
        (print_warnings(&project.warnings), Vec::new())
    };
    let task = match select(&project.tasks, options, stops) {
        Ok(task) => task,
        Err(message) => {
            for message in &loose {
                ui::print_warning(message);
            }
            ui::print_error(&message);
            ui::print_warning_summary(&warnings);
            return USAGE_ERROR;
        },
    };
    let home = home_directory();
    let caller: BTreeMap<String, String> = env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let tracer = LinuxTracer::new();
    let engine = Engine::new(
        &tracer,
        store,
        &StdioEcho,
        stops.cancel.clone(),
        home.as_deref()
            .and_then(|home| AbsolutePath::new(home).ok()),
        &pool,
    )
    .with_run_directory(cwd)
    .with_cache_unknown_system_calls(options.build.engine.cache_unknown_syscalls)
    .with_fail_unchecked(options.build.engine.fail_unchecked)
    .with_offline(options.build.engine.offline)
    .with_no_cache(options.no_cache)
    .with_echo_every_step(!options.quiet)
    .with_command_name("kizz run")
    .with_report(destination.is_some())
    .with_fetchers(fetchers::registry(&caller, &store.fetch_files().git_dir()));
    let engine = with_resolver_set(engine, &*options.build.engine.resolvers);
    let render = Render {
        base: cwd.to_path_buf(),
        home,
        verbose: options.build.verbose,
    };
    let live = Live {
        render: render.clone(),
        explain: options.build.explain,
        stops,
    };
    let output = Output::new(
        render.clone(),
        options.build.clone(),
        &engine,
        store,
        warnings,
        "kizz run",
    );
    let output = if options.quiet {
        output.holding_warnings(loose)
    } else {
        output
    };
    let quiet = QuietSteps {
        output: &output,
        task: &task,
    };
    let events: &dyn StepEvents = if options.quiet { &quiet } else { &live };
    let status = match kizz_core::run(&engine, &task, &caller, &output, events) {
        Ok(report) => {
            let status = if options.quiet {
                output.finish_run(&report)
            } else {
                finish(&output, &render, &report)
            };
            match destination {
                Some(destination) => write_report(destination, &render, &report, status),
                None => status,
            }
        },
        Err(error) => {
            ui::print_error(&format!("cannot use the cache: {error}"));
            output.print_held_warnings();
            USAGE_ERROR
        },
    };
    ui::print_warning_summary(&output.take_warnings());
    status
}

/// The caller's home directory, `HOME`, when it is an absolute path.
fn home_directory() -> Option<PathBuf> {
    env::var_os(kizz_store::location::HOME)
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// The task of `tasks` that `options` names, with its arguments, once
/// [`prepare_interactive`] accepted it.
///
/// # Errors
///
/// The message of an unknown or ambiguous name, a path that is not absolute, or
/// what [`prepare_interactive`] refuses.
fn select(
    tasks: &[Task],
    options: &Options,
    stops: Stops<'_>,
) -> Result<TaskInfo, String> {
    let task = select_by_name(tasks, &options.name).map_err(|error| error.to_string())?;
    let task = TaskInfo::for_run(task, options.args.clone()).map_err(|error| error.to_string())?;
    prepare_interactive(options, &task, stops)?;
    Ok(task)
}

/// The error of `kizz run --quiet` for the interactive task `task`.
fn quiet_refused(task: &str) -> String {
    format!(
        "--quiet cannot run the interactive task `{task}`: its interactive commands have \
         the terminal and show their output as they run, which --quiet would hold"
    )
}

/// The error of `kizz run --output` for the interactive task `task`.
fn output_refused(task: &str) -> String {
    format!(
        "--output cannot run the interactive task `{task}`: every command of an \
         interactive task runs untraced, so there is nothing to observe"
    )
}

/// For a task marked interactive, refuse `--quiet` and then `--output`, the
/// options of `kizz run` that such a task cannot have, and install the handlers
/// of the signals of its interactive commands; nothing for any other task.
///
/// # Errors
///
/// The message of the refused option, which names it and the task, or of the
/// signals that cannot be handled.
fn prepare_interactive(
    options: &Options,
    task: &TaskInfo,
    stops: Stops<'_>,
) -> Result<(), String> {
    if !task.interactive {
        return Ok(());
    }
    let name = task.display_name();
    if options.quiet {
        return Err(quiet_refused(&name));
    }
    if options.output.is_some() {
        return Err(output_refused(&name));
    }
    stops.interactive.install(stops.cancel).map_err(|error| {
        format!("cannot handle the signals of the interactive task `{name}`: {error}")
    })
}

/// Follows the steps of `kizz run --quiet` as a build follows them, in its one
/// pass: under `--verbose`, a `started` line, then the step line and its captured
/// output; on a terminal, the live status line. A cache hit prints nothing, and no
/// stored output is replayed.
struct QuietSteps<'o, 'a> {
    /// The output of the run, which prints as a build's.
    output: &'o Output<'a>,
    /// The task that runs.
    task: &'o TaskInfo,
}

impl StepEvents for QuietSteps<'_, '_> {
    fn step_started(
        &self,
        decision: &StepDecision,
    ) {
        BuildEvents::step_started(self.output, 1, self.task, decision);
    }

    fn step_finished(
        &self,
        decision: &StepDecision,
        result: &Result<StepOutcome, StepError>,
    ) {
        BuildEvents::step_finished(self.output, 1, self.task, decision, result);
    }
}

/// Write the observation report of the run `report` to `destination`, with its task
/// program named as `render` names the task, and return the exit status: `status`,
/// the run's own, or, when the report cannot be written, after kizz prints the
/// error, [`USAGE_ERROR`] for a run that succeeded, whose status is 0, and
/// `status` otherwise.
fn write_report(
    destination: &Destination,
    render: &Render,
    report: &RunReport,
    status: u8,
) -> u8 {
    let task = render.task(&task_label(&report.result.task));
    let Some(observed) = report.explained_report(&task, render) else {
        return status;
    };
    let text = observed.render(destination.format, destination.mode);
    match replace(&destination.path, text.as_bytes()) {
        Ok(()) => status,
        Err(error) => {
            ui::print_error(&format!(
                "cannot write the report to {}: {error}",
                destination.path.display()
            ));
            if status == 0 { USAGE_ERROR } else { status }
        },
    }
}

/// Print the warnings of the run `report`, its failure, the unchecked exits, how it
/// ended and its summary, rendered with `render`; return the exit status.
fn finish(
    output: &Output<'_>,
    render: &Render,
    report: &RunReport,
) -> u8 {
    let task = render.task(&task_label(&report.result.task));
    output.print_fetches(&task, &report.result);
    if let Err(error) = output.check_warnings() {
        output.unreadable(&error);
    }
    if let Err(failed) = &report.result.result {
        ui::print_task_failure(&task, &failed.to_string());
    }
    for step in report.unchecked() {
        output.warn(output.unchecked(&step));
    }
    if report.denial.is_some() {
        ui::print_error(
            "the run stopped at a denied network call: it started nothing new, and the denied \
             run was not recorded",
        );
    }
    let (verdict, status) = if report.interrupted {
        ui::print_error(
            "the run was interrupted: it started nothing new, the running command was \
             interrupted, and its result was not cached",
        );
        ("run interrupted", INTERRUPTED)
    } else if report.succeeded() {
        ("run succeeded", 0)
    } else {
        let missing: Vec<String> = report
            .result
            .missing
            .iter()
            .map(|path| format!("`{}`", render.path(path)))
            .collect();
        ui::print_failed_task(&task, &missing);
        ("run failed", TASK_FAILED)
    };
    let (ran, cached) = report.command_counts();
    ui::print_summary(&summary_line(verdict, &task, ran, cached));
    if output.had_unreadable() {
        worse(status)
    } else {
        status
    }
}

/// The summary line of a run: `VERDICT: TASK; N commands ran, M cached`.
fn summary_line(
    verdict: &str,
    task: &str,
    ran: usize,
    cached: usize,
) -> String {
    format!(
        "{verdict}: {task}; {} ran, {cached} cached",
        ui::count(ran, "command")
    )
}

/// Prints each step of the run as it starts or comes from the cache, and tells
/// the signals when a command marked interactive starts and ends.
struct Live<'s> {
    /// How commands and reasons read.
    render: Render,
    /// Print the full reasons under each step, `--explain`.
    explain: bool,
    /// The cancellation of the run and the state of its signals.
    stops: Stops<'s>,
}

impl Live<'_> {
    /// The step `decision` as its line names it: `` `COMMAND` (step N) ``.
    fn named(decision: &StepDecision) -> String {
        format!(
            "`{}` (step {})",
            decision.command,
            decision.position.saturating_add(1)
        )
    }

    /// Print the full reasons of `decision` under its line, with `--explain`.
    fn details(
        &self,
        decision: &StepDecision,
    ) {
        if self.explain {
            for line in self.render.full(&decision.verdict) {
                ui::print_detail(&line);
            }
        }
    }
}

impl StepEvents for Live<'_> {
    /// Print the step's line, with `--verbose` its `inline_shell_reason` when it
    /// gave one, and, with `--explain`, its reasons; a command marked interactive
    /// then has its signals, as `kizz execute` handles them, until it ends.
    fn step_started(
        &self,
        decision: &StepDecision,
    ) {
        let named = Self::named(decision);
        if self.explain {
            ui::print_run(&named);
        } else {
            ui::print_run(&format!(
                "{named}: {}",
                self.render.one_line(&decision.verdict)
            ));
        }
        if self.render.verbose
            && let Some(reason) = &decision.inline_shell_reason
        {
            ui::print_detail(&format!("inline shell reason: {reason}"));
        }
        self.details(decision);
        if decision.interactive {
            self.stops.interactive.started();
        }
    }

    fn step_cached(
        &self,
        decision: &StepDecision,
        result: &Result<StepOutcome, StepError>,
    ) {
        ui::print_cached(&Self::named(decision));
        self.details(decision);
        if let Ok(outcome) = result {
            replay(&outcome.output);
        }
    }

    /// The end of a command marked interactive, which cancels the run when a
    /// `SIGTERM` or `SIGHUP` was forwarded to it; then, with `--explain`, the files
    /// that the step's run rewrote itself after it first read them, under its
    /// output, once the run knows them.
    fn step_finished(
        &self,
        decision: &StepDecision,
        _result: &Result<StepOutcome, StepError>,
    ) {
        if decision.interactive {
            self.stops.interactive.finished(self.stops.cancel);
        }
        if !self.explain {
            return;
        }
        if let Some(detail) = self.render.rewrote(&decision.rewritten) {
            for line in detail_lines(&detail, None) {
                ui::print_detail(&line);
            }
        }
    }
}

/// Print the stored output `output` of a cache hit: standard error to standard
/// error, and standard output, or the merged output, to standard output.
fn replay(output: &CapturedOutput) {
    match output {
        CapturedOutput::Split { stdout, stderr } => {
            ui::print_output(stdout);
            ui::print_error_output(stderr);
        },
        CapturedOutput::Merged { output } => ui::print_output(output),
    }
}

/// Unit tests for the lines of `kizz run`.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{fs, path::PathBuf};

    use kizz_core::{ReportFormat, ReportMode, StepDecision};
    use kizz_store::Verdict;

    use super::{Destination, Live, Options, REPORT_NEEDS_OUTPUT, destination, summary_line};
    use crate::build;

    /// The options of `kizz run lint` with `output`, `--compact` when `compact` is
    /// set and `--json` when `json` is set.
    fn options(
        output: Option<&str>,
        compact: bool,
        json: bool,
    ) -> Options {
        Options {
            name: "lint".to_owned(),
            args: Vec::new(),
            no_cache: false,
            quiet: false,
            output: output.map(PathBuf::from),
            compact,
            json,
            build: build::Options {
                explain: false,
                verbose: false,
                engine: build::EngineOptions {
                    cache_unknown_syscalls: false,
                    fail_unchecked: false,
                    offline: false,
                    resolvers: std::sync::Arc::new(crate::resolvers::NoResolvers),
                },
            },
        }
    }

    /// Without `--output` there is no report, and `--compact` or `--json` alone is
    /// an error; `--output` resolves against the working directory, with text and
    /// hierarchical by default and each option choosing its form; a file in a
    /// directory that does not exist and a directory are errors.
    #[test]
    fn the_report_options_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::create_dir(cwd.join("sub")).unwrap();
        assert_eq!(destination(cwd, &options(None, false, false)), Ok(None));
        for (compact, json) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                destination(cwd, &options(None, compact, json)),
                Err(REPORT_NEEDS_OUTPUT.to_owned())
            );
        }
        for (compact, json, format, mode) in [
            (false, false, ReportFormat::Text, ReportMode::Hierarchical),
            (true, false, ReportFormat::Text, ReportMode::Compact),
            (false, true, ReportFormat::Json, ReportMode::Hierarchical),
            (true, true, ReportFormat::Json, ReportMode::Compact),
        ] {
            assert_eq!(
                destination(cwd, &options(Some("report"), compact, json)),
                Ok(Some(Destination {
                    path: cwd.join("report"),
                    format,
                    mode,
                }))
            );
        }
        let missing = destination(cwd, &options(Some("missing/report"), false, false)).unwrap_err();
        assert!(
            missing.starts_with("the directory of --output does not exist"),
            "{missing}"
        );
        let directory = destination(cwd, &options(Some("sub"), false, true)).unwrap_err();
        assert!(
            directory.starts_with("--output names a directory"),
            "{directory}"
        );
    }

    /// A step is named by its command and its position, counting from 1.
    #[test]
    fn a_step_is_named_by_its_command_and_position() {
        let decision = StepDecision {
            position: 2,
            command: "tool a b".to_owned(),
            verdict: Verdict::Cached,
            duration_nanos: None,
            previous_duration_nanos: None,
            rewritten: Vec::new(),
            interactive: false,
            denied: false,
            lookups: None,
            refusals: std::collections::BTreeSet::new(),
            inline_shell_reason: None,
        };
        assert_eq!(Live::named(&decision), "`tool a b` (step 3)");
    }

    /// The summary is one line, without passes.
    #[test]
    fn the_summary_is_one_line_without_passes() {
        assert_eq!(
            summary_line("run succeeded", "kizz.md:3 (Lint)", 1, 2),
            "run succeeded: kizz.md:3 (Lint); 1 command ran, 2 cached"
        );
        assert_eq!(
            summary_line("run failed", "kizz.md:3 (Lint)", 0, 0),
            "run failed: kizz.md:3 (Lint); 0 commands ran, 0 cached"
        );
    }
}
