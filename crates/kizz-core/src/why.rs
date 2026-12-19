// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The report of `kizz why`: the reasons stored by the most recent build for the
//! tasks under a path, with how each step's command ended and its stored output,
//! whole or as line counts, each step's metadata (its last run and its duration,
//! its last restore, its runs and hits and its cumulative and average run time),
//! each step's untracked `/proc` and `/sys` accesses, its connections to the
//! network and to Unix sockets, each with the names that answered its address,
//! the Unix sockets that its command was refused under its `sockets` policy,
//! the names that its command looked up through its intercepted DNS, the system calls it
//! made that the tracer does not know, the recorded machine state of the parts it names,
//! or of every part with `--verbose`, and how many accesses it ignored; and each task's
//! fetches, remote modules included, with how kizz decided each, which its task record
//! holds.
//!
//! The tasks under a directory are the task records whose `kizz.md` is under it; a
//! path that names a file selects the tasks of that file, and `<kizz.md>:<line>`
//! selects the task of that file whose block opens on that line. Among those, the
//! most recent build is the one with the largest build identity, and the report
//! holds the tasks that build ran, each with the step positions of that run. It
//! reads only what the store holds. The caller holds the cache lock while it reads,
//! so no build changes the records meanwhile.

use std::{
    collections::BTreeSet,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

use kizz_store::{
    AccessBits, BuildId, Connection, LookupsRecord, MAX_REFUSED_SOCKETS, MachinePart,
    MachineStateRecord, NameLookup, PathState, RecordedOutput, RefusedSocketsRecord, StepExit,
    StepKey, StepPosition, StepRecord, Store, StoreError, TaskId, TaskLabel, TaskRecord, Verdict,
    path_prefix, time_text,
};

use crate::{
    discovery::KIZZ_FILE_NAME,
    dns::MAX_LOOKED_UP_NAMES,
    explain::{RepeatedWarning, RewrittenInput, rewritten_inputs},
    progress::time,
    render::{Detail, Entry, Render, detail_lines},
    targets::names_equal,
};

/// The step metadata of a step record, as `kizz why` shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepMetadata {
    /// The duration of the last execution, in nanoseconds.
    pub duration_nanos: u64,
    /// When the last execution ended, in Unix milliseconds.
    pub run_finished_millis: u64,
    /// When the record was last hit, a restore included, in Unix milliseconds, or
    /// `None` when it was never hit.
    pub last_hit_millis: Option<u64>,
    /// How many times the step executed under its key.
    pub total_runs: u64,
    /// The sum of the durations of every execution, in milliseconds.
    pub cumulative_run_time: u64,
    /// How many cache hits the record had, restores included.
    pub total_hits: u64,
}

impl StepMetadata {
    /// The metadata that `record` holds.
    #[must_use]
    pub fn of(record: &StepRecord) -> Self {
        Self {
            duration_nanos: record.duration_nanos,
            run_finished_millis: record.run_finished.millis(),
            last_hit_millis: record.last_hit.map(|hit| hit.millis()),
            total_runs: record.total_runs,
            cumulative_run_time: record.cumulative_run_time,
            total_hits: record.total_hits,
        }
    }

    /// The average run time in milliseconds, the cumulative time divided by the
    /// runs, or `None` when the record counts no run (only a damaged one does).
    #[must_use]
    pub const fn average_run_time(&self) -> Option<u64> {
        self.cumulative_run_time.checked_div(self.total_runs)
    }

    /// The metadata as one line, such as `cached; 37 hits, last restored at T; ran
    /// 4 times, last at T taking 14.0s, 56.0s in total, 14.0s on average`: the hit
    /// text only when the record was hit, its restore time only when it has one,
    /// and the average only when the record counts a run. Times since the epoch are
    /// seconds with nine decimals and durations are in the form of the build lines.
    #[must_use]
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if self.total_hits > 0 || self.last_hit_millis.is_some() {
            let hits = counted(self.total_hits, "hit", "hits");
            parts.push(match self.last_hit_millis {
                Some(hit) => format!("cached; {hits}, last restored at {}; ", stamp_text(hit)),
                None => format!("cached; {hits}; "),
            });
        }
        parts.push(format!(
            "ran {}, last at {} taking {}, {} in total",
            counted(self.total_runs, "time", "times"),
            stamp_text(self.run_finished_millis),
            time(self.duration_nanos),
            time(millis_nanos(self.cumulative_run_time))
        ));
        if let Some(average) = self.average_run_time() {
            parts.push(format!(", {} on average", time(millis_nanos(average))));
        }
        parts.concat()
    }
}

/// `count` with the singular `one` or the plural `many`, as `1 hit` or `37 hits`.
fn counted(
    count: u64,
    one: &str,
    many: &str,
) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// `millis` milliseconds in nanoseconds, saturating.
const fn millis_nanos(millis: u64) -> u64 {
    millis.saturating_mul(1_000_000)
}

