// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The progress lines of a build ("Output of a build"): the line of a task that
//! ran and the lines of its steps, the line that counts the fully cached tasks,
//! the times they show, and the final line with its counts.
//!
//! Lines are plain text for output that is not a terminal: fields separated by
//! exactly two spaces, with no padding. The status of a line comes from
//! [`Render::status`]; times read `0.4s`, `41.2s`, `1m12s` or `1h02m` ([`time`]).
//!
//! * [`task_line`], [`task_block`] and [`task_lines`]: `task  file:line  [pass N] status
//!   OK|FAIL  this-time[ / last-time]`, then one line for each fetch that changed files
//!   and each step that ran, indented by two spaces; a task's one step line whose status
//!   is the task's has no status ([`bare_step`]). With `--verbose`, the detail of each
//!   status follows the line that carries it ([`verbose_detail`]).
//! * [`step_line`]: `step N  command  status  OK|FAIL  time`, the command on one line,
//!   escaped and cut in its middle ([`command_text`]); [`fetch_step_line`]: `fetch <kind>
//!   <canonical URL>  <what changed or the error>  OK|FAIL  time`.
//! * [`ok_line`]: `ok: N tasks unchanged  T`, left out when N is 0.
//! * [`progress_runs`]: the runs of a [`BuildReport`] that have a line, and
//!   [`BuildCounts`]: the counts of the final line, which [`final_line`] writes.
//! * [`held_failures`]: the tasks failing when a build ends, in failure order, and
//!   [`failure_block`]: the block printed for each, once, when the build ends
//!   ("Failures"): `━━ FAIL task  file:line  [pass N]  [step N] ━━`, then the command,
//!   its working directory, how it ended and the `expect` that rejected it, the paths
//!   looked for and not found, the task's `print()` lines, the last
//!   [`BLOCK_OUTPUT_LINES`] lines of each output stream, and the Starlark error.

use std::collections::{BTreeMap, BTreeSet};

use kizz_store::{FetchExplanation, TaskId, Verdict};
use kizz_trace::{CapturedOutput, Termination};

use crate::{
    build::{BuildOutcome, BuildReport, TaskResult, task_id},
    explain::StepDecision,
    render::{Detail, Entry, Render, VERBOSE_ENTRIES, counted, detail_lines},
    report::connection_text,
    runtime::{TaskFailure, TaskInfo, UncheckedExit, unchecked_headline},
    why::{lookup_note, omitted_text, signal_name, text_lines},
};

/// The separator between the fields of a line when standard output is not a
/// terminal.
pub const SEPARATOR: &str = "  ";

/// The most characters a step's command shows: a longer command is cut in its
/// middle to this many, with `…` in place of what was cut.
pub const COMMAND_WIDTH: usize = 72;

/// The characters of a longer command kept before the `…`; the rest of
/// [`COMMAND_WIDTH`], less the `…`, are kept from its end.
const COMMAND_HEAD: usize = 36;

/// A step time under this many nanoseconds, 0.1 s, is left out of its line.
pub const STEP_TIME_FLOOR_NANOS: u64 = 100_000_000;

/// Nanoseconds in a tenth of a second.
const NANOS_PER_TENTH: u64 = 100_000_000;

/// Half of [`NANOS_PER_TENTH`], to round to the nearest tenth.
const HALF_TENTH: u64 = 50_000_000;

/// Nanoseconds in a second.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Half of [`NANOS_PER_SECOND`], to round to the nearest second.
const HALF_SECOND: u64 = 500_000_000;

