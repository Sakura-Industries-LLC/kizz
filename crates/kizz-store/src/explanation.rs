// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The contents of explanations: why a step ran, or that it was cached, as a build
//! decided it ("Explaining decisions").
//!
//! The step-position records hold a [`Verdict`] for each step of a task's most
//! recent run, so `kizz why` can print the reasons stored by the most recent build.
//! A [`Reason`] is one of the kinds the spec lists:
//!
//! * never run: there is no record for this step;
//! * the task program changed: its block, or a named loaded module;
//! * the arguments changed: old and new, word by word;
//! * the environment changed: the variables added, removed, or changed, with their
//!   values, which only `--verbose` shows;
//! * the working directory, `stdin`, capture mode, ignore patterns, `track` patterns,
//!   `timestamps`, or `machine` changed;
//! * inputs changed: every changed path, what changed about it, and who last wrote it;
//! * the machine state that the step names changed: each changed value, old and new;
//! * the command is marked `always`;
//! * its task is marked `cache=never`;
//! * `kizz run --no-cache` was given;
//! * the previous run could not be cached, and why.
//!
//! Every type here is encoded by the rules of "Step keys": definite lengths, fields
//! in a fixed order, and paths as byte strings.

use std::path::PathBuf;

use minicbor::{Decode, Encode};

use crate::{
    machine::MachineChange,
    records::{ModuleName, TaskId},
    stamp::Stamp,
    step::{AccessBits, Capture, Change, NotCachedReason, path_bytes, path_list},
};

/// The identity of one build: a stamp, a `UUIDv7`, taken when the build started,
/// from the process's generator, so it is larger than every earlier build of the
/// same process, and two processes that build at once, each on its own clone, never
/// share one. Later builds have larger identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
#[cbor(transparent)]
pub struct BuildId(#[n(0)] pub Stamp);

impl BuildId {
    /// The build identity of the smallest stamp of the Unix millisecond `millis`, as
    /// [`Stamp::from_millis`] makes it.
    #[must_use]
    pub fn from_millis(millis: u64) -> Self {
        Self(Stamp::from_millis(millis))
    }
}

/// A task as explanations name it: its identity, the line of its block, and its
/// heading.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct TaskLabel {
    /// The task.
    #[n(0)]
    pub task: TaskId,
    /// The line of the block's opening fence, counting from 1, or 0 when unknown.
    #[n(1)]
    pub line: u32,
    /// The nearest heading above the block, if there is one.
    #[n(2)]
    pub heading: Option<String>,
}

/// Who last wrote a changed input.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum Writer {
    /// This command, on its previous run: the step at the same position of the same
    /// task, or a step with the same key.
    #[n(0)]
    ThisCommand,
    /// Another step that ran earlier in this build.
    #[n(1)]
    ThisBuild {
        /// The task of the step.
        #[n(0)]
        task: TaskLabel,
        /// The position of the step in its task's run, counting from zero.
        #[n(1)]
        position: u32,
    },
    /// A step of an earlier build.
    #[n(2)]
    EarlierBuild {
        /// The task of the step.
        #[n(0)]
        task: TaskLabel,
        /// The position of the step in its task's run, counting from zero.
        #[n(1)]
        position: u32,
    },
    /// Something outside kizz: no step or task program recorded a write to the path
    /// after the recorded state was taken.
    #[n(3)]
    Outside,
    /// The program of a task, through `fs.write` or `fs.write_json`, in this build.
    #[n(4)]
    ProgramThisBuild {
        /// The task.
        #[n(0)]
        task: TaskLabel,
    },
    /// The program of a task, through `fs.write` or `fs.write_json`, in an earlier
    /// build.
    #[n(5)]
    ProgramEarlierBuild {
        /// The task.
        #[n(0)]
        task: TaskLabel,
    },
}

/// Why a changed input is a self-inflicted reason to run: kizz's own build changes
/// it on every build.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum SelfInflicted {
    /// This command writes the file and also reads it.
    #[n(0)]
    WritesAndReads,
    /// Another step that runs on every build, because it is marked `always`, its
    /// task is marked `cache=never`, or it re-runs for a self-inflicted reason
    /// itself, wrote the file in this build.
    #[n(1)]
    WrittenEveryBuild {
        /// The task of the writing step.
        #[n(0)]
        task: TaskLabel,
        /// The position of the writing step in its task's run, counting from zero.
        #[n(1)]
        position: u32,
    },
}