/// A time in Unix milliseconds as [`time_text`] shows it.
fn stamp_text(millis: u64) -> String {
    time_text(i64::try_from(millis_nanos(millis)).unwrap_or(i64::MAX))
}

/// One step of a task in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyStep {
    /// The position of the step in the task's run, counting from zero.
    pub position: u32,
    /// The step key.
    pub key: StepKey,
    /// What the build decided about the step.
    pub verdict: Verdict,
    /// The argument vector, or `None` when the step record is gone.
    pub argv: Option<Vec<String>>,
    /// Every untracked access under `/proc` and `/sys`, sorted by path, with its
    /// kinds.
    pub untracked: Vec<(PathBuf, AccessBits)>,
    /// The number of accesses that ignore patterns left out.
    pub ignored: u64,
    /// The numbers of the system calls that the step's command made and that the
    /// tracer does not know, sorted, as its record lists them.
    pub unknown_system_calls: Vec<u32>,
    /// The connections that the step's command made to IPv4 or IPv6 addresses or to
    /// Unix sockets, sorted, as its record lists them.
    pub connections: Vec<Connection>,
    /// The Unix sockets that the step's command was refused softly under its
    /// `sockets` policy, as its record keeps them, or `None` when it was refused
    /// none, the record predates them, or the step record is gone.
    pub refused_sockets: Option<RefusedSocketsRecord>,
    /// The names that the step's command looked up through its intercepted DNS,
    /// as its record keeps them, or `None` when it looked nothing up, the record
    /// predates them, or the step record is gone.
    pub lookups: Option<LookupsRecord>,
    /// The names of the parts of the machine state that the step names, sorted, as
    /// its specification lists them.
    pub machine_names: Vec<String>,
    /// The machine state that the step's command started with, as its record keeps
    /// it; every part is unknown when the step record is gone.
    pub machine: MachineStateRecord,
    /// How the command ended, or `None` when the step record is gone.
    pub exit: Option<StepExit>,
    /// The raw captured output, or `None` when the step record is gone.
    pub output: Option<RecordedOutput>,
    /// The files that the step's run rewrote itself after it first read them, as
    /// its record lists them, with their access kinds; empty when the step record
    /// is gone.
    pub rewritten: Vec<RewrittenInput>,
    /// Whether the command was marked interactive, `run(..., interactive=True)`:
    /// it had the terminal, so no output of it is stored; false when the step
    /// record is gone.
    pub interactive: bool,
    /// The reason that `run(inline_shell_reason=...)` gave, as the step record
    /// keeps it, or `None` when it gave none, the record predates the field, or
    /// the step record is gone.
    pub inline_shell_reason: Option<String>,
    /// The step metadata of the step record, or `None` when it is gone.
    pub metadata: Option<StepMetadata>,
}

impl WhyStep {
    /// The command, the argument vector joined with spaces, or a note that the
    /// step record is gone.
    #[must_use]
    pub fn command(&self) -> String {
        self.argv.as_ref().map_or_else(
            || "(the step record is no longer in the cache)".to_owned(),
            |argv| argv.join(" "),
        )
    }
}

/// One task of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyTask {
    /// The task.
    pub id: TaskId,
    /// Its task record.
    pub record: TaskRecord,
    /// The steps of its run in the build, in order.
    pub steps: Vec<WhyStep>,
}

impl WhyTask {
    /// The task as explanations name it.
    #[must_use]
    pub fn label(&self) -> TaskLabel {
        TaskLabel {
            task: self.id.clone(),
            line: self.record.line,
            heading: self.record.heading.clone(),
        }
    }
}

/// The report of `kizz why` for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyReport {
    /// The absolute path the report is for.
    pub path: PathBuf,
    /// The line on which the one selected task's block opens, when the report is
    /// for `<kizz.md>:<line>`; such a report shows the whole stored output of each
    /// step.
    pub line: Option<u32>,
    /// The most recent build that ran a task under the path, or `None` when no
    /// build did.
    pub build: Option<BuildId>,
    /// The tasks that build ran under the path, in key order: by `kizz.md` path, then
    /// by index.
    pub tasks: Vec<WhyTask>,
}

impl WhyReport {
    /// The loud warning of every step that re-ran in consecutive builds for the same
    /// self-inflicted reason.
    #[must_use]
    pub fn warnings(&self) -> Vec<RepeatedWarning> {
        self.tasks
            .iter()
            .flat_map(|task| {
                task.steps.iter().filter_map(|step| {
                    match &step.verdict {
                        Verdict::Ran(explanation) if !explanation.repeated.is_empty() => {
                            Some(RepeatedWarning {
                                task: Some(task.label()),
                                position: step.position,
                                command: step.command(),
                                paths: explanation.repeated.clone(),
                            })
                        },
                        Verdict::Ran(_) | Verdict::Cached | Verdict::Restored { .. } => None,
                    }
                })
            })
            .collect()
    }
}

