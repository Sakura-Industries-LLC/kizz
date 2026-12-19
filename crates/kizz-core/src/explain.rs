// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Explaining decisions: why a step ran ("Explaining decisions").
//!
//! The engine turns the cache check's [`RunReason`](kizz_store::RunReason) into an
//! [`Explanation`](kizz_store::Explanation) before a step runs:
//!
//! * A step key with no record is explained through the step-position records: when the
//!   task used another key at the same position last time, the reasons compare that key's
//!   specification with this one. The task program, the arguments, the environment, the
//!   working directory, `stdin`, the capture mode, the ignore patterns, the `track`
//!   patterns, the `timestamps` option, and the `machine` names each give their own
//!   reason; a changed program names its block or each loaded module that changed, from
//!   the part hashes of the task record. Without an earlier specification, or when only
//!   the occurrence number differs, the step never ran.
//! * A step whose record names parts of the machine state, and whose cache check found
//!   values of them changed, gives a reason of its own that names each changed value, old
//!   and new, after the changed inputs.
//! * Each changed input names who last wrote it, from the last-writer records: this
//!   command on its previous run, another step in this build, a step of an earlier build,
//!   the program of a task, through `fs.write` or `fs.write_json`, in this build or an
//!   earlier one, or something outside kizz. A write that kizz recorded before the step's
//!   recorded state was taken cannot have changed the path since, so then the writer is
//!   something outside kizz. A task program is named as the writer even when it is the
//!   program of the step's own task.
//! * A changed input is self-inflicted when this command last wrote it on its previous
//!   run and also reads it, or when the step that wrote it in this build runs on every
//!   build, because it is marked `always`, its task is marked `cache=never`, or it
//!   re-runs for a self-inflicted reason itself. A path the command read and wrote before
//!   is not self-inflicted when something outside kizz, another task, or a task program
//!   changed it since; a change that a task program made is never self-inflicted.
//! * A step that re-runs for a self-inflicted input that also made it run in its task's
//!   previous build gets the loud warning for consecutive builds: the step-position
//!   record carries the self-inflicted inputs of the previous build's run.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use kizz_store::{
    AccessBits, BuildId, Change, ChangedInput, ChangedRead, ContentHash, Difference, EnvChange,
    FetchExplanation, LastWriter, LookupsRecord, ModuleChange, ModuleChangeKind, ModuleHash,
    ModuleName, Observation, PathKey, PositionKey, Reason, SelfInflicted, StdinSource, StepKey,
    StepPosition, StepSpecRecord, StoreError, TaskId, TaskLabel, TaskRecord, Txn, Verdict, Writer,
    WrittenBy,
};
use kizz_trace::{AbsolutePath, SoftRefusal};

use crate::runtime::{ProgramHash, ProgramParts, TaskProgram};

/// The identity of a task whose steps the engine runs: what its step positions,
/// last writers, and task record are stored under, and how output names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskIdentity {
    /// The task: the absolute path of its `kizz.md` and its index in the file.
    pub id: TaskId,
    /// The line of the block's opening fence, counting from 1.
    pub line: u32,
    /// The task's name, if any.
    pub name: Option<String>,
    /// The nearest heading above the block, if there is one.
    pub heading: Option<String>,
    /// The targets on the block, in the order written.
    pub targets: Vec<String>,
    /// The hash of the task program.
    pub program: ProgramHash,
    /// The hashes of the program's block and modules.
    pub parts: ProgramParts,
    /// The task directory, at which relative patterns are anchored.
    pub dir: AbsolutePath,
}

impl TaskIdentity {
    /// The identity of the task of the loaded program `program`.
    #[must_use]
    pub fn of(program: &TaskProgram) -> Self {
        let task = program.task();
        Self {
            id: TaskId {
                file: task.file.as_path().to_path_buf(),
                index: task.index,
            },
            line: u32::try_from(task.line).unwrap_or(u32::MAX),
            name: Some(task.name.clone()),
            heading: task.heading.clone(),
            targets: task.targets.clone(),
            program: program.hash(),
            parts: program.parts().clone(),
            dir: task.dir.clone(),
        }
    }

    /// The task as explanations name it.
    #[must_use]
    pub fn label(&self) -> TaskLabel {
        TaskLabel {
            task: self.id.clone(),
            line: self.line,
            heading: self.heading.clone(),
        }
    }