/// One changed input: the path, how the command used it, what changed about it,
/// and who last wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct ChangedInput {
    /// The absolute path.
    #[cbor(n(0), with = "path_bytes")]
    pub path: PathBuf,
    /// What changed about it.
    #[n(1)]
    pub change: Change,
    /// Who last wrote it.
    #[n(2)]
    pub writer: Writer,
    /// Whether the change is self-inflicted, and how.
    #[n(3)]
    pub self_inflicted: Option<SelfInflicted>,
    /// The combined kinds of access the step made to the path, as its record
    /// holds them: `Some` for every explanation this kizz makes, and `None` where
    /// they are not known, which renders as the kind `unknown`.
    #[n(4)]
    pub access: Option<AccessBits>,
}

/// How a loaded module changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum ModuleChangeKind {
    /// Its source changed.
    #[n(0)]
    Changed,
    /// The program loads it now and did not before.
    #[n(1)]
    Added,
    /// The program loaded it before and does not now.
    #[n(2)]
    Removed,
}

/// One loaded module that changed.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct ModuleChange {
    /// The module: its absolute path, or its canonical URL.
    #[n(0)]
    pub module: ModuleName,
    /// How it changed.
    #[n(1)]
    pub kind: ModuleChangeKind,
    /// For a remote module, the revision that the previous program loaded, when it
    /// had one.
    #[n(2)]
    pub old_revision: Option<String>,
    /// For a remote module, the revision that this program loads, when it has one.
    #[n(3)]
    pub new_revision: Option<String>,
}

/// One environment variable that was added, removed, or changed.
///
/// The values are kept so `--verbose` can show them; without it, output shows only
/// the name, because values can be secrets.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct EnvChange {
    /// The variable's name.
    #[n(0)]
    pub name: String,
    /// The old value, or `None` when the variable was added.
    #[n(1)]
    pub old: Option<String>,
    /// The new value, or `None` when the variable was removed.
    #[n(2)]
    pub new: Option<String>,
}

/// A `stdin` that is neither text nor `/dev/null`, as an explanation names it.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum StdinSource {
    /// Bytes, named by their length.
    #[n(0)]
    Bytes {
        /// How many bytes.
        #[n(0)]
        len: u64,
    },
    /// A file, named by its absolute path.
    #[n(1)]
    File {
        /// The absolute path.
        #[cbor(n(0), with = "path_bytes")]
        path: PathBuf,
    },
}