/// The report of the most recent build for the tasks under `path`, an absolute
/// path, read from `store`.
///
/// # Errors
///
/// A [`StoreError`] when a record cannot be read.
pub fn why(
    store: &Store,
    path: &Path,
) -> Result<WhyReport, StoreError> {
    let prefix = if path.is_file() {
        file_prefix(path)
    } else {
        path_prefix(path)
    };
    report(store, path, &prefix, None)
}

/// The report of the one task of `file`, the absolute path of a `kizz.md`, whose
/// block opens on `line`, from the most recent build that recorded a task of the
/// file on that line, read from `store`. The report holds no task when no recorded
/// task of the file opens on that line; [`task_lines`] then gives the lines that do.
///
/// # Errors
///
/// A [`StoreError`] when a record cannot be read.
pub fn why_at(
    store: &Store,
    file: &Path,
    line: u32,
) -> Result<WhyReport, StoreError> {
    report(store, file, &file_prefix(file), Some(line))
}

/// Result of looking up a recorded task by `<name>` or `<subdir>/<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyNameLookup {
    /// One recorded task matched, with full step output enabled.
    Found(WhyReport),
    /// Multiple subdirectories contain a recorded task with `<name>` (and the root
    /// `kizz.md` does not).
    Ambiguous {
        /// The requested name.
        name: String,
        /// Disambiguated `<subdir>/<name>` selectors, sorted.
        selectors: Vec<String>,
    },
    /// No recorded task matched the selector.
    NotFound {
        /// The requested selector.
        selector: String,
        /// Available recorded task selectors under the directory, sorted.
        available: Vec<String>,
    },
}

/// Format a recorded task's `<name>` or `<subdir>/<name>` selector relative to `root`.
fn recorded_selector(
    root: &Path,
    file: &Path,
    name: &str,
) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    match relative.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => format!("{}/{name}", dir.display()),
        _ => name.to_owned(),
    }
}

/// Look up the most recent recorded run of the task identified by `selector`
/// (`<name>` or `<subdir>/<name>`) under `root` in `store`.
///
/// # Errors
///
/// A [`StoreError`] when a record cannot be read.
pub fn why_by_name(
    store: &Store,
    root: &Path,
    selector: &str,
) -> Result<WhyNameLookup, StoreError> {
    let txn = store.read()?;
    if let Some((subdir, name)) = selector.rsplit_once('/') {
        let file = root.join(subdir).join(KIZZ_FILE_NAME);
        let matching: Vec<(TaskId, TaskRecord)> = txn
            .scan::<TaskRecord>(&file_prefix(&file))?
            .into_iter()
            .filter(|(_, record)| {
                record
                    .name
                    .as_deref()
                    .is_some_and(|recorded| names_equal(recorded, name))
            })
            .collect();
        if let Some((id, record)) = matching.into_iter().max_by_key(|(_, r)| r.build) {
            return Ok(WhyNameLookup::Found(single_task_report(
                &txn, &file, id, record,
            )?));
        }
        let available = available_selectors(&txn, root)?;
        return Ok(WhyNameLookup::NotFound {
            selector: selector.to_owned(),
            available,
        });
    }

    // Bare `<name>`: check `./kizz.md` first, then subdirectories.
    let root_file = root.join(KIZZ_FILE_NAME);
    let root_matches: Vec<(TaskId, TaskRecord)> = txn
        .scan::<TaskRecord>(&file_prefix(&root_file))?
        .into_iter()
        .filter(|(_, record)| {
            record
                .name
                .as_deref()
                .is_some_and(|recorded| names_equal(recorded, selector))
        })
        .collect();
    if let Some((id, record)) = root_matches.into_iter().max_by_key(|(_, r)| r.build) {
        return Ok(WhyNameLookup::Found(single_task_report(
            &txn, &root_file, id, record,
        )?));
    }

    // Search subdirectories under `root`, keeping the latest build per `kizz.md`.
    let mut by_file: std::collections::BTreeMap<PathBuf, (TaskId, TaskRecord)> =
        std::collections::BTreeMap::new();
    for (id, record) in txn.scan::<TaskRecord>(&path_prefix(root))? {
        if !record
            .name
            .as_deref()
            .is_some_and(|recorded| names_equal(recorded, selector))
        {
            continue;
        }
        by_file
            .entry(id.file.clone())
            .and_modify(|existing| {
                if record.build > existing.1.build {
                    *existing = (id.clone(), record.clone());
                }
            })
            .or_insert((id, record));
    }

    match by_file.len() {
        0 => {
            let available = available_selectors(&txn, root)?;
            Ok(WhyNameLookup::NotFound {
                selector: selector.to_owned(),
                available,
            })
        },
        1 => {
            if let Some((file, (id, record))) = by_file.into_iter().next() {
                Ok(WhyNameLookup::Found(single_task_report(
                    &txn, &file, id, record,
                )?))
            } else {
                Ok(WhyNameLookup::NotFound {
                    selector: selector.to_owned(),
                    available: Vec::new(),
                })
            }
        },
        _ => {
            let mut selectors: Vec<String> = by_file
                .iter()
                .map(|(file, (_, record))| {
                    let name = record.name.as_deref().unwrap_or(selector);
                    recorded_selector(root, file, name)
                })
                .collect();
            selectors.sort();
            Ok(WhyNameLookup::Ambiguous {
                name: selector.to_owned(),
                selectors,
            })
        },
    }
}