    /// The task record of a run in `build` that had `steps` steps, ended as
    /// `succeeded` says, and made the fetches `fetches`.
    #[must_use]
    pub fn task_record(
        &self,
        succeeded: bool,
        build: BuildId,
        steps: u32,
        fetches: Vec<FetchExplanation>,
    ) -> TaskRecord {
        TaskRecord {
            program_hash: *self.program.as_bytes(),
            succeeded,
            build,
            steps,
            line: self.line,
            heading: self.heading.clone(),
            targets: self.targets.clone(),
            block: ContentHash(self.parts.block),
            modules: self.parts.modules.clone(),
            fetches,
            name: self.name.clone(),
        }
    }
}

/// What a build decided about one step of a task run, for the line `kizz build`
/// prints for each command it runs and for `--explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDecision {
    /// The position of the step in the task's run, counting from zero.
    pub position: u32,
    /// The command: the argument vector joined with spaces.
    pub command: String,
    /// What the build decided.
    pub verdict: Verdict,
    /// How long the command ran in this run, in nanoseconds, as the engine measures
    /// it for the step record's duration; `None` for a step that came from the
    /// cache or was returned again within the build.
    pub duration_nanos: Option<u64>,
    /// The duration, in nanoseconds, of the record that the cache check compared
    /// the step with; `None` when it compared none. Nothing new is stored for it.
    pub previous_duration_nanos: Option<u64>,
    /// The files that the command rewrote itself after it first read them, in its
    /// run of this decision, sorted by path, each with whether its content changed,
    /// as its record lists them ([`kizz_store::StepRecord::rewritten`]); empty for
    /// a step from the cache, and for a run that rewrote none or was not cached.
    pub rewritten: Vec<RewrittenInput>,
    /// Whether the command is marked interactive, `run(..., interactive=True)`, so
    /// that it has the terminal while it runs; `kizz run` handles signals for it as
    /// `kizz execute` does.
    pub interactive: bool,
    /// Whether the tracer denied a network call of the command in its run of this
    /// decision, so the step's status is `denied` and the run stored no record.
    pub denied: bool,
    /// The names that the command looked up through its intercepted DNS in its
    /// run of this decision, as its record keeps them, with the lookups past the
    /// cap; `None` for a step from the cache, and for a run that looked none up.
    /// Live output only: `--verbose` prints them under the step's line.
    pub lookups: Option<LookupsRecord>,
    /// The calls of the command that the tracer refused softly in its run of this
    /// decision; empty for a step from the cache. Live data: the step record
    /// keeps only the Unix sockets that its `sockets` policy refused.
    pub refusals: BTreeSet<SoftRefusal>,
    /// The reason that the step's `run(inline_shell_reason=...)` gave, or `None`;
    /// `--verbose` prints it under the step's line when the step runs.
    pub inline_shell_reason: Option<String>,
}

/// A file that a run rewrote itself after it first read it, with the access kinds
/// of the run to it, as the explanation of that run lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenInput {
    /// The file and whether its content changed.
    pub file: ChangedRead,
    /// The combined access kinds of the run to the path, as its record holds them.
    pub access: AccessBits,
}

/// The files of `rewritten`, a record's rewritten files, with the access kinds of
/// their observations in `observations`, sorted by path; a file that no
/// observation holds counts as read and written.
#[must_use]
pub fn rewritten_inputs(
    rewritten: &[ChangedRead],
    observations: &[Observation],
) -> Vec<RewrittenInput> {
    rewritten
        .iter()
        .map(|file| {
            RewrittenInput {
                file: file.clone(),
                access: access_of(&file.path, observations),
            }
        })
        .collect()
}

/// The access kinds of the observation of `path` in `observations`, sorted by
/// path, or read and write when none holds it.
fn access_of(
    path: &Path,
    observations: &[Observation],
) -> AccessBits {
    observations
        .binary_search_by(|observation| observation.path.as_path().cmp(path))
        .ok()
        .and_then(|index| observations.get(index))
        .map_or(
            AccessBits(AccessBits::READ | AccessBits::WRITE),
            |observation| observation.access,
        )
}

/// The loud warning for a step that re-ran in consecutive builds for the same
/// self-inflicted reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedWarning {
    /// The step's task, or `None` for steps run without a task identity.
    pub task: Option<TaskLabel>,
    /// The position of the step in the task's run, counting from zero.
    pub position: u32,
    /// The command: the argument vector joined with spaces.
    pub command: String,
    /// The self-inflicted inputs that made the step run in both builds, sorted.
    pub paths: Vec<PathBuf>,
}