/// One reason a step ran.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum Reason {
    /// There is no record for this step, and no earlier specification at its
    /// position explains why.
    #[n(0)]
    NeverRun,
    /// The task program changed.
    #[n(1)]
    ProgramChanged {
        /// Whether the block changed.
        #[n(0)]
        block: bool,
        /// Every loaded module that changed, was added, or was removed, sorted by
        /// path. With neither a block nor a module, which part changed is unknown.
        #[n(1)]
        modules: Vec<ModuleChange>,
    },
    /// The arguments changed.
    #[n(2)]
    ArgumentsChanged {
        /// The old argument vector.
        #[n(0)]
        old: Vec<String>,
        /// The new argument vector.
        #[n(1)]
        new: Vec<String>,
    },
    /// The environment changed.
    #[n(3)]
    EnvironmentChanged {
        /// Every variable added, removed, or changed, sorted by name.
        #[n(0)]
        changes: Vec<EnvChange>,
    },
    /// The working directory changed.
    #[n(4)]
    WorkingDirectoryChanged {
        /// The old working directory.
        #[cbor(n(0), with = "path_bytes")]
        old: PathBuf,
        /// The new working directory.
        #[cbor(n(1), with = "path_bytes")]
        new: PathBuf,
    },
    /// The `stdin` changed: its text, or its kind, the length of its bytes or the
    /// path of its file.
    #[n(5)]
    StdinChanged {
        /// The old text, or `None` for `/dev/null`, bytes or a file.
        #[n(0)]
        old: Option<String>,
        /// The new text, or `None` for `/dev/null`, bytes or a file.
        #[n(1)]
        new: Option<String>,
        /// The old bytes or file, or `None` for text, `/dev/null`, and in an
        /// explanation written before the field existed.
        #[n(2)]
        old_source: Option<StdinSource>,
        /// The new bytes or file, or `None` for text, `/dev/null`, and in an
        /// explanation written before the field existed.
        #[n(3)]
        new_source: Option<StdinSource>,
    },
    /// The capture mode changed.
    #[n(6)]
    CaptureChanged {
        /// The old mode.
        #[n(0)]
        old: Capture,
        /// The new mode.
        #[n(1)]
        new: Capture,
    },
    /// The ignore patterns changed.
    #[n(7)]
    IgnoreChanged {
        /// The old patterns.
        #[n(0)]
        old: Vec<String>,
        /// The new patterns.
        #[n(1)]
        new: Vec<String>,
    },
    /// The `track` patterns changed.
    #[n(8)]
    TrackChanged {
        /// The old patterns.
        #[n(0)]
        old: Vec<String>,
        /// The new patterns.
        #[n(1)]
        new: Vec<String>,
    },
    /// The `timestamps` option changed.
    #[n(12)]
    TimestampsChanged {
        /// The old value.
        #[n(0)]
        old: bool,
        /// The new value.
        #[n(1)]
        new: bool,
    },
    /// The `machine` names changed.
    #[n(13)]
    MachineNamesChanged {
        /// The old names.
        #[n(0)]
        old: Vec<String>,
        /// The new names.
        #[n(1)]
        new: Vec<String>,
    },
    /// Recorded inputs changed.
    #[n(9)]
    InputsChanged {
        /// Every changed input, sorted by path.
        #[n(0)]
        inputs: Vec<ChangedInput>,
    },
    /// Values of the machine state that the step names changed.
    #[n(14)]
    MachineChanged {
        /// Each changed value, old and new, in the order of the step's names.
        #[n(0)]
        changes: Vec<MachineChange>,
    },
    /// The command is marked `always`.
    #[n(10)]
    Always,
    /// The previous run could not be cached.
    #[n(11)]
    NotCached {
        /// Why it could not be cached.
        #[n(0)]
        why: NotCachedReason,
        /// Every input that changed since that run, sorted by path.
        #[n(1)]
        inputs: Vec<ChangedInput>,
    },
    /// The command's task is marked `cache=never`, so the command runs as if it were
    /// marked `always`.
    #[n(15)]
    TaskCacheNever,
    /// `kizz run --no-cache` was given, so the command ran although its record may
    /// have been a cache hit. Unlike [`Reason::Always`] and
    /// [`Reason::TaskCacheNever`], it does not make the step one that runs on every
    /// build.
    #[n(16)]
    RunNoCache,
    /// Dependency tracing is disabled; the command runs once per build.
    #[n(17)]
    Untraced,
    /// The dependency tracing mode changed.
    #[n(18)]
    TracingChanged {
        /// The previous value of the untraced option.
        #[n(0)]
        old: bool,
        /// The current value of the untraced option.
        #[n(1)]
        new: bool,
    },
    /// The command belongs to an interactive task: it is untraced, so it runs every
    /// time it is reached and is never reused.
    #[n(19)]
    Interactive,
}

impl Reason {
    /// The changed inputs of this reason, if it has any.
    #[must_use]
    pub fn inputs(&self) -> &[ChangedInput] {
        match self {
            Self::InputsChanged { inputs } | Self::NotCached { inputs, .. } => inputs,
            _ => &[],
        }
    }
}

/// Why a step ran.
#[derive(Debug, Clone, PartialEq, Eq, Default, Encode, Decode)]
pub struct Explanation {
    /// Every reason, in the order of the spec's list.
    #[n(0)]
    pub reasons: Vec<Reason>,
    /// The self-inflicted inputs that also made the step run in its task's previous
    /// build, sorted: the step re-runs in consecutive builds for the same
    /// self-inflicted reason, which deserves a loud warning.
    #[cbor(n(1), with = "path_list")]
    pub repeated: Vec<PathBuf>,
}