/// Build a single-task `WhyReport` (with `line` set so full step output is shown).
fn single_task_report(
    txn: &kizz_store::Txn<'_>,
    file: &Path,
    id: TaskId,
    record: TaskRecord,
) -> Result<WhyReport, StoreError> {
    let mut steps = Vec::new();
    for (key, position) in txn.scan::<StepPosition>(&id.key_prefix())? {
        if key.task != id || key.position >= record.steps {
            continue;
        }
        steps.push(step(
            txn.get::<StepRecord>(&position.step)?,
            key.position,
            position,
        ));
    }
    let line = record.line;
    let build = record.build;
    Ok(WhyReport {
        path: file.to_path_buf(),
        line: Some(line),
        build: Some(build),
        tasks: vec![WhyTask { id, record, steps }],
    })
}

/// Sorted list of `<name>` / `<subdir>/<name>` selectors for recorded tasks under `root`.
fn available_selectors(
    txn: &kizz_store::Txn<'_>,
    root: &Path,
) -> Result<Vec<String>, StoreError> {
    let mut set = BTreeSet::new();
    for (id, record) in txn.scan::<TaskRecord>(&path_prefix(root))? {
        if let Some(name) = &record.name {
            set.insert(recorded_selector(root, &id.file, name));
        }
    }
    Ok(set.into_iter().collect())
}

/// The lines on which the recorded tasks of `file`, the absolute path of a
/// `kizz.md`, open, sorted and without repeats.
///
/// # Errors
///
/// A [`StoreError`] when a record cannot be read.
pub fn task_lines(
    store: &Store,
    file: &Path,
) -> Result<Vec<u32>, StoreError> {
    let txn = store.read()?;
    let lines: BTreeSet<u32> = txn
        .scan::<TaskRecord>(&file_prefix(file))?
        .into_iter()
        .map(|(_, record)| record.line)
        .collect();
    Ok(lines.into_iter().collect())
}

/// The key prefix of the task records of one `kizz.md`: its path, then the zero
/// byte of task keys.
fn file_prefix(file: &Path) -> Vec<u8> {
    let mut prefix = file.as_os_str().as_bytes().to_vec();
    prefix.push(0);
    prefix
}

/// The report of the most recent build for the task records under `prefix`, only
/// those whose block opens on `line` when it is set, as the report of `path`.
fn report(
    store: &Store,
    path: &Path,
    prefix: &[u8],
    line: Option<u32>,
) -> Result<WhyReport, StoreError> {
    let txn = store.read()?;
    let records: Vec<(TaskId, TaskRecord)> = txn
        .scan::<TaskRecord>(prefix)?
        .into_iter()
        .filter(|(_, record)| line.is_none_or(|line| record.line == line))
        .collect();
    let build = records.iter().map(|(_, record)| record.build).max();
    let mut tasks = Vec::new();
    for (id, record) in records {
        if Some(record.build) != build {
            continue;
        }
        let mut steps = Vec::new();
        for (key, position) in txn.scan::<StepPosition>(&id.key_prefix())? {
            if key.task != id || key.position >= record.steps {
                continue;
            }
            steps.push(step(
                txn.get::<StepRecord>(&position.step)?,
                key.position,
                position,
            ));
        }
        tasks.push(WhyTask { id, record, steps });
    }
    Ok(WhyReport {
        path: path.to_path_buf(),
        line,
        build,
        tasks,
    })
}

/// The report of the step at `position`, whose step-position record is `stored`
/// and whose step record is `record`, if it is still there.
fn step(
    record: Option<StepRecord>,
    position: u32,
    stored: StepPosition,
) -> WhyStep {
    let Some(record) = record else {
        return WhyStep {
            position,
            key: stored.step,
            verdict: stored.verdict,
            argv: None,
            untracked: Vec::new(),
            ignored: 0,
            unknown_system_calls: Vec::new(),
            connections: Vec::new(),
            refused_sockets: None,
            lookups: None,
            machine_names: Vec::new(),
            machine: MachineStateRecord::default(),
            exit: None,
            output: None,
            rewritten: Vec::new(),
            interactive: false,
            inline_shell_reason: None,
            metadata: None,
        };
    };
    let untracked = record
        .observations
        .iter()
        .filter(|observation| observation.state == PathState::Untracked)
        .map(|observation| (observation.path.clone(), observation.access))
        .collect();
    let metadata = Some(StepMetadata::of(&record));
    WhyStep {
        metadata,
        position,
        key: stored.step,
        verdict: stored.verdict,
        rewritten: rewritten_inputs(&record.rewritten, &record.observations),
        argv: Some(record.spec.argv),
        untracked,
        ignored: record.ignored,
        unknown_system_calls: record.unknown_system_calls,
        connections: record.connections,
        refused_sockets: record.refused_sockets,
        lookups: record.lookups,
        machine_names: record.spec.machine,
        machine: record.machine,
        exit: Some(record.exit),
        output: Some(record.output),
        interactive: record.spec.interactive,
        inline_shell_reason: record.spec.inline_shell_reason,
    }
}

