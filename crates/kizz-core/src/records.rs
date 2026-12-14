// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The machine format of a build ("Machine format"): the records that
//! `kizz build --json` writes to standard output and `kizz build --output=FILE`
//! writes to a file, as JSON Lines, one JSON object on each line.
//!
//! Every record has a `type`: `build`, `task`, `step`, `input`, `failure`,
//! `warning` or `summary`. The first record is the `build` record, with
//! [`FORMAT`] and [`VERSION`], and the last is the `summary` record.
//! [`RECORD_FIELDS`] lists the fields of each type, in the order every record of
//! that type writes them, and the members of a field that holds objects by their
//! path, such as `fields[].name`; a field without a value is `null`, never left
//! out.
//!
//! The records come from the same model as the progress lines of
//! [`crate::progress`], so the statuses and counts cannot differ from the text: a
//! `task` record and its `step` records for each run that has a progress line
//! ([`progress::progress_runs`]), each `step` record of a step that ran followed
//! by an `input` record for each changed input of its reasons, then one `task`
//! record, with status `unchanged`, and its `step` records, with status `cached`,
//! for each fully cached
//! task, in the build's order; a `failure` record for each task failing when the
//! build ends, in failure order ([`progress::held_failures`]), which holds what
//! its block holds; a `warning` record for each kind of held warning; and the
//! `summary` record, with the counts of the final line ([`BuildCounts`]).
//!
//! Times are in seconds, with three decimals: `seconds` is the time of the run or
//! step, as its line shows it, and `last_seconds` the time of the record that the
//! cache check compared it with, `null` when there is none.

use std::collections::{BTreeMap, BTreeSet};

use kizz_store::{TaskId, Verdict};
use kizz_trace::{CapturedOutput, Termination};

use crate::{
    build::{BuildReport, TaskResult, task_id},
    progress::{
        self, BLOCK_MISSING_PATHS, BLOCK_OUTPUT_LINES, BuildCounts, HeldFailure, changed_fetches,
        message_lines,
    },
    render::{InputFacts, Render},
    report::write_json_string,
    runtime::{TaskFailure, unchecked_headline},
    why::{signal_name, text_lines},
};

/// The name of the format, the `format` field of the `build` record.
pub const FORMAT: &str = "kizz-build";

/// The version of the format, the `version` field of the `build` record.
///
/// A new field or record type may appear without a new version; a field that
/// changes its meaning or disappears raises it.
pub const VERSION: u64 = 1;

/// The fields of one type of record, in the order its records write them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordFields {
    /// The type of the record, its `type` field.
    pub record: &'static str,
    /// Its fields, `type` first.
    pub fields: &'static [&'static str],
}

/// Every type of record with its fields, in the order of the records of a build
/// ("Machine format").
pub const RECORD_FIELDS: &[RecordFields] = &[
    RecordFields {
        record: "build",
        fields: &["type", "format", "version", "targets"],
    },
    RecordFields {
        record: "task",
        fields: &[
            "type",
            "task",
            "file",
            "line",
            "pass",
            "status",
            "ok",
            "seconds",
            "last_seconds",
        ],
    },
    RecordFields {
        record: "step",
        fields: &[
            "type",
            "task",
            "file",
            "line",
            "pass",
            "step",
            "kind",
            "command",
            "status",
            "ok",
            "seconds",
            "last_seconds",
        ],
    },
    RecordFields {
        record: "input",
        fields: &[
            "type",
            "task",
            "file",
            "line",
            "pass",
            "step",
            "path",
            "kind",
            "kinds",
            "change",
            "detail",
            "fields",
            "fields[].name",
            "fields[].old",
            "fields[].new",
            "added",
            "removed",
            "retyped",
            "writer",
            "self_inflicted",
        ],
    },
    RecordFields {
        record: "failure",
        fields: &[
            "type",
            "task",
            "file",
            "line",
            "pass",
            "step",
            "command",
            "cwd",
            "exit",
            "signal",
            "expect",
            "message",
            "missing",
            "missing_count",
            "print",
            "output",
            "output_lines",
        ],
    },
    RecordFields {
        record: "warning",
        fields: &[
            "type",
            "kind",
            "count",
            "first_file",
            "first_line",
            "messages",
        ],
    },
    RecordFields {
        record: "summary",
        fields: &[
            "type",
            "verdict",
            "tasks",
            "failed",
            "ran",
            "cached",
            "intermediate_failures",
            "seconds",
            "status",
        ],
    },
];