impl Explanation {
    /// The paths of every self-inflicted changed input, sorted and without
    /// duplicates.
    #[must_use]
    pub fn self_inflicted(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .reasons
            .iter()
            .flat_map(Reason::inputs)
            .filter(|input| input.self_inflicted.is_some())
            .map(|input| input.path.clone())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    /// Whether the step runs on every build: it is marked `always`, its task is
    /// marked `cache=never`, it is untraced or interactive, or one of its changed
    /// inputs is self-inflicted.
    #[must_use]
    pub fn runs_every_build(&self) -> bool {
        self.reasons.iter().any(|reason| {
            matches!(
                reason,
                Reason::Always | Reason::TaskCacheNever | Reason::Untraced | Reason::Interactive
            ) || reason
                .inputs()
                .iter()
                .any(|input| input.self_inflicted.is_some())
        })
    }
}

/// What a build decided about one step.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum Verdict {
    /// The step ran, for these reasons.
    #[n(0)]
    Ran(#[n(0)] Explanation),
    /// The step was cached: every recorded input was unchanged, or its result in
    /// this build was returned again.
    #[n(1)]
    Cached,
    /// The step's inputs were unchanged and kizz restored `count` missing or modified
    /// pure outputs from the output cache instead of running the command.
    #[n(2)]
    Restored {
        /// Number of output entries restored on disk.
        #[n(0)]
        count: u64,
    },
}

/// Unit tests for the encoding of explanations.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use super::*;

    /// A task label.
    fn label() -> TaskLabel {
        TaskLabel {
            task: TaskId {
                file: PathBuf::from("/w/kizz.md"),
                index: 1,
            },
            line: 3,
            heading: Some("Build".to_owned()),
        }
    }

    /// A removed local module and a changed remote one, with its revisions.
    fn module_changes() -> Vec<ModuleChange> {
        vec![
            ModuleChange {
                module: ModuleName::local("/w/lib.star"),
                kind: ModuleChangeKind::Removed,
                old_revision: None,
                new_revision: None,
            },
            ModuleChange {
                module: ModuleName::remote("https://h/lib.star"),
                kind: ModuleChangeKind::Changed,
                old_revision: Some("\"v1\"".to_owned()),
                new_revision: Some("\"v2\"".to_owned()),
            },
        ]
    }

    /// Changed inputs of a path that was only checked, with the values of its
    /// metadata change, and of paths whose type changed, one with access kinds that
    /// are not known and one with no kind.
    fn probed_and_retyped_inputs() -> Vec<ChangedInput> {
        let meta = |inode| {
            crate::step::FileMeta {
                size: 14,
                mtime_nanos: 1,
                ctime_nanos: 2,
                inode,
                device: 3,
                mode: 0o100_644,
                owner: crate::step::Owner { uid: 1, gid: 2 },
            }
        };
        vec![
            ChangedInput {
                path: PathBuf::from("/run/.containerenv"),
                change: Change::Metadata {
                    old: meta(1234),
                    new: meta(5678),
                },
                writer: Writer::Outside,
                self_inflicted: None,
                access: Some(AccessBits(AccessBits::PROBE)),
            },
            ChangedInput {
                path: PathBuf::from("/w/d"),
                change: Change::Type {
                    old: Some(crate::step::PathType::File),
                    new: Some(crate::step::PathType::Directory),
                },
                writer: Writer::Outside,
                self_inflicted: None,
                access: None,
            },
            ChangedInput {
                path: PathBuf::from("/w/e"),
                change: Change::Type {
                    old: None,
                    new: None,
                },
                writer: Writer::Outside,
                self_inflicted: None,
                access: Some(AccessBits(0)),
            },
        ]
    }