/// A time as lines show it: tenths of a second under a minute, such as `0.4s` and
/// `41.2s`; minutes and seconds under an hour, such as `1m12s`; and hours and
/// minutes above, such as `1h02m`.
#[must_use]
pub fn time(nanos: u64) -> String {
    let tenths = nanos.saturating_add(HALF_TENTH) / NANOS_PER_TENTH;
    if tenths < 600 {
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    let seconds = nanos.saturating_add(HALF_SECOND) / NANOS_PER_SECOND;
    if seconds < 3600 {
        return format!("{}m{:02}s", seconds / 60, seconds % 60);
    }
    let minutes = seconds / 60;
    format!("{}h{:02}m", minutes / 60, minutes % 60)
}

/// Whether two times differ enough for a line to show both: by more than 20% of
/// the larger and by more than 1 s.
#[must_use]
pub const fn times_differ(
    this: u64,
    last: u64,
) -> bool {
    let difference = this.abs_diff(last);
    let larger = if this > last { this } else { last };
    difference > NANOS_PER_SECOND && difference.saturating_mul(5) > larger
}

/// The time field of a line: `this`, then ` / last` when there is a last time and
/// [`times_differ`] says the two differ enough.
#[must_use]
pub fn time_field(
    this: u64,
    last: Option<u64>,
) -> String {
    match last {
        Some(last) if times_differ(this, last) => format!("{} / {}", time(this), time(last)),
        Some(_) | None => time(this),
    }
}

/// The time field of a step line, or `None` when the step has no time or its time
/// is under 0.1 s, so the line leaves out the field and its separator.
#[must_use]
pub fn step_time_field(
    this: Option<u64>,
    last: Option<u64>,
) -> Option<String> {
    this.filter(|nanos| *nanos >= STEP_TIME_FLOOR_NANOS)
        .map(|nanos| time_field(nanos, last))
}

/// A command as a step line shows it, on one line: every control character
/// escaped, such as a newline as `\n` and a tab as `\t`, and a command longer than
/// [`COMMAND_WIDTH`] characters cut in its middle to that many: its first
/// characters, `…`, and its last ones, so that the program and the last arguments
/// stay visible. Characters are counted, not bytes, and no character is split.
#[must_use]
pub fn command_text(command: &str) -> String {
    let escaped = escaped(command);
    let length = escaped.chars().count();
    if length <= COMMAND_WIDTH {
        return escaped;
    }
    let tail = COMMAND_WIDTH.saturating_sub(COMMAND_HEAD).saturating_sub(1);
    let mut cut: String = escaped.chars().take(COMMAND_HEAD).collect();
    cut.push('…');
    cut.extend(escaped.chars().skip(length.saturating_sub(tail)));
    cut
}

/// `text` on one line: every control character escaped, such as a newline as `\n`
/// and a tab as `\t`.
fn escaped(text: &str) -> String {
    let mut escaped = String::new();
    for character in text.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}

/// `OK`, or `FAIL` when `failed`.
const fn ok_text(failed: bool) -> &'static str {
    if failed { "FAIL" } else { "OK" }
}

/// The `file:line` of a task: the path of its `kizz.md` as `render` shows paths,
/// and the line of its opening fence.
#[must_use]
pub fn file_line(
    render: &Render,
    task: &TaskInfo,
) -> String {
    format!("{}:{}", render.path(task.file.as_path()), task.line)
}

/// The pass field of a run in pass `pass`: `pass N` from pass 2 on, and `None` in
/// pass 1.
#[must_use]
pub fn pass_field(pass: usize) -> Option<String> {
    (pass >= 2).then(|| format!("pass {pass}"))
}

/// The line of the step `decision` of a run whose failing step, if any, is
/// `failed_step`: `  step N  command  status  OK|FAIL  time`, indented by two
/// spaces, without the time field when [`step_time_field`] gives none.
#[must_use]
pub fn step_line(
    render: &Render,
    decision: &StepDecision,
    failed_step: Option<u32>,
) -> String {
    step_line_with(render, decision, failed_step, true)
}

/// The line of the step `decision`, as [`step_line`] gives it, with its status
/// only when `status` says so: the line of a task's one step line whose status
/// is the task's ([`bare_step`]) reads `  step N  command  OK|FAIL  time`.
#[must_use]
pub fn step_line_with(
    render: &Render,
    decision: &StepDecision,
    failed_step: Option<u32>,
    status: bool,
) -> String {
    let mut fields = vec![
        format!("step {}", decision.position.saturating_add(1)),
        command_text(&decision.command),
    ];
    if status {
        fields.push(decision_status(render, decision));
    }
    fields.push(ok_text(failed_step == Some(decision.position)).to_owned());
    fields.extend(step_time_field(
        decision.duration_nanos,
        decision.previous_duration_nanos,
    ));
    format!("{SEPARATOR}{}", fields.join(SEPARATOR))
}

/// The detail of the step `decision` under a progress line, as `--verbose` prints
/// it: the full reasons of a step that ran, then the files its run rewrote itself,
/// each list cut at [`VERBOSE_ENTRIES`] entries ([`Render::decision_detail`]),
/// each line indented by `indent`; none for a step from the cache.
#[must_use]
pub fn verbose_detail(
    render: &Render,
    decision: &StepDecision,
    indent: &str,
) -> Vec<String> {
    if !step_ran(decision) {
        return Vec::new();
    }
    render
        .decision_detail(decision, Some(VERBOSE_ENTRIES))
        .into_iter()
        .map(|line| format!("{indent}{line}"))
        .collect()
}