/// Every field of every type of record as the reference names it, `type.field`,
/// such as `task.status`, in the order of [`RECORD_FIELDS`].
#[must_use]
pub fn field_paths() -> Vec<String> {
    RECORD_FIELDS
        .iter()
        .flat_map(|record| {
            record
                .fields
                .iter()
                .map(|field| format!("{}.{field}", record.record))
        })
        .collect()
}

/// The fields of the records of type `record`, in order, without the members of a
/// field that holds objects, or `None` for an unknown type.
#[must_use]
pub fn fields_of(record: &str) -> Option<Vec<&'static str>> {
    RECORD_FIELDS
        .iter()
        .find(|fields| fields.record == record)
        .map(|fields| {
            fields
                .fields
                .iter()
                .copied()
                .filter(|field| !field.contains('.'))
                .collect()
        })
}

/// The value of one field of a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    /// No value: `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A count, a line or a number of a pass or a step.
    Number(u64),
    /// An exit code.
    Integer(i64),
    /// A time in nanoseconds, written in seconds with three decimals.
    Seconds(u64),
    /// A string.
    Text(String),
    /// An array of strings.
    Texts(Vec<String>),
    /// An array of exit codes.
    Integers(Vec<i64>),
    /// An array of objects, each with its string members in order.
    Objects(Vec<Vec<(&'static str, String)>>),
}

impl Field {
    /// A count or a number.
    fn count(value: usize) -> Self {
        Self::Number(u64::try_from(value).unwrap_or(u64::MAX))
    }

    /// A time, or `null`.
    fn seconds(nanos: Option<u64>) -> Self {
        nanos.map_or(Self::Null, Self::Seconds)
    }

    /// A string, or `null`.
    fn text(value: Option<String>) -> Self {
        value.map_or(Self::Null, Self::Text)
    }

    /// Append the field to `text` as JSON.
    fn write(
        &self,
        text: &mut String,
    ) {
        match self {
            Self::Null => text.push_str("null"),
            Self::Bool(value) => text.push_str(if *value { "true" } else { "false" }),
            Self::Number(value) => text.push_str(&value.to_string()),
            Self::Integer(value) => text.push_str(&value.to_string()),
            Self::Seconds(nanos) => text.push_str(&seconds_text(*nanos)),
            Self::Text(value) => write_json_string(text, value),
            Self::Texts(values) => {
                text.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    write_json_string(text, value);
                }
                text.push(']');
            },
            Self::Integers(values) => {
                let values: Vec<String> = values.iter().map(ToString::to_string).collect();
                text.push('[');
                text.push_str(&values.join(","));
                text.push(']');
            },
            Self::Objects(objects) => {
                text.push('[');
                for (index, members) in objects.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    text.push('{');
                    for (position, (name, value)) in members.iter().enumerate() {
                        if position > 0 {
                            text.push(',');
                        }
                        write_json_string(text, name);
                        text.push(':');
                        write_json_string(text, value);
                    }
                    text.push('}');
                }
                text.push(']');
            },
        }
    }
}

/// Nanoseconds in a millisecond.
const NANOS_PER_MILLISECOND: u64 = 1_000_000;

/// Half of [`NANOS_PER_MILLISECOND`], to round to the nearest millisecond.
const HALF_MILLISECOND: u64 = 500_000;

/// The time `nanos` in seconds with three decimals, such as `41.200`, rounded to
/// the nearest millisecond.
#[must_use]
pub fn seconds_text(nanos: u64) -> String {
    let milliseconds = nanos.saturating_add(HALF_MILLISECOND) / NANOS_PER_MILLISECOND;
    format!("{}.{:03}", milliseconds / 1000, milliseconds % 1000)
}

/// One record: its type and its fields, in the order of [`RECORD_FIELDS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Its fields, each with its name, `type` first.
    pub fields: Vec<(&'static str, Field)>,
}