    /// One reason of each kind.
    fn reasons() -> Vec<Reason> {
        let input = |writer, self_inflicted| {
            ChangedInput {
                path: PathBuf::from("/w/in\u{e9}"),
                change: Change::Content,
                writer,
                self_inflicted,
                access: Some(AccessBits(AccessBits::READ | AccessBits::WRITE)),
            }
        };
        let mut inputs = vec![
            input(Writer::ThisCommand, Some(SelfInflicted::WritesAndReads)),
            input(
                Writer::ThisBuild {
                    task: label(),
                    position: 2,
                },
                Some(SelfInflicted::WrittenEveryBuild {
                    task: label(),
                    position: 2,
                }),
            ),
            input(
                Writer::EarlierBuild {
                    task: label(),
                    position: 0,
                },
                None,
            ),
            input(Writer::Outside, None),
        ];
        inputs.extend(probed_and_retyped_inputs());
        inputs.push(input(Writer::ProgramThisBuild { task: label() }, None));
        inputs.push(input(Writer::ProgramEarlierBuild { task: label() }, None));
        vec![
            Reason::NeverRun,
            Reason::ProgramChanged {
                block: true,
                modules: module_changes(),
            },
            Reason::ArgumentsChanged {
                old: vec!["a".to_owned()],
                new: vec!["b".to_owned()],
            },
            Reason::EnvironmentChanged {
                changes: vec![EnvChange {
                    name: "A".to_owned(),
                    old: None,
                    new: Some("1".to_owned()),
                }],
            },
            Reason::WorkingDirectoryChanged {
                old: PathBuf::from("/a"),
                new: PathBuf::from("/b"),
            },
            Reason::StdinChanged {
                old: None,
                new: Some("x".to_owned()),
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
                old: vec!["/proc/x".to_owned()],
                new: Vec::new(),
            },
            Reason::TimestampsChanged {
                old: false,
                new: true,
            },
            Reason::MachineNamesChanged {
                old: Vec::new(),
                new: vec!["kernel".to_owned()],
            },
            Reason::InputsChanged { inputs },
            Reason::MachineChanged {
                changes: vec![MachineChange {
                    value: "kernel release".to_owned(),
                    old: "6.12.0".to_owned(),
                    new: "6.13.0".to_owned(),
                }],
            },
            Reason::Always,
            Reason::TaskCacheNever,
            Reason::RunNoCache,
            Reason::Interactive,
            Reason::NotCached {
                why: NotCachedReason::Signaled { signal: 9 },
                inputs: Vec::new(),
            },
        ]
    }

    #[test]
    fn verdicts_round_trip_with_stable_bytes() {
        let verdicts = [
            Verdict::Cached,
            Verdict::Restored { count: 3 },
            Verdict::Ran(Explanation {
                reasons: reasons(),
                repeated: vec![PathBuf::from("/w/in\u{e9}"), PathBuf::from("/w/b")],
            }),
        ];
        for verdict in verdicts {
            let first = minicbor::to_vec(&verdict).unwrap();
            assert_eq!(first, minicbor::to_vec(&verdict).unwrap());
            assert_eq!(minicbor::decode::<Verdict>(&first).unwrap(), verdict);
        }
    }

    #[test]
    fn self_inflicted_paths_and_every_build_runs() {
        let explanation = Explanation {
            reasons: reasons(),
            repeated: Vec::new(),
        };
        assert_eq!(explanation.self_inflicted(), [PathBuf::from("/w/in\u{e9}")]);
        assert!(explanation.runs_every_build());
        let plain = Explanation {
            reasons: vec![Reason::NeverRun],
            repeated: Vec::new(),
        };
        assert_eq!(plain.self_inflicted(), Vec::<PathBuf>::new());
        assert!(!plain.runs_every_build());
        let always = Explanation {
            reasons: vec![Reason::Always],
            repeated: Vec::new(),
        };
        assert!(always.runs_every_build());
        let never = Explanation {
            reasons: vec![Reason::TaskCacheNever],
            repeated: Vec::new(),
        };
        assert!(never.runs_every_build());
        assert_eq!(never.self_inflicted(), Vec::<PathBuf>::new());
        let no_cache = Explanation {
            reasons: vec![Reason::RunNoCache],
            repeated: Vec::new(),
        };
        assert!(!no_cache.runs_every_build());
        assert_eq!(no_cache.self_inflicted(), Vec::<PathBuf>::new());
    }

    /// The reason of a command whose task is marked `cache=never` encodes
    /// differently from `always`, and an explanation that holds it round-trips.
    #[test]
    fn the_task_cache_never_reason_encodes_and_round_trips() {
        let never = minicbor::to_vec(&Reason::TaskCacheNever).unwrap();
        assert_ne!(never, minicbor::to_vec(&Reason::Always).unwrap());
        assert_eq!(
            minicbor::decode::<Reason>(&never).unwrap(),
            Reason::TaskCacheNever
        );
        let verdict = Verdict::Ran(Explanation {
            reasons: vec![Reason::TaskCacheNever],
            repeated: Vec::new(),
        });
        let bytes = minicbor::to_vec(&verdict).unwrap();
        assert_eq!(minicbor::decode::<Verdict>(&bytes).unwrap(), verdict);
    }