/// The recorded state a cache check compared the file system with: the paths the
/// step wrote and also read, the files whose content its run changed itself after
/// it first read them, and when the state was taken.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Baseline {
    /// When kizz began recording the states, in nanoseconds since the Unix epoch.
    pub recorded_at_nanos: u64,
    /// The recorded paths that the step both wrote and read.
    pub writes_and_reads: BTreeSet<PathBuf>,
    /// The files that the run of the record rewrote itself after it first read
    /// them, with other content ([`kizz_store::StepRecord::rewritten`]), and that
    /// the check found no other change of: each a changed input that this command
    /// wrote, self-inflicted.
    pub rewritten: BTreeSet<PathBuf>,
}

impl Baseline {
    /// The baseline of the observations `observations`, recorded at
    /// `recorded_at_nanos`.
    #[must_use]
    pub fn new(
        observations: &[Observation],
        recorded_at_nanos: u64,
    ) -> Self {
        Self {
            recorded_at_nanos,
            writes_and_reads: observations
                .iter()
                .filter(|observation| {
                    observation.access.contains(AccessBits::WRITE)
                        && observation.access.contains(AccessBits::READ)
                })
                .map(|observation| observation.path.clone())
                .collect(),
            rewritten: BTreeSet::new(),
        }
    }

    /// This baseline with `rewritten` as its rewritten files.
    #[must_use]
    pub fn with_rewritten(
        mut self,
        rewritten: BTreeSet<PathBuf>,
    ) -> Self {
        self.rewritten = rewritten;
        self
    }
}

/// Add to `differences`, sorted by path, a change of content for each file of
/// `rewritten`, the rewritten files of a record, whose content changed and that
/// `differences` does not name yet, with its access kinds in `observations`; and
/// return the paths of the files added. Such a record is no cache hit: its run
/// changed what it read, so the step runs again to read the new content.
#[must_use]
pub fn rewrite_differences(
    rewritten: &[ChangedRead],
    observations: &[Observation],
    differences: &mut Vec<Difference>,
) -> BTreeSet<PathBuf> {
    let added: BTreeSet<PathBuf> = rewritten
        .iter()
        .filter(|file| file.content == Some(true))
        .filter(|file| {
            !differences
                .iter()
                .any(|difference| difference.path == file.path)
        })
        .map(|file| file.path.clone())
        .collect();
    for path in &added {
        differences.push(Difference {
            path: path.clone(),
            change: Change::Content,
            access: access_of(path, observations),
        });
    }
    differences.sort_by(|left, right| left.path.cmp(&right.path));
    added
}

/// What attributing the changed inputs of one step needs.
#[derive(Debug, Clone, Copy)]
pub struct InputContext<'a> {
    /// The step's task, if it has an identity.
    pub identity: Option<&'a TaskIdentity>,
    /// The position of the step in the task's run.
    pub position: u32,
    /// The step key.
    pub key: StepKey,
    /// The current build.
    pub build: BuildId,
    /// The recorded state the cache check compared the file system with.
    pub baseline: Option<&'a Baseline>,
}

/// The `stdin` of `spec` when it is bytes or a file, as an explanation names it,
/// or `None` for text and `/dev/null`.
fn stdin_source(spec: &StepSpecRecord) -> Option<StdinSource> {
    if let Some(path) = &spec.stdin_file {
        return Some(StdinSource::File { path: path.clone() });
    }
    spec.stdin_bytes.as_ref().map(|bytes| {
        StdinSource::Bytes {
            len: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        }
    })
}