impl Record {
    /// A record of type `record` with the fields `fields`, which follow `type`.
    fn new(
        record: &'static str,
        fields: Vec<(&'static str, Field)>,
    ) -> Self {
        let mut all = vec![("type", Field::Text(record.to_owned()))];
        all.extend(fields);
        Self { fields: all }
    }

    /// The record as one line of JSON, without a newline.
    #[must_use]
    pub fn line(&self) -> String {
        let mut text = String::from("{");
        for (index, (name, value)) in self.fields.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            write_json_string(&mut text, name);
            text.push(':');
            value.write(&mut text);
        }
        text.push('}');
        text
    }
}

/// The held warnings of one kind, as a `warning` record holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarningGroup {
    /// The kind, such as `unchecked`; `general` for the warnings that belong to
    /// no task.
    pub kind: &'static str,
    /// The `kizz.md` and line of the first task of the kind, when one is known.
    pub first: Option<(String, usize)>,
    /// Every warning of the kind, whole, in the order they occurred.
    pub messages: Vec<String>,
}

/// What a build's records hold beyond its [`BuildReport`].
#[derive(Debug, Clone, Copy)]
pub struct BuildFacts<'a> {
    /// The target expression, as given.
    pub targets: &'a str,
    /// The lines that each task's program printed in its latest run.
    pub prints: &'a BTreeMap<TaskId, Vec<String>>,
    /// The held warnings, by kind, in the order of their lines.
    pub warnings: &'a [WarningGroup],
    /// The verdict of the final line, such as `build succeeded`.
    pub verdict: &'a str,
    /// How long the build took, in nanoseconds.
    pub nanos: u64,
    /// The exit status.
    pub status: u8,
}

/// Every record of the build `report`, rendered with `render`, in order: the
/// `build` record, the `task` and `step` records, the `failure` records, the
/// `warning` records and the `summary` record.
#[must_use]
pub fn build_records(
    render: &Render,
    report: &BuildReport,
    facts: &BuildFacts<'_>,
) -> Vec<Record> {
    let mut records = vec![Record::new("build", vec![
        ("format", Field::Text(FORMAT.to_owned())),
        ("version", Field::Number(VERSION)),
        ("targets", Field::Text(facts.targets.to_owned())),
    ])];
    let runs = progress::progress_runs(report);
    let ran: BTreeSet<TaskId> = runs
        .iter()
        .map(|(_, result)| task_id(&result.task))
        .collect();
    for (pass, result) in &runs {
        records.extend(run_records(render, *pass, result));
    }
    let mut latest: BTreeMap<TaskId, (usize, &TaskResult)> = BTreeMap::new();
    for pass in &report.passes {
        for result in &pass.tasks {
            latest.insert(task_id(&result.task), (pass.number, result));
        }
    }
    for id in report.order.iter().filter(|id| !ran.contains(*id)) {
        if let Some((pass, result)) = latest.get(id) {
            records.extend(cached_records(render, *pass, result));
        }
    }
    for held in progress::held_failures(report) {
        let prints = facts
            .prints
            .get(&task_id(&held.result.task))
            .map_or(&[][..], Vec::as_slice);
        records.push(failure_record(render, held, prints));
    }
    records.extend(facts.warnings.iter().map(warning_record));
    let counts = BuildCounts::of(report);
    records.push(Record::new("summary", vec![
        ("verdict", Field::Text(facts.verdict.to_owned())),
        ("tasks", Field::count(counts.tasks)),
        ("failed", Field::count(counts.failed)),
        ("ran", Field::count(counts.ran)),
        ("cached", Field::count(counts.cached)),
        (
            "intermediate_failures",
            Field::count(counts.intermediate_failures),
        ),
        ("seconds", Field::Seconds(facts.nanos)),
        ("status", Field::Number(u64::from(facts.status))),
    ]));
    records
}

/// The fields that every `task`, `step` and `failure` record of the run `result`
/// in pass `pass` starts with: `task`, `file`, `line` and `pass`.
fn task_fields(
    render: &Render,
    pass: usize,
    result: &TaskResult,
) -> Vec<(&'static str, Field)> {
    vec![
        ("task", Field::Text(result.task.display_name())),
        ("file", Field::Text(render.path(result.task.file.as_path()))),
        ("line", Field::count(result.task.line)),
        ("pass", Field::count(pass)),
    ]
}