/// The first lines of a step in the report of `kizz why`: `step N:` with its
/// command, then its `inline_shell_reason` when it gave one, how it ended and its
/// metadata, each when the record holds it.
fn step_head(step: &WhyStep) -> Vec<String> {
    let mut lines = vec![format!(
        "  step {}: `{}`",
        step.position.saturating_add(1),
        step.command()
    )];
    lines.extend(
        step.inline_shell_reason
            .as_ref()
            .map(|reason| format!("    inline shell reason: {reason}")),
    );
    lines.extend(step.exit.map(|exit| format!("    {}", exit_text(exit))));
    lines.extend(
        step.metadata
            .map(|metadata| format!("    {}", metadata.text())),
    );
    lines
}

impl Render {
    /// The report of `kizz why` as text: each task with its targets, and each step
    /// with its command, its `inline_shell_reason` when it gave one, how it ended,
    /// its metadata on one line, its full reasons,
    /// its untracked `/proc` and `/sys` accesses, on a line of their own its
    /// connections, or that it made none, the Unix sockets that its command was
    /// refused, when there are any, each with how to allow it, the names that its command
    /// looked up, or that it looked none up, and the system calls it made that the
    /// tracer does not know, when there are
    /// any, the recorded machine state of each part it names, or with `--verbose` of
    /// every part, one line for each, how many accesses it ignored, and its stored
    /// output: whole with `--verbose` or for a report of `<kizz.md>:<line>`, and
    /// otherwise the number of lines of each stream, or, for a command marked
    /// interactive, that no output is stored because it had the terminal; then
    /// each fetch of the task, remote modules included, with its full decision.
    #[must_use]
    pub fn why(
        &self,
        report: &WhyReport,
    ) -> String {
        let path = match report.line {
            Some(line) => format!("`{}:{line}`", self.path(&report.path)),
            None => format!("`{}`", self.path(&report.path)),
        };
        let whole = self.verbose || report.line.is_some();
        if report.tasks.is_empty() {
            if report.build.is_some() {
                return format!(
                    "No tasks matched the filter in the most recent build under {path}.\n"
                );
            }
            return format!("No build has recorded a task under {path}.\n");
        }
        let tasks = if report.tasks.len() == 1 {
            "1 task".to_owned()
        } else {
            format!("{} tasks", report.tasks.len())
        };
        let mut lines = vec![format!("The most recent build ran {tasks} under {path}.")];
        for task in &report.tasks {
            let failed = if task.record.succeeded {
                ""
            } else {
                " (failed)"
            };
            lines.push(String::new());
            lines.push(format!(
                "{} [{}]{failed}",
                self.task(&task.label()),
                task.record.targets.join(", ")
            ));
            if task.steps.is_empty() {
                lines.push("  no commands ran".to_owned());
            }
            for step in &task.steps {
                lines.extend(step_head(step));
                lines.extend(
                    self.verdict_detail(&step.verdict, &step.rewritten, None)
                        .into_iter()
                        .map(|line| format!("    {line}")),
                );
                lines.extend(
                    self.untracked(&step.untracked)
                        .into_iter()
                        .chain(self.connections(&step.connections, step.lookups.as_ref()))
                        .chain(self.refused_sockets(step.refused_sockets.as_ref()))
                        .chain(looked_up_lines(step.lookups.as_ref()))
                        .map(|line| format!("    {line}")),
                );
                if !step.unknown_system_calls.is_empty() {
                    let detail = Detail {
                        reason: "system calls that the tracer does not know".to_owned(),
                        entries: step
                            .unknown_system_calls
                            .iter()
                            .map(|number| Entry::plain(format!("system call {number}")))
                            .collect(),
                    };
                    lines.extend(
                        detail_lines(&detail, None)
                            .into_iter()
                            .map(|line| format!("    {line}")),
                    );
                }
                if step.argv.is_some() {
                    lines.extend(
                        self.machine(step)
                            .into_iter()
                            .map(|line| format!("    {line}")),
                    );
                }
                lines.push(format!("    ignored accesses: {}", step.ignored));
                lines.extend(stored_output(step, whole));
            }
            for (index, fetch) in task.record.fetches.iter().enumerate() {
                lines.push(format!(
                    "  fetch {}: {}",
                    index.saturating_add(1),
                    Self::fetch_named(fetch)
                ));
                lines.extend(
                    Self::fetch_full(fetch)
                        .into_iter()
                        .map(|line| format!("    {line}")),
                );
            }
        }
        lines.push(String::new());
        lines.join("\n")
    }