/// The reasons that compare `old`, the specification the task used last time at
/// the same position, with `new`, in the order of the spec's list.
///
/// A changed program names its block and each changed, added, or removed module
/// when `old_task` is the task record of `old`'s program and `new_parts` holds the
/// parts of `new`'s program; otherwise it names no part.
#[must_use]
pub fn spec_reasons(
    old: &StepSpecRecord,
    new: &StepSpecRecord,
    old_task: Option<&TaskRecord>,
    new_parts: Option<&ProgramParts>,
) -> Vec<Reason> {
    let mut reasons = Vec::new();
    if old.program_hash != new.program_hash {
        reasons.push(program_reason(old, old_task, new_parts));
    }
    if old.argv != new.argv {
        reasons.push(Reason::ArgumentsChanged {
            old: old.argv.clone(),
            new: new.argv.clone(),
        });
    }
    let changes = env_changes(&old.env, &new.env);
    if !changes.is_empty() {
        reasons.push(Reason::EnvironmentChanged { changes });
    }
    if old.cwd != new.cwd {
        reasons.push(Reason::WorkingDirectoryChanged {
            old: old.cwd.clone(),
            new: new.cwd.clone(),
        });
    }
    if old.stdin != new.stdin
        || old.stdin_bytes != new.stdin_bytes
        || old.stdin_file != new.stdin_file
    {
        reasons.push(Reason::StdinChanged {
            old: old.stdin.clone(),
            new: new.stdin.clone(),
            old_source: stdin_source(old),
            new_source: stdin_source(new),
        });
    }
    if old.capture != new.capture {
        reasons.push(Reason::CaptureChanged {
            old: old.capture,
            new: new.capture,
        });
    }
    if old.ignore != new.ignore {
        reasons.push(Reason::IgnoreChanged {
            old: old.ignore.clone(),
            new: new.ignore.clone(),
        });
    }
    if old.track != new.track {
        reasons.push(Reason::TrackChanged {
            old: old.track.clone(),
            new: new.track.clone(),
        });
    }
    if old.timestamps != new.timestamps {
        reasons.push(Reason::TimestampsChanged {
            old: old.timestamps,
            new: new.timestamps,
        });
    }
    if old.untraced != new.untraced {
        reasons.push(Reason::TracingChanged {
            old: old.untraced,
            new: new.untraced,
        });
    }
    if old.machine != new.machine {
        reasons.push(Reason::MachineNamesChanged {
            old: old.machine.clone(),
            new: new.machine.clone(),
        });
    }
    reasons
}

/// The reason for a changed task program: which parts changed, when the parts of
/// both programs are known.
fn program_reason(
    old: &StepSpecRecord,
    old_task: Option<&TaskRecord>,
    new_parts: Option<&ProgramParts>,
) -> Reason {
    let unknown = Reason::ProgramChanged {
        block: false,
        modules: Vec::new(),
    };
    let (Some(old_task), Some(new_parts)) = (old_task, new_parts) else {
        return unknown;
    };
    if old_task.program_hash != old.program_hash.0 {
        return unknown;
    }
    let old_modules: BTreeMap<&ModuleName, &ModuleHash> = old_task
        .modules
        .iter()
        .map(|module| (&module.module, module))
        .collect();
    let new_modules: BTreeMap<&ModuleName, &ModuleHash> = new_parts
        .modules
        .iter()
        .map(|module| (&module.module, module))
        .collect();
    let names: BTreeSet<&ModuleName> = old_modules
        .keys()
        .chain(new_modules.keys())
        .copied()
        .collect();
    let modules = names
        .into_iter()
        .filter_map(|name| {
            let old = old_modules.get(name);
            let new = new_modules.get(name);
            let kind = match (old, new) {
                (Some(old), Some(new)) if old.hash == new.hash => return None,
                (Some(_), Some(_)) => ModuleChangeKind::Changed,
                (None, _) => ModuleChangeKind::Added,
                (Some(_), None) => ModuleChangeKind::Removed,
            };
            Some(ModuleChange {
                module: name.clone(),
                kind,
                old_revision: old.and_then(|module| module.revision.clone()),
                new_revision: new.and_then(|module| module.revision.clone()),
            })
        })
        .collect();
    Reason::ProgramChanged {
        block: old_task.block.0 != new_parts.block,
        modules,
    }
}

/// Every variable added, removed, or changed between `old` and `new`, sorted by
/// name.
fn env_changes(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
) -> Vec<EnvChange> {
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let (old, new) = (old.get(name), new.get(name));
            (old != new).then(|| {
                EnvChange {
                    name: name.clone(),
                    old: old.cloned(),
                    new: new.cloned(),
                }
            })
        })
        .collect()
}