/// The `task` record and the `step` records of the run `result` in pass `pass`,
/// which has a progress line: its status and times as its task line shows them,
/// then a `step` record for each fetch that changed files and for each step,
/// cached ones included.
fn run_records(
    render: &Render,
    pass: usize,
    result: &TaskResult,
) -> Vec<Record> {
    let (this, last) = progress::task_times(result);
    let mut fields = task_fields(render, pass, result);
    fields.extend([
        ("status", Field::Text(progress::task_status(render, result))),
        ("ok", Field::Bool(!result.failed())),
        ("seconds", Field::Seconds(this)),
        ("last_seconds", Field::seconds(last)),
    ]);
    let mut records = vec![Record::new("task", fields)];
    for (fetch, nanos) in changed_fetches(result) {
        let mut fields = task_fields(render, pass, result);
        fields.extend([
            ("step", Field::Null),
            ("kind", Field::Text("fetch".to_owned())),
            ("command", Field::Text(Render::fetch_named(fetch))),
            ("status", Field::text(Render::fetch_line(fetch))),
            ("ok", Field::Bool(true)),
            ("seconds", Field::Seconds(nanos)),
            ("last_seconds", Field::Null),
        ]);
        records.push(Record::new("step", fields));
    }
    records.extend(step_records(render, pass, result));
    records
}

/// The `task` record, with status `unchanged`, and the `step` records, each
/// `cached`, of the fully cached task whose latest run, in pass `pass`, is
/// `result`; its time is the time kizz spent on that run.
fn cached_records(
    render: &Render,
    pass: usize,
    result: &TaskResult,
) -> Vec<Record> {
    let mut fields = task_fields(render, pass, result);
    fields.extend([
        ("status", Field::Text("unchanged".to_owned())),
        ("ok", Field::Bool(!result.failed())),
        ("seconds", Field::Seconds(result.duration_nanos)),
        ("last_seconds", Field::Null),
    ]);
    let mut records = vec![Record::new("task", fields)];
    records.extend(step_records(render, pass, result));
    records
}

/// A `step` record for each step of the run `result` in pass `pass`, in order,
/// with its status as its step line shows it, each of a step that ran followed by
/// its `input` records.
fn step_records(
    render: &Render,
    pass: usize,
    result: &TaskResult,
) -> Vec<Record> {
    let mut records = Vec::new();
    for decision in &result.decisions {
        let step = Field::Number(u64::from(decision.position).saturating_add(1));
        let mut fields = task_fields(render, pass, result);
        fields.extend([
            ("step", step.clone()),
            ("kind", Field::Text("command".to_owned())),
            ("command", Field::Text(decision.command.clone())),
            (
                "status",
                Field::Text(progress::decision_status(render, decision)),
            ),
            (
                "ok",
                Field::Bool(result.failed_step != Some(decision.position)),
            ),
            ("seconds", Field::seconds(decision.duration_nanos)),
            (
                "last_seconds",
                Field::seconds(decision.previous_duration_nanos),
            ),
        ]);
        records.push(Record::new("step", fields));
        if let Verdict::Ran(explanation) = &decision.verdict {
            for input in render.explanation_inputs(explanation) {
                let mut fields = task_fields(render, pass, result);
                fields.push(("step", step.clone()));
                fields.extend(input_fields(render, &input));
                records.push(Record::new("input", fields));
            }
        }
    }
    records
}

/// The fields of the `input` record of `input` after `step`: `path`, as paths
/// show, `kind`, `kinds`, `change`, `detail`, `fields`, `added`, `removed`,
/// `retyped`, `writer` and `self_inflicted`.
fn input_fields(
    render: &Render,
    input: &InputFacts,
) -> Vec<(&'static str, Field)> {
    vec![
        ("path", Field::Text(render.path(&input.path))),
        ("kind", Field::Text(input.kind.name().to_owned())),
        (
            "kinds",
            Field::Texts(
                input
                    .kinds
                    .iter()
                    .map(|kind| kind.name().to_owned())
                    .collect(),
            ),
        ),
        ("change", Field::Text(input.change.to_owned())),
        ("detail", Field::Text(input.detail.clone())),
        (
            "fields",
            Field::Objects(
                input
                    .fields
                    .iter()
                    .map(|field| {
                        vec![
                            ("name", field.name.clone()),
                            ("old", field.old.clone()),
                            ("new", field.new.clone()),
                        ]
                    })
                    .collect(),
            ),
        ),
        ("added", Field::Texts(input.added.clone())),
        ("removed", Field::Texts(input.removed.clone())),
        ("retyped", Field::Texts(input.retyped.clone())),
        ("writer", Field::Text(input.writer.clone())),
        (
            "self_inflicted",
            Field::Bool(input.self_inflicted.is_some()),
        ),
    ]
}