    /// The listing of `kizz why --inline-shell-reasons`: for the tasks of the
    /// report, each step whose `run()` gave an `inline_shell_reason`, sorted by
    /// `kizz.md` path, then by the task's line and the step number, as a line with
    /// the task, its name, the step number and the command, such as
    /// ``kizz.md:3 (Build), task `build`, step 2: `sh -c 'a | b'` ``, followed by
    /// the indented line `reason: <text>`; or one line that says that no step gave
    /// a reason, or that no build has recorded a task under the path.
    #[must_use]
    pub fn inline_shell_reasons(
        &self,
        report: &WhyReport,
    ) -> String {
        let path = match report.line {
            Some(line) => format!("`{}:{line}`", self.path(&report.path)),
            None => format!("`{}`", self.path(&report.path)),
        };
        if report.build.is_none() {
            return format!("No build has recorded a task under {path}.\n");
        }
        let mut entries: Vec<(&WhyTask, &WhyStep, &str)> = report
            .tasks
            .iter()
            .flat_map(|task| {
                task.steps.iter().filter_map(move |step| {
                    step.inline_shell_reason
                        .as_deref()
                        .map(|reason| (task, step, reason))
                })
            })
            .collect();
        entries.sort_by(|(a, a_step, _), (b, b_step, _)| {
            (&a.id.file, a.record.line, a_step.position).cmp(&(
                &b.id.file,
                b.record.line,
                b_step.position,
            ))
        });
        if entries.is_empty() {
            return format!(
                "No step of the most recent build under {path} gave an inline shell reason.\n"
            );
        }
        let steps = counted(
            u64::try_from(entries.len()).unwrap_or(u64::MAX),
            "step",
            "steps",
        );
        let mut lines = vec![
            format!("In the most recent build under {path}, {steps} gave an inline shell reason."),
            String::new(),
        ];
        for (task, step, reason) in entries {
            let name = task
                .record
                .name
                .as_deref()
                .map_or_else(String::new, |name| format!(", task `{name}`"));
            lines.push(format!(
                "{}{name}, step {}: `{}`",
                self.task(&task.label()),
                step.position.saturating_add(1),
                step.command()
            ));
            lines.push(format!("  reason: {reason}"));
        }
        lines.push(String::new());
        lines.join("\n")
    }

    /// The recorded machine state of a step, one line for each part, in the order
    /// of the spec's list: the parts that the step names, or with `--verbose` every
    /// part, those that the step names marked `checked`.
    fn machine(
        &self,
        step: &WhyStep,
    ) -> Vec<String> {
        MachinePart::ALL
            .into_iter()
            .filter_map(|part| {
                let named = step.machine_names.iter().any(|name| name == part.name());
                let text = step.machine.text(part);
                match (named, self.verbose) {
                    (true, true) => Some(format!("machine {part} (checked): {text}")),
                    (true, false) | (false, true) => Some(format!("machine {part}: {text}")),
                    (false, false) => None,
                }
            })
            .collect()
    }

    /// The connections of a step: `connections: none`, or the reason line and
    /// each connection on its own line, each Unix socket path relative to the
    /// base and in backticks, and each IPv4 or IPv6 connection followed by the
    /// names of `lookups` that answered its address, such as
    /// `140.82.112.3:443 (github.com)`.
    fn connections(
        &self,
        connections: &[Connection],
        lookups: Option<&LookupsRecord>,
    ) -> Vec<String> {
        if connections.is_empty() {
            return vec!["connections: none".to_owned()];
        }
        let detail = Detail {
            reason: "connections".to_owned(),
            entries: connections
                .iter()
                .map(|connection| {
                    let text = connection.text(|path| format!("`{}`", self.path(path)));
                    let names = connection_names(connection, lookups);
                    if names.is_empty() {
                        Entry::plain(text)
                    } else {
                        Entry::plain(format!("{text} ({})", names.join(", ")))
                    }
                })
                .collect(),
        };
        detail_lines(&detail, None)
    }

    /// The Unix sockets that a step's command was refused, when there are any:
    /// the reason line `sockets refused` and each socket on its own line in the
    /// form of the connections, with the hint `add it to sockets = [...] if the
    /// command needs it`, which names the resolved path, the one that a pattern
    /// must match, when the tracer resolved the socket to another path; then,
    /// past [`MAX_REFUSED_SOCKETS`], a line with the count of the rest. Nothing
    /// for a step that was refused none.
    fn refused_sockets(
        &self,
        refused: Option<&RefusedSocketsRecord>,
    ) -> Vec<String> {
        let Some(refused) =
            refused.filter(|refused| !refused.sockets.is_empty() || refused.omitted != 0)
        else {
            return Vec::new();
        };
        let mut entries: Vec<Entry> = refused
            .sockets
            .iter()
            .map(|socket| {
                let text = socket.text(|path| format!("`{}`", self.path(path)));
                let what = match socket {
                    Connection::UnixPath {
                        resolved: Some(resolved),
                        ..
                    } => format!("`{}`", resolved.display()),
                    Connection::UnixPath { resolved: None, .. }
                    | Connection::UnixAbstract { .. }
                    | Connection::Ipv4 { .. }
                    | Connection::Ipv6 { .. } => "it".to_owned(),
                };
                Entry::noted(
                    text,
                    format!("add {what} to sockets = [...] if the command needs it"),
                )
            })
            .collect();
        if refused.omitted != 0 {
            let sockets = if refused.omitted == 1 {
                "socket"
            } else {
                "sockets"
            };
            entries.push(Entry::plain(format!(
                "+{} more {sockets} refused past the first {MAX_REFUSED_SOCKETS}",
                refused.omitted
            )));
        }
        detail_lines(
            &Detail {
                reason: "sockets refused".to_owned(),
                entries,
            },
            None,
        )
    }