    /// The reason of a command that ran because `kizz run --no-cache` was given
    /// encodes differently from `always` and from `cache=never`, and an explanation
    /// that holds it round-trips.
    #[test]
    fn the_run_no_cache_reason_encodes_and_round_trips() {
        let no_cache = minicbor::to_vec(&Reason::RunNoCache).unwrap();
        assert_ne!(no_cache, minicbor::to_vec(&Reason::Always).unwrap());
        assert_ne!(no_cache, minicbor::to_vec(&Reason::TaskCacheNever).unwrap());
        assert_eq!(
            minicbor::decode::<Reason>(&no_cache).unwrap(),
            Reason::RunNoCache
        );
        let verdict = Verdict::Ran(Explanation {
            reasons: vec![Reason::RunNoCache],
            repeated: Vec::new(),
        });
        let bytes = minicbor::to_vec(&verdict).unwrap();
        assert_eq!(minicbor::decode::<Verdict>(&bytes).unwrap(), verdict);
    }

    /// The reason of an interactive command encodes differently from every other
    /// reason, makes the step one that runs on every build, as `always` and
    /// `cache=never` do, and an explanation that holds it round-trips.
    #[test]
    fn the_interactive_reason_encodes_runs_every_build_and_round_trips() {
        let interactive = minicbor::to_vec(&Reason::Interactive).unwrap();
        for other in reasons()
            .into_iter()
            .filter(|reason| *reason != Reason::Interactive)
            .chain([Reason::Untraced])
        {
            assert_ne!(minicbor::to_vec(&other).unwrap(), interactive, "{other:?}");
        }
        assert_eq!(
            minicbor::decode::<Reason>(&interactive).unwrap(),
            Reason::Interactive
        );
        let explanation = Explanation {
            reasons: vec![Reason::Interactive],
            repeated: Vec::new(),
        };
        assert!(explanation.runs_every_build());
        assert_eq!(explanation.self_inflicted(), Vec::<PathBuf>::new());
        let verdict = Verdict::Ran(explanation);
        let bytes = minicbor::to_vec(&verdict).unwrap();
        assert_eq!(minicbor::decode::<Verdict>(&bytes).unwrap(), verdict);
    }

    /// A copy of the `stdin` reason as kizz at `a88c468` wrote it, with the text
    /// only, for the test that such an explanation still decodes.
    #[derive(Encode)]
    enum ReasonAtA88c468 {
        #[n(5)]
        StdinChanged {
            #[n(0)]
            old: Option<String>,
            #[n(1)]
            new: Option<String>,
        },
    }

    /// A `stdin` reason written before the kinds existed decodes with no source on
    /// either side, and encodes to the same bytes again.
    #[test]
    fn a_stdin_reason_without_the_kinds_decodes() {
        let earlier = ReasonAtA88c468::StdinChanged {
            old: Some("a".to_owned()),
            new: None,
        };
        let bytes = minicbor::to_vec(&earlier).unwrap();
        let decoded = minicbor::decode::<Reason>(&bytes).unwrap();
        assert_eq!(decoded, Reason::StdinChanged {
            old: Some("a".to_owned()),
            new: None,
            old_source: None,
            new_source: None,
        });
        assert_eq!(minicbor::to_vec(&decoded).unwrap(), bytes);
    }

    /// `stdin` reasons with a file and with bytes round-trip, and differ from the
    /// reason with text only.
    #[test]
    fn stdin_reasons_with_a_file_or_bytes_round_trip() {
        let text = Reason::StdinChanged {
            old: None,
            new: Some("x".to_owned()),
            old_source: None,
            new_source: None,
        };
        let file = Reason::StdinChanged {
            old: Some("x".to_owned()),
            new: None,
            old_source: None,
            new_source: Some(StdinSource::File {
                path: PathBuf::from("/w/in\u{e9}.txt"),
            }),
        };
        let bytes = Reason::StdinChanged {
            old: None,
            new: None,
            old_source: Some(StdinSource::Bytes { len: 3 }),
            new_source: None,
        };
        let encoded: Vec<Vec<u8>> = [&text, &file, &bytes]
            .into_iter()
            .map(|reason| minicbor::to_vec(reason).unwrap())
            .collect();
        assert_ne!(encoded[0], encoded[1]);
        assert_ne!(encoded[0], encoded[2]);
        assert_ne!(encoded[1], encoded[2]);
        for (reason, bytes) in [text, file, bytes].into_iter().zip(encoded) {
            assert_eq!(minicbor::decode::<Reason>(&bytes).unwrap(), reason);
        }
    }
}