/// What a failure record says of the command of a failure, when it has one.
struct CommandFacts {
    /// The command: its arguments joined with spaces.
    command: String,
    /// Its working directory, as paths show.
    cwd: Option<String>,
    /// How it ended.
    termination: Option<Termination>,
    /// The exit codes its `expect` accepts, for a command that `expect`
    /// rejected.
    expect: Option<Vec<i32>>,
    /// Its captured output.
    output: Option<CapturedOutput>,
}

/// The output lines of a failure record of `output`: the last
/// [`BLOCK_OUTPUT_LINES`] lines of each stream, standard output first for split
/// capture, as the block shows them, and how many lines all streams hold.
fn output_fields(output: &CapturedOutput) -> (Vec<String>, usize) {
    let streams: Vec<&[u8]> = match output {
        CapturedOutput::Split { stdout, stderr } => vec![stdout, stderr],
        CapturedOutput::Merged { output } => vec![output],
    };
    let mut shown = Vec::new();
    let mut total = 0_usize;
    for bytes in streams {
        let lines = text_lines(bytes);
        total = total.saturating_add(lines.len());
        let skipped = lines.len().saturating_sub(BLOCK_OUTPUT_LINES);
        shown.extend(lines.into_iter().skip(skipped));
    }
    (shown, total)
}

/// What a failure record says of the failure of the run `result`: the position
/// of its failing step, its command, and its error lines, as the block shows them.
/// A failure of `--fail-unchecked` names its first unchecked command.
fn failure_facts(
    render: &Render,
    result: &TaskResult,
) -> (Option<u32>, Option<CommandFacts>, Vec<String>) {
    let decision = result.failed_step.and_then(|position| {
        result
            .decisions
            .iter()
            .find(|decision| decision.position == position)
    });
    match result.result.as_ref().err() {
        None => (None, None, Vec::new()),
        Some(TaskFailure::Program { message }) => {
            (
                decision.map(|decision| decision.position),
                decision.map(|decision| {
                    CommandFacts {
                        command: decision.command.clone(),
                        cwd: None,
                        termination: None,
                        expect: None,
                        output: None,
                    }
                }),
                message_lines(message),
            )
        },
        Some(TaskFailure::UnexpectedExit { exit, message }) => {
            (
                result.failed_step,
                Some(CommandFacts {
                    command: exit.argv.join(" "),
                    cwd: Some(render.path(exit.cwd.as_path())),
                    termination: Some(exit.termination),
                    expect: Some(exit.expect.clone()),
                    output: Some(exit.output.clone()),
                }),
                message_lines(message),
            )
        },
        Some(TaskFailure::Unchecked { exits, invoked }) => {
            (
                None,
                exits.first().map(|exit| {
                    CommandFacts {
                        command: exit.command(),
                        cwd: Some(render.path(exit.cwd.as_path())),
                        termination: Some(exit.termination),
                        expect: None,
                        output: Some(exit.output.clone()),
                    }
                }),
                vec![format!(
                    "error: {}",
                    unchecked_headline(exits.len(), invoked)
                )],
            )
        },
    }
}