/// The lines that `--verbose` prints, after the step line of the step `decision`
/// that ran: first `inline shell reason: TEXT` when its `run()` gave an
/// `inline_shell_reason`; then, for what its command did through DNS, without the
/// task's prefix: `looked up NAME: NOTE` for each name that it looked up, the name
/// escaped as [`command_text`] escapes it and the note as `kizz why` writes it
/// ([`lookup_note`]); then, when the command looked up more names than its record
/// keeps, the line of the lookups past the cap as `kizz why` writes it
/// ([`omitted_text`]); then `refused softly: TARGET: KIND` for each call that the
/// tracer refused softly, the target as the observation report shows a
/// connection. None for a step from the cache.
#[must_use]
pub fn lookup_lines(decision: &StepDecision) -> Vec<String> {
    if !step_ran(decision) {
        return Vec::new();
    }
    let mut lines: Vec<String> = decision
        .inline_shell_reason
        .iter()
        .map(|reason| format!("inline shell reason: {reason}"))
        .collect();
    if let Some(lookups) = &decision.lookups {
        lines.extend(lookups.names.iter().map(|looked_up| {
            format!(
                "looked up {}: {}",
                escaped(&looked_up.name),
                lookup_note(looked_up)
            )
        }));
        if lookups.omitted != 0 {
            lines.push(omitted_text(lookups.omitted));
        }
    }
    lines.extend(decision.refusals.iter().map(|refusal| {
        format!(
            "refused softly: {}: {}",
            connection_text(&refusal.target),
            refusal.kind
        )
    }));
    lines
}

/// The line of the fetch `fetch`, which took `nanos`, as a step of its task:
/// `  fetch  <kind> <canonical URL>  <text>  OK|FAIL  time`. The text is the
/// fetch's one-line output ([`Render::fetch_line`]), or `error` for a fetch that
/// failed. A fetch that succeeded and changed no file has no line.
#[must_use]
pub fn fetch_step_line(
    fetch: &FetchExplanation,
    error: Option<&str>,
    nanos: u64,
) -> Option<String> {
    let (text, failed) = match error {
        Some(error) => (error.to_owned(), true),
        None => (Render::fetch_line(fetch)?, false),
    };
    let mut fields = vec![
        "fetch".to_owned(),
        Render::fetch_named(fetch),
        text,
        ok_text(failed).to_owned(),
    ];
    fields.extend(step_time_field(Some(nanos), None));
    Some(format!("{SEPARATOR}{}", fields.join(SEPARATOR)))
}

/// Whether the decision `decision` ran its command, instead of coming from the
/// cache.
const fn step_ran(decision: &StepDecision) -> bool {
    matches!(decision.verdict, Verdict::Ran(_))
}

/// Whether the decision `decision` restored cached outputs onto disk.
const fn step_restored(decision: &StepDecision) -> bool {
    matches!(decision.verdict, Verdict::Restored { .. })
}

/// Whether the decision `decision` ran a command or restored cached outputs.
const fn step_active(decision: &StepDecision) -> bool {
    step_ran(decision) || step_restored(decision)
}

/// The fetches of `result` that changed files, each with how long it took.
pub(crate) fn changed_fetches(result: &TaskResult) -> Vec<(&FetchExplanation, u64)> {
    result
        .fetches
        .iter()
        .enumerate()
        .filter(|(_, fetch)| fetch.changed_files() > 0)
        .map(|(index, fetch)| (fetch, result.fetch_nanos.get(index).copied().unwrap_or(0)))
        .collect()
}

/// The status of the step `decision` ("Statuses"): `denied` when the tracer
/// denied a network call of its command, and otherwise the status of its verdict
/// ([`Render::status`]).
#[must_use]
pub fn decision_status(
    render: &Render,
    decision: &StepDecision,
) -> String {
    if decision.denied {
        "denied".to_owned()
    } else {
        render.status(&decision.verdict)
    }
}