    /// The untracked `/proc` and `/sys` accesses of a step: `none`, or the reason
    /// line and each path on its own line with its access kinds.
    fn untracked(
        &self,
        untracked: &[(PathBuf, AccessBits)],
    ) -> Vec<String> {
        if untracked.is_empty() {
            return vec!["untracked /proc and /sys accesses: none".to_owned()];
        }
        let detail = Detail {
            reason: "untracked /proc and /sys accesses".to_owned(),
            entries: untracked
                .iter()
                .map(|(path, access)| {
                    Entry::noted(
                        format!("`{}`", self.path(path)),
                        crate::render::access_kinds(*access),
                    )
                })
                .collect(),
        };
        detail_lines(&detail, None)
    }
}

/// The names of `lookups` that answered the address of `connection`, an IPv4 or
/// IPv6 connection, in the order of the record; none for a Unix socket, or for
/// an address that no kept name answered.
fn connection_names<'r>(
    connection: &Connection,
    lookups: Option<&'r LookupsRecord>,
) -> Vec<&'r str> {
    let address: std::net::IpAddr = match connection {
        Connection::Ipv4 { address, .. } => (*address).into(),
        Connection::Ipv6 { address, .. } => (*address).into(),
        Connection::UnixPath { .. } | Connection::UnixAbstract { .. } => return Vec::new(),
    };
    lookups
        .map_or(&[][..], |lookups| lookups.names.as_slice())
        .iter()
        .filter(|looked_up| {
            looked_up
                .addresses
                .iter()
                .any(|answered| answered.0.to_canonical() == address.to_canonical())
        })
        .map(|looked_up| looked_up.name.as_str())
        .collect()
}

/// The names that a step's command looked up, as `kizz why` shows them:
/// `names looked up: none`, or the reason line and one entry for each name, with
/// its addresses, `no address`, or `refused` with the reason, and the count of
/// its lookups when it is more than 1; then, when the command looked up more
/// than [`MAX_LOOKED_UP_NAMES`] distinct names, a line with the count of the
/// lookups of names that the record does not keep.
fn looked_up_lines(lookups: Option<&LookupsRecord>) -> Vec<String> {
    let Some(lookups) = lookups.filter(|lookups| !lookups.names.is_empty() || lookups.omitted != 0)
    else {
        return vec!["names looked up: none".to_owned()];
    };
    let mut entries: Vec<Entry> = lookups
        .names
        .iter()
        .map(|looked_up| Entry::noted(looked_up.name.clone(), lookup_note(looked_up)))
        .collect();
    if lookups.omitted != 0 {
        entries.push(Entry::plain(omitted_text(lookups.omitted)));
    }
    detail_lines(
        &Detail {
            reason: "names looked up".to_owned(),
            entries,
        },
        None,
    )
}

/// What output shows for the looked-up name `looked_up`, in `kizz why`, the
/// observation report and the live output of a build: its addresses, separated
/// by `, `, `no address`, or `refused, ` and the reason, followed by the count of
/// its lookups in parentheses when it is more than 1, such as `refused,
/// unlisted (2 lookups)`.
#[must_use]
pub fn lookup_note(looked_up: &NameLookup) -> String {
    let answer = match looked_up.refused {
        Some(reason) => format!("refused, {reason}"),
        None if looked_up.addresses.is_empty() => "no address".to_owned(),
        None => {
            looked_up
                .addresses
                .iter()
                .map(|answered| answered.0.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        },
    };
    if looked_up.count > 1 {
        format!("{answer} ({} lookups)", looked_up.count)
    } else {
        answer
    }
}

/// The line of `omitted` lookups of names that a record does not keep, past the
/// cap of [`MAX_LOOKED_UP_NAMES`] names: `+N more lookups of names past the
/// first 1024`. A name past the cap is not kept, so each of its lookups counts.
#[must_use]
pub fn omitted_text(omitted: u64) -> String {
    let lookups = if omitted == 1 { "lookup" } else { "lookups" };
    format!("+{omitted} more {lookups} of names past the first {MAX_LOOKED_UP_NAMES}")
}

/// How a recorded command ended, as `kizz why` shows it: its exit code, the signal
/// that killed it, or why it never started.
fn exit_text(exit: StepExit) -> String {
    match exit {
        StepExit::Exited { code } => format!("exit: {code}"),
        StepExit::Signaled { signal } => format!("signal: {}", signal_name(signal)),
        StepExit::ProgramNotFound => "exit: none, the program was not found".to_owned(),
        StepExit::ProgramNotExecutable => "exit: none, the program is not executable".to_owned(),
        StepExit::NotStarted => "exit: none, the command could not start".to_owned(),
    }
}

/// The name of the Linux signal with number `signal`, such as `SIGKILL`, or the
/// number for a signal without a name, such as a real-time signal.
pub(crate) fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPWR",
        31 => "SIGSYS",
        _ => return signal.to_string(),
    };
    name.to_owned()
}