/// The `failure` record of the failing task `held`, whose program printed
/// `prints` in its latest run: what its block shows ([`progress::failure_block`]).
/// One without a command has `null` for the fields of a command.
fn failure_record(
    render: &Render,
    held: HeldFailure<'_>,
    prints: &[String],
) -> Record {
    let result = held.result;
    let mut fields = task_fields(render, held.pass, result);
    let (step, command, message) = failure_facts(render, result);
    let termination = command.as_ref().and_then(|command| command.termination);
    let output = command
        .as_ref()
        .and_then(|command| command.output.as_ref())
        .map(output_fields);
    let missing: Vec<String> = if result.missing.len() > BLOCK_MISSING_PATHS {
        Vec::new()
    } else {
        result
            .missing
            .iter()
            .map(|path| render.path(path))
            .collect()
    };
    fields.extend([
        (
            "step",
            step.map_or(Field::Null, |position| {
                Field::Number(u64::from(position).saturating_add(1))
            }),
        ),
        (
            "command",
            Field::text(command.as_ref().map(|command| command.command.clone())),
        ),
        (
            "cwd",
            Field::text(command.as_ref().and_then(|command| command.cwd.clone())),
        ),
        ("exit", match termination {
            Some(Termination::Exited(code)) => Field::Integer(i64::from(code)),
            Some(Termination::Signaled(_)) | None => Field::Null,
        }),
        ("signal", match termination {
            Some(Termination::Signaled(signal)) => Field::Text(signal_name(signal)),
            Some(Termination::Exited(_)) | None => Field::Null,
        }),
        (
            "expect",
            command
                .as_ref()
                .and_then(|command| command.expect.as_ref())
                .map_or(Field::Null, |expect| {
                    Field::Integers(expect.iter().map(|code| i64::from(*code)).collect())
                }),
        ),
        ("message", Field::Text(message.join("\n"))),
        ("missing", Field::Texts(missing)),
        ("missing_count", Field::count(result.missing.len())),
        ("print", Field::Texts(prints.to_vec())),
        (
            "output",
            output
                .as_ref()
                .map_or(Field::Null, |(lines, _)| Field::Texts(lines.clone())),
        ),
        (
            "output_lines",
            output
                .as_ref()
                .map_or(Field::Null, |(_, count)| Field::count(*count)),
        ),
    ]);
    Record::new("failure", fields)
}

/// The `warning` record of the held warnings `group`.
fn warning_record(group: &WarningGroup) -> Record {
    Record::new("warning", vec![
        ("kind", Field::Text(group.kind.to_owned())),
        ("count", Field::count(group.messages.len())),
        (
            "first_file",
            Field::text(group.first.as_ref().map(|(file, _)| file.clone())),
        ),
        (
            "first_line",
            group
                .first
                .as_ref()
                .map_or(Field::Null, |(_, line)| Field::count(*line)),
        ),
        ("messages", Field::Texts(group.messages.clone())),
    ])
}