/// The status of a run of a task ("Statuses"): the status of its first step that
/// ran, so `changed (2 read, 1 probe)`, which counts the step's changed inputs by
/// access kind, for a step that ran because inputs changed; for a run that ran no
/// command, `program changed` when its program changed a file other than through
/// a fetch, else `changed (N files)`, which counts the files that its first fetch
/// that changed files wrote, else `failed before` when it failed again from the
/// cache (the step it failed at was cached), else `program changed` when it
/// failed outside a command, a `run()` that failed before starting its command
/// included, and `unchanged` when nothing ran and nothing failed.
#[must_use]
pub fn task_status(
    render: &Render,
    result: &TaskResult,
) -> String {
    if let Some(decision) = result.decisions.iter().find(|decision| step_ran(decision)) {
        return decision_status(render, decision);
    }
    if let Some(decision) = result
        .decisions
        .iter()
        .find(|decision| step_restored(decision))
    {
        return decision_status(render, decision);
    }
    if result.program_changed {
        return "program changed".to_owned();
    }
    if let Some(fetch) = result
        .fetches
        .iter()
        .find(|fetch| fetch.changed_files() > 0)
    {
        let files = usize::try_from(fetch.changed_files()).unwrap_or(usize::MAX);
        return counted("changed", files, "file");
    }
    if result.result.is_ok() {
        return "unchanged".to_owned();
    }
    let replayed = result.failed_step.is_some_and(|position| {
        result.decisions.iter().any(|decision| {
            decision.position == position
                && matches!(decision.verdict, Verdict::Cached | Verdict::Restored { .. })
        })
    });
    if replayed {
        "failed before".to_owned()
    } else {
        "program changed".to_owned()
    }
}

/// The time of a run of a task, in nanoseconds: the sum of the times of its steps
/// that ran, and of its fetches that changed files; and its last time: the sum of
/// the last times of those steps, only when every command among them has one.
#[must_use]
pub fn task_times(result: &TaskResult) -> (u64, Option<u64>) {
    let steps: Vec<&StepDecision> = result
        .decisions
        .iter()
        .filter(|decision| decision.duration_nanos.is_some())
        .collect();
    let fetches = changed_fetches(result)
        .into_iter()
        .fold(0_u64, |total, (_, nanos)| total.saturating_add(nanos));
    let this = steps.iter().fold(fetches, |total, decision| {
        total.saturating_add(decision.duration_nanos.unwrap_or(0))
    });
    let last = if steps.is_empty() {
        None
    } else {
        steps.iter().try_fold(0_u64, |total, decision| {
            decision
                .previous_duration_nanos
                .map(|nanos| total.saturating_add(nanos))
        })
    };
    (this, last)
}

/// The line of the run `result` of a task in pass `pass`:
/// `task  file:line  [pass N]  status  OK|FAIL  this-time[ / last-time]`.
#[must_use]
pub fn task_line(
    render: &Render,
    pass: usize,
    result: &TaskResult,
) -> String {
    let (this, last) = task_times(result);
    let mut fields = vec![result.task.display_name(), file_line(render, &result.task)];
    fields.extend(pass_field(pass));
    fields.push(task_status(render, result));
    fields.push(ok_text(result.failed()).to_owned());
    fields.push(time_field(this, last));
    fields.join(SEPARATOR)
}

/// The kind of a line of [`task_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// The task line.
    Task,
    /// The line of a fetch that changed files.
    Fetch,
    /// The line of a step, which ran its command or came from the cache.
    Step {
        /// Whether the step ran its command.
        ran: bool,
    },
    /// A line of the detail of a status, under `--verbose`: under the task line
    /// when `of_step` is false, and otherwise under the line of the step that ran.
    Detail {
        /// Whether the detail is under a step line.
        of_step: bool,
    },
}

/// One line of [`task_block`], with its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressLine {
    /// What the line is.
    pub kind: LineKind,
    /// The text of the line.
    pub text: String,
}

/// The position of the step of the run `result` whose line is printed without
/// its status: when the task has exactly one step line, with `verbose` or
/// without, and no fetch line, and that step's status equals the task's status,
/// the status is printed once, on the task line. `None` in every other case.
#[must_use]
pub fn bare_step(
    render: &Render,
    result: &TaskResult,
    verbose: bool,
) -> Option<u32> {
    if !changed_fetches(result).is_empty() {
        return None;
    }
    let shown: Vec<&StepDecision> = result
        .decisions
        .iter()
        .filter(|decision| verbose || step_active(decision))
        .collect();
    let [only] = shown.as_slice() else {
        return None;
    };
    (decision_status(render, only) == task_status(render, result)).then_some(only.position)
}