/// Every changed input of `differences`, with who last wrote it and whether the
/// change is self-inflicted.
///
/// # Errors
///
/// A [`StoreError`] when a record cannot be read.
pub fn changed_inputs(
    txn: &Txn<'_>,
    context: &InputContext<'_>,
    differences: &[Difference],
) -> Result<Vec<ChangedInput>, StoreError> {
    differences
        .iter()
        .map(|difference| {
            let entry = txn.get::<LastWriter>(&PathKey(difference.path.clone()))?;
            // A file that the record's own run rewrote with other content: this
            // command wrote it, after it read it, whatever the last-writer record
            // says about the time of that write.
            let rewritten = context
                .baseline
                .is_some_and(|baseline| baseline.rewritten.contains(&difference.path));
            let writer = if rewritten {
                Writer::ThisCommand
            } else {
                attribute(txn, context, entry.as_ref())?
            };
            // The change is this command's own doing only when kizz attributes the
            // write to this command; a path it read and wrote before can still be
            // changed outside kizz or by another task.
            let writes_and_reads = writer == Writer::ThisCommand
                && context
                    .baseline
                    .is_some_and(|baseline| baseline.writes_and_reads.contains(&difference.path));
            let self_inflicted = if writes_and_reads || rewritten {
                Some(SelfInflicted::WritesAndReads)
            } else if let (Writer::ThisBuild { task, position }, Some(entry)) = (&writer, &entry)
                && writes_every_build(txn, entry, context.build)?
            {
                Some(SelfInflicted::WrittenEveryBuild {
                    task: task.clone(),
                    position: *position,
                })
            } else {
                None
            };
            Ok(ChangedInput {
                path: difference.path.clone(),
                change: difference.change.clone(),
                writer,
                self_inflicted,
                access: Some(difference.access),
            })
        })
        .collect()
}

/// Who last wrote a changed input whose last-writer record is `entry`.
fn attribute(
    txn: &Txn<'_>,
    context: &InputContext<'_>,
    entry: Option<&LastWriter>,
) -> Result<Writer, StoreError> {
    let Some(entry) = entry else {
        return Ok(Writer::Outside);
    };
    let baseline_at = context
        .baseline
        .map_or(0, |baseline| baseline.recorded_at_nanos);
    if entry.written_at_nanos <= baseline_at {
        // The recorded state already includes that write, so whatever changed the
        // path since did so outside kizz.
        return Ok(Writer::Outside);
    }
    let this_build = entry.build == context.build;
    let WrittenBy::Step { step, position } = entry.by else {
        let task = label_of(txn, context.identity, &entry.task)?;
        return Ok(if this_build {
            Writer::ProgramThisBuild { task }
        } else {
            Writer::ProgramEarlierBuild { task }
        });
    };
    let same_position = context
        .identity
        .is_some_and(|identity| identity.id == entry.task && position == context.position);
    if step == context.key || same_position {
        return Ok(Writer::ThisCommand);
    }
    let task = label_of(txn, context.identity, &entry.task)?;
    Ok(if this_build {
        Writer::ThisBuild { task, position }
    } else {
        Writer::EarlierBuild { task, position }
    })
}

/// The label of the task `task`: from `identity` when it is that task, otherwise
/// from its task record, and otherwise with an unknown line.
fn label_of(
    txn: &Txn<'_>,
    identity: Option<&TaskIdentity>,
    task: &TaskId,
) -> Result<TaskLabel, StoreError> {
    if let Some(identity) = identity.filter(|identity| identity.id == *task) {
        return Ok(identity.label());
    }
    Ok(match txn.get::<TaskRecord>(task)? {
        Some(record) => {
            TaskLabel {
                task: task.clone(),
                line: record.line,
                heading: record.heading,
            }
        },
        None => {
            TaskLabel {
                task: task.clone(),
                line: 0,
                heading: None,
            }
        },
    })
}

/// Whether the step that `entry` names, which wrote its path in `build`, runs on
/// every build: in this build it ran because it is marked `always`, because its task
/// is marked `cache=never`, or for a self-inflicted reason. A task program is not a
/// step, so this is never so for one.
fn writes_every_build(
    txn: &Txn<'_>,
    entry: &LastWriter,
    build: BuildId,
) -> Result<bool, StoreError> {
    let WrittenBy::Step { step, position } = entry.by else {
        return Ok(false);
    };
    let position_record = txn.get::<StepPosition>(&PositionKey {
        task: entry.task.clone(),
        position,
    })?;
    Ok(position_record.is_some_and(|record| {
        record.build == build
            && record.step == step
            && matches!(&record.verdict, Verdict::Ran(explanation) if explanation.runs_every_build())
    }))
}