/// The lines of `bytes`, with invalid UTF-8 replaced: a final line without a
/// newline counts, and nothing after a final newline does.
pub(crate) fn text_lines(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    text.split('\n').map(str::to_owned).collect()
}

/// `count` lines, as `1 line` or `N lines`.
fn line_count(count: usize) -> String {
    if count == 1 {
        "1 line".to_owned()
    } else {
        format!("{count} lines")
    }
}

/// The output lines of `step`, as [`output_lines`] gives them with `whole`, or,
/// for a command marked interactive, the line that says that none is stored
/// because it had the terminal; none when the step record is gone.
fn stored_output(
    step: &WhyStep,
    whole: bool,
) -> Vec<String> {
    if step.interactive {
        return vec![
            "    output: none stored, the command was interactive and had the terminal".to_owned(),
        ];
    }
    step.output
        .as_ref()
        .map_or_else(Vec::new, |output| output_lines(output, whole))
}

/// A step's stored output, indented under its step: with `whole`, each stream
/// under its heading, `stdout:` and `stderr:` for split capture or `output:` for
/// merged capture, or the heading followed by `none` when the stream is empty;
/// without it, one line with the number of lines of each stream.
fn output_lines(
    output: &RecordedOutput,
    whole: bool,
) -> Vec<String> {
    let streams: Vec<(&str, Vec<String>)> = match output {
        RecordedOutput::Split { stdout, stderr } => {
            vec![
                ("stdout", text_lines(stdout)),
                ("stderr", text_lines(stderr)),
            ]
        },
        RecordedOutput::Merged { output } => vec![("output", text_lines(output))],
    };
    if !whole {
        let counts: Vec<String> = streams
            .iter()
            .map(|(name, lines)| format!("{name}: {}", line_count(lines.len())))
            .collect();
        return vec![format!("    {}", counts.join(", "))];
    }
    let mut shown = Vec::new();
    for (name, lines) in streams {
        if lines.is_empty() {
            shown.push(format!("    {name}: none"));
            continue;
        }
        shown.push(format!("    {name}:"));
        shown.extend(lines.into_iter().map(|line| format!("      {line}")));
    }
    shown
}

/// Unit tests for how a step ended and its output.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use kizz_store::{RecordedOutput, StepExit};

    use super::{exit_text, output_lines, signal_name, text_lines};

    /// Every way a command ends has its text, and a signal is named when it has a
    /// name.
    #[test]
    fn exits_are_shown() {
        assert_eq!(exit_text(StepExit::Exited { code: 3 }), "exit: 3");
        assert_eq!(
            exit_text(StepExit::Signaled { signal: 9 }),
            "signal: SIGKILL"
        );
        assert_eq!(exit_text(StepExit::Signaled { signal: 40 }), "signal: 40");
        assert_eq!(
            exit_text(StepExit::ProgramNotFound),
            "exit: none, the program was not found"
        );
        assert_eq!(signal_name(15), "SIGTERM");
        assert_eq!(signal_name(0), "0");
    }

    /// A final line without a newline counts; an empty output has no lines.
    #[test]
    fn lines_are_split() {
        assert_eq!(text_lines(b""), Vec::<String>::new());
        assert_eq!(text_lines(b"a\nb\n"), ["a", "b"]);
        assert_eq!(text_lines(b"a\n\nb"), ["a", "", "b"]);
        assert_eq!(text_lines(b"\n"), [""]);
    }

    /// Split output shows each stream under its heading, or `none`, and its counts
    /// without `whole`; merged output has one `output:` heading.
    #[test]
    fn output_is_shown_whole_or_counted() {
        let split = RecordedOutput::Split {
            stdout: b"one\ntwo\n".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(output_lines(&split, false), [
            "    stdout: 2 lines, stderr: 0 lines"
        ]);
        assert_eq!(output_lines(&split, true), [
            "    stdout:",
            "      one",
            "      two",
            "    stderr: none"
        ]);
        let merged = RecordedOutput::Merged {
            output: b"x".to_vec(),
        };
        assert_eq!(output_lines(&merged, false), ["    output: 1 line"]);
        assert_eq!(output_lines(&merged, true), ["    output:", "      x"]);
    }
}