/// The lines of the run `result` of a task in pass `pass`, which ran, each with
/// its kind: its task line, a line for each fetch that changed files, then a line
/// for each step that ran, in order, the one step line of [`bare_step`] without
/// its status. With `verbose`, each step from the cache has its line too, with
/// status `cached`, and the detail of each step that ran follows the line that
/// carries its status ([`verbose_detail`]): the step line, indented by four
/// spaces, or for the step of [`bare_step`] the task line, indented by two.
#[must_use]
pub fn task_block(
    render: &Render,
    pass: usize,
    result: &TaskResult,
    verbose: bool,
) -> Vec<ProgressLine> {
    let bare = bare_step(render, result, verbose);
    let mut lines = vec![ProgressLine {
        kind: LineKind::Task,
        text: task_line(render, pass, result),
    }];
    let details = |decision: &StepDecision, indent: &str, of_step: bool| {
        verbose_detail(render, decision, indent)
            .into_iter()
            .map(move |text| {
                ProgressLine {
                    kind: LineKind::Detail { of_step },
                    text,
                }
            })
    };
    if verbose
        && let Some(decision) = result
            .decisions
            .iter()
            .find(|decision| Some(decision.position) == bare)
    {
        lines.extend(details(decision, SEPARATOR, false));
    }
    lines.extend(
        changed_fetches(result)
            .into_iter()
            .filter_map(|(fetch, nanos)| fetch_step_line(fetch, None, nanos))
            .map(|text| {
                ProgressLine {
                    kind: LineKind::Fetch,
                    text,
                }
            }),
    );
    for decision in result
        .decisions
        .iter()
        .filter(|decision| verbose || step_active(decision))
    {
        let carries = bare != Some(decision.position);
        lines.push(ProgressLine {
            kind: LineKind::Step {
                ran: step_active(decision),
            },
            text: step_line_with(render, decision, result.failed_step, carries),
        });
        if verbose && carries {
            lines.extend(details(decision, "    ", true));
        }
    }
    lines
}

/// The lines of the run `result` of a task in pass `pass`, which ran, as
/// [`task_block`] gives them, without their kinds.
#[must_use]
pub fn task_lines(
    render: &Render,
    pass: usize,
    result: &TaskResult,
    verbose: bool,
) -> Vec<String> {
    task_block(render, pass, result, verbose)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

/// The single line that `--verbose` prints for a fully cached task, from its run
/// `result`: `task  file:line  unchanged  OK  time`, with the time kizz spent on
/// the run.
#[must_use]
pub fn unchanged_task_line(
    render: &Render,
    result: &TaskResult,
) -> String {
    [
        result.task.display_name(),
        file_line(render, &result.task),
        "unchanged".to_owned(),
        ok_text(result.failed()).to_owned(),
        time(result.duration_nanos),
    ]
    .join(SEPARATOR)
}

/// The line that counts the fully cached tasks, `ok: N tasks unchanged  T`, where
/// `T` is the time kizz spent on them, or `None` when there are none.
#[must_use]
pub fn ok_line(
    count: usize,
    nanos: u64,
) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "ok: {}{SEPARATOR}{}",
            tasks(count, "unchanged"),
            time(nanos)
        )
    })
}

/// `1 task WORD` or `N tasks WORD`.
fn tasks(
    count: usize,
    word: &str,
) -> String {
    if count == 1 {
        format!("1 task {word}")
    } else {
        format!("{count} tasks {word}")
    }
}

/// Whether the run `result` of a task has a line: a command of it ran, a fetch of
/// it changed files, its program changed a file, or it failed in a way that none
/// of `earlier`, the failures of the task's runs in earlier passes, already shows.
#[must_use]
pub fn run_has_line(
    result: &TaskResult,
    earlier: &[&TaskFailure],
) -> bool {
    result.ran()
        || result.restored()
        || result.changed_files()
        || result.fetches.iter().any(|fetch| fetch.changed_files() > 0)
        || result
            .result
            .as_ref()
            .err()
            .is_some_and(|failure| !earlier.contains(&failure))
}

/// The runs of `report` that have a line, each with its pass, in the order they
/// ran ([`run_has_line`]).
#[must_use]
pub fn progress_runs(report: &BuildReport) -> Vec<(usize, &TaskResult)> {
    let mut failures: BTreeMap<TaskId, Vec<&TaskFailure>> = BTreeMap::new();
    let mut runs = Vec::new();
    for pass in &report.passes {
        for result in &pass.tasks {
            let earlier = failures.entry(task_id(&result.task)).or_default();
            if run_has_line(result, earlier) {
                runs.push((pass.number, result));
            }
            if let Err(failure) = &result.result {
                earlier.push(failure);
            }
        }
    }
    runs
}