/// The self-inflicted inputs that made the step at a position run in its task's
/// previous build, sorted, given `previous`, the step-position record before this
/// build's decision.
///
/// Within one build the record keeps what it carried; in a new build it carries
/// the self-inflicted inputs of the run it records, and nothing when the step was
/// cached.
#[must_use]
pub fn carried_from(
    previous: Option<&StepPosition>,
    build: BuildId,
) -> Vec<PathBuf> {
    match previous {
        Some(previous) if previous.build == build => previous.carried.clone(),
        Some(StepPosition {
            verdict: Verdict::Ran(explanation),
            ..
        }) => explanation.self_inflicted(),
        Some(_) | None => Vec::new(),
    }
}

/// The fetches of a task's runs in one build: `earlier`, those of its earlier
/// passes, combined with `latest`, those of its latest run, in the order of
/// `latest`.
///
/// The `n`th fetch of a URL and kind in `latest` is the `n`th of the same URL and
/// kind in `earlier`. When there is one, the rule is stated by what the latest
/// run did, not by its decision's name:
///
/// * A latest run that asked upstream (`changed`, `unchanged`, `reused_after_failure`)
///   replaces the earlier pass: its decision, new revision and staleness are the combined
///   fetch's.
/// * A latest run that made no upstream call and no download (`reused`, `fresh`,
///   `immutable` and `at_commit` served from what the store holds, and `offline`) keeps
///   the earlier pass's decision, revisions and staleness, so a check or download made
///   earlier in the build is never hidden by a later pass that only served its result.
///
/// Either way the combined fetch keeps the revision that the store held before
/// the build, and adds the files that both runs wrote, removed and adopted. The
/// counts cannot count one file twice: a fetch writes a file only when its
/// content differs, so a file written in the first pass and found identical in
/// the second counts once. A fetch that the latest run did not make is left out,
/// as in its task's last run.
#[must_use]
pub fn combine_fetches(
    earlier: &[FetchExplanation],
    latest: Vec<FetchExplanation>,
) -> Vec<FetchExplanation> {
    let mut seen: BTreeMap<(String, &'static str), usize> = BTreeMap::new();
    latest
        .into_iter()
        .map(|fetch| {
            let occurrence = seen
                .entry((fetch.url.clone(), fetch.kind.name()))
                .or_default();
            let nth = *occurrence;
            *occurrence = nth.saturating_add(1);
            let Some(before) = earlier
                .iter()
                .filter(|before| before.url == fetch.url && before.kind == fetch.kind)
                .nth(nth)
            else {
                return fetch;
            };
            let written = before.written.saturating_add(fetch.written);
            let removed = before.removed.saturating_add(fetch.removed);
            let adopted = before.adopted.saturating_add(fetch.adopted);
            if fetch.decision.asked_upstream() {
                FetchExplanation {
                    old_revision: before.old_revision.clone(),
                    written,
                    removed,
                    adopted,
                    ..fetch
                }
            } else {
                FetchExplanation {
                    written,
                    removed,
                    adopted,
                    ..before.clone()
                }
            }
        })
        .collect()
}

/// Unit tests for the comparison of specifications and the carried inputs.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use kizz_store::{Capture, Change, Explanation};

    use super::*;

    /// A specification.
    fn spec() -> StepSpecRecord {
        StepSpecRecord {
            program_hash: ContentHash([1; 32]),
            cwd: PathBuf::from("/w"),
            argv: vec!["cc".to_owned(), "-O2".to_owned()],
            env: [
                ("KEEP".to_owned(), "1".to_owned()),
                ("GONE".to_owned(), "2".to_owned()),
                ("EDIT".to_owned(), "3".to_owned()),
            ]
            .into(),
            stdin: None,
            capture: Capture::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            ignore: Vec::new(),
            track: Vec::new(),
            timestamps: false,
            machine: Vec::new(),
            expect: None,
            occurrence: 0,
            stdin_bytes: None,
            stdin_file: None,
            inline_shell_reason: None,
        }
    }

    /// A task record of the program of [`spec`], with module `a` and `b`.
    fn old_task() -> TaskRecord {
        TaskRecord {
            program_hash: [1; 32],
            succeeded: true,
            build: BuildId::from_millis(1),
            steps: 1,
            line: 1,
            heading: None,
            targets: Vec::new(),
            block: ContentHash([7; 32]),
            modules: vec![
                local("/w/a.star", 2),
                local("/w/b.star", 3),
                remote("https://h/r.star", 6, "\"1\""),
            ],
            fetches: Vec::new(),
            name: Some("old".to_owned()),
        }
    }

    /// The hash of the local module `path` whose source hashes to `byte` repeated.
    fn local(
        path: &str,
        byte: u8,
    ) -> ModuleHash {
        ModuleHash {
            module: ModuleName::local(path),
            hash: ContentHash([byte; 32]),
            revision: None,
        }
    }

    /// The hash of the remote module `url` at `revision` whose source hashes to
    /// `byte` repeated.
    fn remote(
        url: &str,
        byte: u8,
        revision: &str,
    ) -> ModuleHash {
        ModuleHash {
            module: ModuleName::remote(url),
            hash: ContentHash([byte; 32]),
            revision: Some(revision.to_owned()),
        }
    }

    #[test]
    fn identical_specifications_have_no_reasons() {
        assert_eq!(
            spec_reasons(&spec(), &spec(), None, None),
            Vec::<Reason>::new()
        );
        let mut repeated = spec();
        repeated.occurrence = 1;
        repeated.stream = true;
        repeated.always = true;
        repeated.expect = Some(vec![0]);
        assert_eq!(
            spec_reasons(&spec(), &repeated, None, None),
            Vec::<Reason>::new()
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one expected reason for each value of a specification, in order"
    )]
    fn every_changed_value_gives_its_reason_in_order() {
        let mut new = spec();
        new.program_hash = ContentHash([9; 32]);
        new.argv = vec!["cc".to_owned(), "-O0".to_owned()];
        new.env.remove("GONE");
        new.env.insert("EDIT".to_owned(), "4".to_owned());
        new.env.insert("ADDED".to_owned(), "5".to_owned());
        new.cwd = PathBuf::from("/x");
        new.stdin = Some("in".to_owned());
        new.capture = Capture::Merged;
        new.ignore = vec!["*.o".to_owned()];
        new.track = vec!["/proc/cpuinfo".to_owned()];
        new.timestamps = true;
        new.machine = vec!["kernel".to_owned()];
        let parts = ProgramParts {
            block: [7; 32],
            modules: vec![
                local("/w/a.star", 2),
                local("/w/b.star", 4),
                local("/w/c.star", 5),
                remote("https://h/r.star", 8, "\"2\""),
            ],
        };
        let reasons = spec_reasons(&spec(), &new, Some(&old_task()), Some(&parts));
        assert_eq!(reasons, vec![
            Reason::ProgramChanged {
                block: false,
                modules: vec![
                    ModuleChange {
                        module: ModuleName::local("/w/b.star"),
                        kind: ModuleChangeKind::Changed,
                        old_revision: None,
                        new_revision: None,
                    },
                    ModuleChange {
                        module: ModuleName::local("/w/c.star"),
                        kind: ModuleChangeKind::Added,
                        old_revision: None,
                        new_revision: None,
                    },
                    ModuleChange {
                        module: ModuleName::remote("https://h/r.star"),
                        kind: ModuleChangeKind::Changed,
                        old_revision: Some("\"1\"".to_owned()),
                        new_revision: Some("\"2\"".to_owned()),
                    },
                ],
            },
            Reason::ArgumentsChanged {
                old: spec().argv,
                new: new.argv.clone(),
            },
            Reason::EnvironmentChanged {
                changes: vec![
                    EnvChange {
                        name: "ADDED".to_owned(),
                        old: None,
                        new: Some("5".to_owned()),
                    },
                    EnvChange {
                        name: "EDIT".to_owned(),
                        old: Some("3".to_owned()),
                        new: Some("4".to_owned()),
                    },
                    EnvChange {
                        name: "GONE".to_owned(),
                        old: Some("2".to_owned()),
                        new: None,
                    },
                ],
            },
            Reason::WorkingDirectoryChanged {
                old: PathBuf::from("/w"),
                new: PathBuf::from("/x"),
            },
            Reason::StdinChanged {
                old: None,
                new: Some("in".to_owned()),
                old_source: None,
                new_source: None,
            },
            Reason::CaptureChanged {
                old: Capture::Split,
                new: Capture::Merged,
            },
            Reason::IgnoreChanged {
                old: Vec::new(),
                new: vec!["*.o".to_owned()],
            },
            Reason::TrackChanged {
                old: Vec::new(),
                new: vec!["/proc/cpuinfo".to_owned()],
            },
            Reason::TimestampsChanged {
                old: false,
                new: true,
            },
            Reason::MachineNamesChanged {
                old: Vec::new(),
                new: vec!["kernel".to_owned()],
            },
        ]);
    }

    /// A change of the `stdin` kind is a `stdin` change that names each side: text
    /// to a file names the file's path, and bytes name their length; the same file
    /// or the same bytes are no change.
    #[test]
    fn a_changed_stdin_kind_names_its_sources() {
        let mut text = spec();
        text.stdin = Some("in".to_owned());
        let mut file = spec();
        file.stdin_file = Some(PathBuf::from("/w/in.txt"));
        assert_eq!(spec_reasons(&text, &file, None, None), vec![
            Reason::StdinChanged {
                old: Some("in".to_owned()),
                new: None,
                old_source: None,
                new_source: Some(StdinSource::File {
                    path: PathBuf::from("/w/in.txt"),
                }),
            }
        ]);
        let mut bytes = spec();
        bytes.stdin_bytes = Some(vec![0xFF, 0]);
        assert_eq!(spec_reasons(&file, &bytes, None, None), vec![
            Reason::StdinChanged {
                old: None,
                new: None,
                old_source: Some(StdinSource::File {
                    path: PathBuf::from("/w/in.txt"),
                }),
                new_source: Some(StdinSource::Bytes { len: 2 }),
            }
        ]);
        assert_eq!(spec_reasons(&file, &file, None, None), Vec::<Reason>::new());
        assert_eq!(
            spec_reasons(&bytes, &bytes, None, None),
            Vec::<Reason>::new()
        );
    }

    #[test]
    fn a_changed_program_names_its_parts_only_when_they_are_known() {
        let mut new = spec();
        new.program_hash = ContentHash([9; 32]);
        let parts = ProgramParts {
            block: [8; 32],
            modules: vec![
                local("/w/a.star", 2),
                remote("https://h/r.star", 6, "\"1\""),
            ],
        };
        assert_eq!(
            spec_reasons(&spec(), &new, Some(&old_task()), Some(&parts)),
            vec![Reason::ProgramChanged {
                block: true,
                modules: vec![ModuleChange {
                    module: ModuleName::local("/w/b.star"),
                    kind: ModuleChangeKind::Removed,
                    old_revision: None,
                    new_revision: None,
                }],
            }]
        );
        let unknown = vec![Reason::ProgramChanged {
            block: false,
            modules: Vec::new(),
        }];
        assert_eq!(spec_reasons(&spec(), &new, None, Some(&parts)), unknown);
        let mut other = old_task();
        other.program_hash = [5; 32];
        assert_eq!(
            spec_reasons(&spec(), &new, Some(&other), Some(&parts)),
            unknown
        );
    }

    #[test]
    fn positions_carry_the_self_inflicted_inputs_of_the_previous_build() {
        let input = ChangedInput {
            path: PathBuf::from("/w/cache"),
            change: Change::Content,
            writer: Writer::Outside,
            self_inflicted: Some(SelfInflicted::WritesAndReads),
            access: Some(AccessBits(AccessBits::READ | AccessBits::WRITE)),
        };
        let ran = StepPosition {
            step: StepKey([1; 32]),
            build: BuildId::from_millis(1),
            verdict: Verdict::Ran(Explanation {
                reasons: vec![Reason::InputsChanged {
                    inputs: vec![input],
                }],
                repeated: Vec::new(),
            }),
            carried: vec![PathBuf::from("/w/older")],
        };
        assert_eq!(carried_from(Some(&ran), BuildId::from_millis(2)), [
            PathBuf::from("/w/cache")
        ]);
        assert_eq!(carried_from(Some(&ran), BuildId::from_millis(1)), [
            PathBuf::from("/w/older")
        ]);
        let cached = StepPosition {
            verdict: Verdict::Cached,
            ..ran
        };
        assert_eq!(
            carried_from(Some(&cached), BuildId::from_millis(2)),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            carried_from(None, BuildId::from_millis(2)),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn a_baseline_keeps_the_paths_written_and_read() {
        let observation = |path: &str, access| {
            Observation {
                path: PathBuf::from(path),
                access: AccessBits(access),
                tracked: false,
                state: kizz_store::PathState::Absent,
                attributes: None,
            }
        };
        let baseline = Baseline::new(
            &[
                observation("/both", AccessBits::READ | AccessBits::WRITE),
                observation("/written", AccessBits::WRITE),
                observation("/read", AccessBits::READ),
            ],
            5,
        );
        assert_eq!(baseline.recorded_at_nanos, 5);
        assert_eq!(
            baseline.writes_and_reads,
            [PathBuf::from("/both")].into_iter().collect()
        );
    }
}