/// Unit tests of the fields, the times and the JSON of records.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::path::PathBuf;

    use kizz_store::{AccessBits, Change, ChangedInput, DirEntry, EntryKind, Owner, Writer};

    use super::{
        Field, RECORD_FIELDS, Record, WarningGroup, field_paths, fields_of, input_fields,
        seconds_text, warning_record,
    };
    use crate::render::{Render, change_text, kinds_label};

    /// The names of the fields of `record`.
    fn names(record: &Record) -> Vec<&'static str> {
        record.fields.iter().map(|(name, _)| *name).collect()
    }

    /// Times are seconds with three decimals, rounded to the millisecond.
    #[test]
    fn seconds_have_three_decimals() {
        assert_eq!(seconds_text(0), "0.000");
        assert_eq!(seconds_text(400_000_000), "0.400");
        assert_eq!(seconds_text(41_199_600_000), "41.200");
        assert_eq!(seconds_text(72_000_000_000), "72.000");
        assert_eq!(seconds_text(1_499_999), "0.001");
    }

    /// Each type of record is listed once, `type` first, and every path is
    /// `type.field`.
    #[test]
    fn every_record_type_lists_type_first() {
        let types: Vec<&str> = RECORD_FIELDS.iter().map(|fields| fields.record).collect();
        assert_eq!(types, [
            "build", "task", "step", "input", "failure", "warning", "summary"
        ]);
        for fields in RECORD_FIELDS {
            assert_eq!(fields.fields.first(), Some(&"type"), "{fields:?}");
        }
        assert_eq!(
            field_paths().first().map(String::as_str),
            Some("build.type")
        );
        assert_eq!(fields_of("nothing"), None);
        assert!(field_paths().contains(&"input.fields[].name".to_owned()));
        assert_eq!(
            fields_of("input").unwrap().get(11..15),
            Some(&["fields", "added", "removed", "retyped"][..])
        );
    }

    /// A warning record has the fields of its type, in order, and its line is
    /// one JSON object that `serde_json` reads back, with strings escaped.
    #[test]
    fn a_warning_record_is_one_json_object() {
        let record = warning_record(&WarningGroup {
            kind: "unchecked",
            first: Some(("kizz.md".to_owned(), 17)),
            messages: vec!["a \"quoted\"\nline".to_owned()],
        });
        assert_eq!(fields_of("warning"), Some(names(&record)));
        let line = record.line();
        assert!(!line.contains('\n'), "{line}");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "type": "warning",
                "kind": "unchecked",
                "count": 1,
                "first_file": "kizz.md",
                "first_line": 17,
                "messages": ["a \"quoted\"\nline"],
            })
        );
        let general = warning_record(&WarningGroup {
            kind: "general",
            first: None,
            messages: Vec::new(),
        });
        assert_eq!(general.fields.get(3), Some(&("first_file", Field::Null)));
    }

    /// Every kind of field writes valid JSON.
    #[test]
    fn every_field_writes_json() {
        let record = Record {
            fields: vec![
                ("null", Field::Null),
                ("bool", Field::Bool(true)),
                ("number", Field::Number(3)),
                ("integer", Field::Integer(-2)),
                ("seconds", Field::Seconds(1_500_000_000)),
                ("text", Field::Text("x".to_owned())),
                ("texts", Field::Texts(vec!["a".to_owned(), "b".to_owned()])),
                ("integers", Field::Integers(vec![0, 1])),
                (
                    "objects",
                    Field::Objects(vec![vec![
                        ("name", "a".to_owned()),
                        ("old", "\"".to_owned()),
                    ]]),
                ),
            ],
        };
        let mut value: serde_json::Value = serde_json::from_str(&record.line()).unwrap();
        let seconds = value["seconds"].as_f64().unwrap();
        assert!((seconds - 1.5).abs() < 1e-9, "{seconds}");
        value["seconds"] = serde_json::Value::Null;
        assert_eq!(
            value,
            serde_json::json!({
                "null": null,
                "bool": true,
                "number": 3,
                "integer": -2,
                "seconds": null,
                "text": "x",
                "texts": ["a", "b"],
                "integers": [0, 1],
                "objects": [{"name": "a", "old": "\""}],
            })
        );
    }

    /// An input record's fields hold the kinds, the change word and text, the
    /// differing fields and the names, from the same functions as the entry of an
    /// explanation, with the path as paths show.
    #[test]
    fn an_input_record_holds_the_kinds_and_changes_of_its_input() {
        let render = Render {
            base: PathBuf::from("/p"),
            home: None,
            verbose: false,
        };
        let user = |uid| Owner { uid, gid: 0 };
        let input = ChangedInput {
            path: PathBuf::from("/p/dir"),
            change: Change::Entries {
                appeared: vec![DirEntry {
                    name: b"c".to_vec(),
                    kind: EntryKind::File,
                }],
                disappeared: vec![DirEntry {
                    name: b"a".to_vec(),
                    kind: EntryKind::File,
                }],
                retyped: Vec::new(),
            },
            writer: Writer::Outside,
            self_inflicted: None,
            access: Some(AccessBits(AccessBits::LIST | AccessBits::PROBE)),
        };
        let record = Record {
            fields: input_fields(&render, &render.input_facts(&input)),
        };
        let value: serde_json::Value = serde_json::from_str(&record.line()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "path": "dir",
                "kind": "list",
                "kinds": ["list", "probe"],
                "change": "entries",
                "detail": change_text(&input),
                "fields": [],
                "added": ["c"],
                "removed": ["a"],
                "retyped": [],
                "writer": "something outside kizz",
                "self_inflicted": false,
            })
        );
        assert_eq!(kinds_label(&input), "list+probe");
        let owned = ChangedInput {
            change: Change::Owner {
                old: user(1),
                new: user(2),
            },
            access: Some(AccessBits(AccessBits::READ)),
            ..input
        };
        let facts = render.input_facts(&owned);
        assert_eq!(facts.change, "owner");
        assert_eq!(facts.detail, change_text(&owned));
        let fields: Vec<(String, String, String)> = facts
            .fields
            .into_iter()
            .map(|field| (field.name, field.old, field.new))
            .collect();
        assert_eq!(fields, [(
            "owner".to_owned(),
            "1:0".to_owned(),
            "2:0".to_owned()
        )]);
    }
}