/// The counts of the final line of a build, and the time of its `ok:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BuildCounts {
    /// T: the selected tasks.
    pub tasks: usize,
    /// F: the tasks failing when the build ends, by their latest run.
    pub failed: usize,
    /// R: the tasks that ran in any pass, by [`run_has_line`].
    pub ran: usize,
    /// C: the tasks that never ran in the build, the fully cached ones.
    pub cached: usize,
    /// The tasks that failed in a run of the build and whose latest run
    /// succeeded.
    pub intermediate_failures: usize,
    /// The time kizz spent on the fully cached tasks, over every pass, in
    /// nanoseconds.
    pub cached_nanos: u64,
}

impl BuildCounts {
    /// The counts of the build `report`. Every count is of tasks, and
    /// `tasks == ran + cached`.
    #[must_use]
    pub fn of(report: &BuildReport) -> Self {
        let ran: BTreeSet<TaskId> = progress_runs(report)
            .into_iter()
            .map(|(_, result)| task_id(&result.task))
            .collect();
        let mut latest_failed: BTreeMap<TaskId, bool> = BTreeMap::new();
        let mut ever_failed: BTreeSet<TaskId> = BTreeSet::new();
        let mut nanos: BTreeMap<TaskId, u64> = BTreeMap::new();
        for result in report.passes.iter().flat_map(|pass| &pass.tasks) {
            let id = task_id(&result.task);
            if result.failed() {
                ever_failed.insert(id.clone());
            }
            let spent = nanos.entry(id.clone()).or_default();
            *spent = spent.saturating_add(result.duration_nanos);
            latest_failed.insert(id, result.failed());
        }
        let mut counts = Self {
            tasks: report.order.len(),
            ..Self::default()
        };
        for id in &report.order {
            if ran.contains(id) {
                counts.ran = counts.ran.saturating_add(1);
            } else {
                counts.cached = counts.cached.saturating_add(1);
                counts.cached_nanos = counts
                    .cached_nanos
                    .saturating_add(nanos.get(id).copied().unwrap_or(0));
            }
            if latest_failed.get(id).copied().unwrap_or(false) {
                counts.failed = counts.failed.saturating_add(1);
            } else if ever_failed.contains(id) {
                counts.intermediate_failures = counts.intermediate_failures.saturating_add(1);
            }
        }
        counts
    }
}

/// The verdict of the final line of a build that ended as `outcome`.
#[must_use]
pub const fn verdict(outcome: &BuildOutcome) -> &'static str {
    match outcome {
        BuildOutcome::Succeeded => "build succeeded",
        BuildOutcome::Failed { .. } | BuildOutcome::Denied { .. } => "build failed",
        BuildOutcome::NotSettled { .. } => "build did not settle",
        BuildOutcome::Interrupted => "build interrupted",
    }
}

/// The final line of a build that ended as `outcome`, with the counts `counts`,
/// which took `nanos`: `VERDICT: T tasks, F failed, R ran, C cached[;
/// intermediate failures: N]  time`.
#[must_use]
pub fn final_line(
    outcome: &BuildOutcome,
    counts: &BuildCounts,
    nanos: u64,
) -> String {
    let total = if counts.tasks == 1 {
        "1 task".to_owned()
    } else {
        format!("{} tasks", counts.tasks)
    };
    let intermediate = if counts.intermediate_failures > 0 {
        format!("; intermediate failures: {}", counts.intermediate_failures)
    } else {
        String::new()
    };
    format!(
        "{}: {total}, {} failed, {} ran, {} cached{intermediate}{SEPARATOR}{}",
        verdict(outcome),
        counts.failed,
        counts.ran,
        counts.cached,
        time(nanos)
    )
}

/// The most lines of one output stream that a failure block shows: a longer
/// stream shows its last this many, under a line that says so.
pub const BLOCK_OUTPUT_LINES: usize = 40;

/// The most missing paths that a failure block lists: above it, the block counts
/// them.
pub const BLOCK_MISSING_PATHS: usize = 5;

/// A task failing when a build ends: its latest run, and the pass in which it
/// first failed as it fails now, the pass of the progress line that showed the
/// failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldFailure<'a> {
    /// The pass in which the task first failed as it fails now.
    pub pass: usize,
    /// The task's latest run in the build, which failed.
    pub result: &'a TaskResult,
}

/// The tasks of `report` failing when the build ends, by their latest runs, in
/// failure order: the order in which they failed in the last pass, then, for a
/// build interrupted before the last pass reached them, the build's order.
#[must_use]
pub fn held_failures(report: &BuildReport) -> Vec<HeldFailure<'_>> {
    let mut latest: BTreeMap<TaskId, HeldFailure<'_>> = BTreeMap::new();
    for pass in &report.passes {
        for result in &pass.tasks {
            let id = task_id(&result.task);
            let since = match latest.get(&id) {
                Some(held) if held.result.failed() && held.result.result == result.result => {
                    held.pass
                },
                Some(_) | None => pass.number,
            };
            latest.insert(id, HeldFailure {
                pass: since,
                result,
            });
        }
    }
    let mut order: Vec<TaskId> = report.passes.last().map_or_default(|pass| {
        pass.tasks
            .iter()
            .map(|result| task_id(&result.task))
            .collect()
    });
    for id in &report.order {
        if !order.contains(id) {
            order.push(id.clone());
        }
    }
    order
        .into_iter()
        .filter_map(|id| latest.remove(&id))
        .filter(|held| held.result.failed())
        .collect()
}

/// The block of the failing task `held`, printed once when the build ends
/// ("Failures"), whose task program printed the lines `prints` in its latest run;
/// `stored` says whether a stored record holds the full output of the step at a
/// position of that run, so `kizz why` can show it. Empty when the run did not
/// fail.
///
/// The header, `━━ FAIL task  file:line  [pass N]  [step N] ━━`, has the pass from
/// pass 2 on and the step of a failing step. A command that its `expect` rejected
/// has `command:`, `cwd:`, `exit: N (expect accepts …)` or `signal: NAME (expect
/// accepts …)`, and its output; with `--fail-unchecked`, each unchecked command has
/// the same lines, its exit marked `(unchecked)`, each with its output. Then come
/// the paths looked for and not found, listed up to [`BLOCK_MISSING_PATHS`] and
/// counted above, the `print:` lines, the output of a rejected command, and last
/// the `error:` with its Starlark message, later lines indented by two spaces. A
/// stream of output is shown under its heading, `output:`, or `stdout:` and
/// `stderr:` for split capture, `none` when empty, its last
/// [`BLOCK_OUTPUT_LINES`] lines indented by two spaces, under `… last 40 of N
/// lines; full output: kizz why file:line` when it has more, or `the full output
/// was not stored` in place of the pointer. A failure without a command, such as
/// `fail()`, has only its `error:` after the paths and the `print:` lines; a step
/// that failed before its command started also names its `command:`.
#[must_use]
pub fn failure_block(
    render: &Render,
    held: HeldFailure<'_>,
    prints: &[String],
    stored: &dyn Fn(u32) -> bool,
) -> Vec<String> {
    let result = held.result;
    let Err(failure) = &result.result else {
        return Vec::new();
    };
    let location = file_line(render, &result.task);
    let note = |position: Option<u32>| {
        if position.is_some_and(stored) {
            format!("full output: kizz why {location}")
        } else {
            "the full output was not stored".to_owned()
        }
    };
    // A step that failed before kizz recorded it, such as a bare program name
    // without `PATH` or an invalid pattern, has no decision: such a failure names
    // no step and no command.
    let decision = result.failed_step.and_then(|position| {
        result
            .decisions
            .iter()
            .find(|decision| decision.position == position)
    });
    let step = match failure {
        TaskFailure::Unchecked { .. } => None,
        TaskFailure::Program { .. } => decision.map(|decision| decision.position),
        TaskFailure::UnexpectedExit { .. } => result.failed_step,
    };
    let mut header = vec![result.task.display_name(), location.clone()];
    header.extend(pass_field(held.pass));
    header.extend(step.map(|position| format!("step {}", position.saturating_add(1))));
    let mut lines = vec![format!("━━ FAIL {} ━━", header.join(SEPARATOR))];
    let mut output = Vec::new();
    let error = match failure {
        TaskFailure::Program { message } => {
            if let Some(decision) = decision {
                lines.push(format!("command: {}", escaped(&decision.command)));
            }
            message_lines(message)
        },
        TaskFailure::UnexpectedExit { exit, message } => {
            lines.push(format!("command: {}", escaped(&exit.argv.join(" "))));
            lines.push(format!("cwd: {}", render.path(exit.cwd.as_path())));
            lines.push(format!(
                "{} (expect accepts {})",
                end_text(exit.termination),
                accepted(&exit.expect)
            ));
            output = output_lines(&exit.output, &note(step));
            message_lines(message)
        },
        TaskFailure::Unchecked { exits, invoked } => {
            for exit in exits {
                lines.extend(unchecked_lines(render, exit, &note(Some(exit.position))));
            }
            vec![format!(
                "error: {}",
                unchecked_headline(exits.len(), invoked)
            )]
        },
    };
    lines.extend(missing_lines(render, result));
    lines.extend(prints.iter().map(|line| format!("print: {line}")));
    lines.extend(output);
    lines.extend(error);
    lines
}

/// The lines of the unchecked command `exit` in a failure block: its command,
/// working directory, how it ended, and its output, whose `…` line ends with
/// `note`.
fn unchecked_lines(
    render: &Render,
    exit: &UncheckedExit,
    note: &str,
) -> Vec<String> {
    let mut lines = vec![
        format!("command: {}", escaped(&exit.command())),
        format!("cwd: {}", render.path(exit.cwd.as_path())),
        format!("{} (unchecked)", end_text(exit.termination)),
    ];
    lines.extend(output_lines(&exit.output, note));
    lines
}

/// How a command ended, as a failure block shows it: `exit: N`, or `signal: NAME`
/// for a command that a signal killed.
fn end_text(termination: Termination) -> String {
    match termination {
        Termination::Exited(code) => format!("exit: {code}"),
        Termination::Signaled(signal) => format!("signal: {}", signal_name(signal)),
    }
}

/// The exit codes that an `expect` accepts: `0`, `0 or 1`, or `none`.
fn accepted(expect: &[i32]) -> String {
    if expect.is_empty() {
        return "none".to_owned();
    }
    let codes: Vec<String> = expect.iter().map(ToString::to_string).collect();
    codes.join(" or ")
}

/// The lines of the paths that the run `result` looked for and did not find: up
/// to [`BLOCK_MISSING_PATHS`], the line `looked for and did not find:` and then
/// each path in backticks on its own line ([`detail_lines`]); above it, one line
/// that says how many; none when there is none.
fn missing_lines(
    render: &Render,
    result: &TaskResult,
) -> Vec<String> {
    if result.missing.is_empty() {
        return Vec::new();
    }
    if result.missing.len() > BLOCK_MISSING_PATHS {
        return vec![format!(
            "looked for and did not find: {} paths",
            result.missing.len()
        )];
    }
    let detail = Detail {
        reason: "looked for and did not find".to_owned(),
        entries: result
            .missing
            .iter()
            .map(|path| Entry::plain(format!("`{}`", render.path(path))))
            .collect(),
    };
    detail_lines(&detail, None)
}

/// The output sections of `output`: one for each stream, under its heading, with
/// its last [`BLOCK_OUTPUT_LINES`] lines indented by two spaces, under a line that
/// says how many it has and ends with `note` when it has more.
fn output_lines(
    output: &CapturedOutput,
    note: &str,
) -> Vec<String> {
    let streams: Vec<(&str, &[u8])> = match output {
        CapturedOutput::Split { stdout, stderr } => {
            vec![("stdout", stdout.as_slice()), ("stderr", stderr.as_slice())]
        },
        CapturedOutput::Merged { output } => vec![("output", output.as_slice())],
    };
    let mut lines = Vec::new();
    for (name, bytes) in streams {
        let shown = text_lines(bytes);
        if shown.is_empty() {
            lines.push(format!("{name}: none"));
            continue;
        }
        lines.push(format!("{name}:"));
        let count = shown.len();
        let skipped = count.saturating_sub(BLOCK_OUTPUT_LINES);
        if skipped > 0 {
            lines.push(format!(
                "  … last {BLOCK_OUTPUT_LINES} of {count} lines; {note}"
            ));
        }
        lines.extend(
            shown
                .into_iter()
                .skip(skipped)
                .map(|line| format!("  {line}")),
        );
    }
    lines
}

/// The `error:` lines of the Starlark message `message`: its error line, the first
/// that starts with `error: `, after `error: ` once, then the lines after it, which
/// show where the error is, then the lines before it, the Starlark stack, each
/// indented by two spaces, trailing spaces and empty lines at the ends left out. A
/// message without such a line reads in its own order.
pub(crate) fn message_lines(message: &str) -> Vec<String> {
    let lines: Vec<&str> = message.trim_end().lines().collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("error: "))
        .unwrap_or(0);
    let first = lines.get(at).copied().unwrap_or_default();
    let first = first.strip_prefix("error: ").unwrap_or(first);
    let mut shown = vec![format!("error: {first}").trim_end().to_owned()];
    let after = lines.iter().skip(at.saturating_add(1));
    let before = lines.iter().take(at);
    shown.extend(
        after
            .chain(before)
            .map(|line| format!("  {line}").trim_end().to_owned()),
    );
    shown
}
