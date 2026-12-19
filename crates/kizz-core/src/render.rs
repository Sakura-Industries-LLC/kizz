// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! How explanations read: the one-line reason that `kizz run` prints for each
//! command it runs, the short status of a progress line ("Statuses"), the detail
//! of a status, which `--verbose`, `--explain` and `kizz why` print, and the loud
//! warning for a step that re-runs in consecutive builds for the same
//! self-inflicted reason.
//!
//! A status is a short kind with at most a count, such as `uncacheable (14
//! files)`; it never names a path. The detail of a reason is a [`Detail`], and
//! [`detail_lines`] is the one formatter of every detail: the reason on its own
//! line, then one indented line for each entry of its list, never a list joined
//! on one line.
//!
//! Output is plain text; the command line adds styling. Paths under the base
//! directory are shown relative to it, paths under the home directory start with
//! `~/`, and other paths are absolute. Environment values, which can be secrets,
//! are shown only when the output is verbose, and so is `stdin` text; the length
//! of `stdin` bytes and the path of a `stdin` file are always shown.

use std::path::{Path, PathBuf};

use kizz_store::{
    AccessBits, Capture, Change, ChangedInput, EnvChange, Explanation, FetchDecision,
    FetchExplanation, FetchKind, ModuleChange, ModuleChangeKind, ModuleName, NotCachedReason,
    Reason, SelfInflicted, StdinSource, TaskLabel, Verdict, Writer, changed_reads_head,
    permission_bits, time_text, unknown_calls_head,
};

use crate::{
    explain::{RepeatedWarning, RewrittenInput, StepDecision},
    warning::location,
};

/// The one-line reason of a step that was cached.
pub const CACHED: &str = "cached: no recorded input changed";

/// One-line description of a cache hit that restored `count` pure outputs.
fn restored_line(count: u64) -> String {
    let noun = if count == 1 { "output" } else { "outputs" };
    format!("cached: restored {count} {noun} from cache")
}

/// The most entries of one list that `--verbose` prints under a progress line;
/// `--explain` and `kizz why` print every entry.
pub const VERBOSE_ENTRIES: usize = 20;

/// The indentation of an entry of a detail, under its reason line.
pub const ENTRY_INDENT: &str = "  ";

/// One entry of the list of a [`Detail`]: a path or a name, the note that says
/// what about it, and any further lines about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path, in backticks, or the name.
    pub item: String,
    /// What about the item, such as `written by this command`, or `None`.
    pub note: Option<String>,
    /// Further lines about the item, indented one level more.
    pub more: Vec<String>,
}

impl Entry {
    /// An entry without a note.
    #[must_use]
    pub fn plain(item: impl Into<String>) -> Self {
        Self {
            item: item.into(),
            note: None,
            more: Vec::new(),
        }
    }

    /// An entry with the note `note`.
    #[must_use]
    pub fn noted(
        item: impl Into<String>,
        note: impl Into<String>,
    ) -> Self {
        Self {
            item: item.into(),
            note: Some(note.into()),
            more: Vec::new(),
        }
    }
}

/// The detail of a reason: the reason, without its list, and the entries of the
/// list, which may be empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detail {
    /// The reason, such as `14 files changed after the command read them`.
    pub reason: String,
    /// The entries of its list, in order.
    pub entries: Vec<Entry>,
}

impl Detail {
    /// A detail without a list.
    #[must_use]
    pub fn line(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            entries: Vec::new(),
        }
    }
}

/// The lines of `detail`, the one form of every detail: the reason on its own
/// line, followed by `:` when a list follows; then each entry on its own line,
/// indented by [`ENTRY_INDENT`], as `item: note`, or `item` alone without a note,
/// each further line of it indented once more. With `cap`, a list longer than
/// `cap` shows its first `cap` entries and then the line `… and N more`; without
/// it, every entry.
#[must_use]
pub fn detail_lines(
    detail: &Detail,
    cap: Option<usize>,
) -> Vec<String> {
    if detail.entries.is_empty() {
        return vec![detail.reason.clone()];
    }
    let mut lines = vec![format!("{}:", detail.reason)];
    let shown = cap.map_or(detail.entries.len(), |cap| cap.min(detail.entries.len()));
    for entry in detail.entries.iter().take(shown) {
        lines.push(match &entry.note {
            Some(note) => format!("{ENTRY_INDENT}{}: {note}", entry.item),
            None => format!("{ENTRY_INDENT}{}", entry.item),
        });
        lines.extend(
            entry
                .more
                .iter()
                .map(|line| format!("{ENTRY_INDENT}{ENTRY_INDENT}{line}")),
        );
    }
    let hidden = detail.entries.len().saturating_sub(shown);
    if hidden > 0 {
        lines.push(format!("{ENTRY_INDENT}… and {hidden} more"));
    }
    lines
}

/// How explanations are rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Render {
    /// Paths under this directory are shown relative to it.
    pub base: PathBuf,
    /// Paths under this directory, the caller's home directory, start with `~/`.
    pub home: Option<PathBuf>,
    /// Whether environment values and `stdin` text are shown.
    pub verbose: bool,
}

/// `text` in backticks.
fn quoted(text: &str) -> String {
    format!("`{text}`")
}

/// The entries of a list of patterns or names that changed from `old` to `new`:
/// `old: X` for each old one and `new: X` for each new one, each in backticks, and
/// `old: none` or `new: none` for an empty side.
fn pattern_entries(
    old: &[String],
    new: &[String],
) -> Vec<Entry> {
    let mut entries = Vec::new();
    for (side, list) in [("old", old), ("new", new)] {
        if list.is_empty() {
            entries.push(Entry::plain(format!("{side}: none")));
        }
        entries.extend(
            list.iter()
                .map(|pattern| Entry::plain(format!("{side}: {}", quoted(pattern)))),
        );
    }
    entries
}

/// A capture mode as output names it.
const fn capture(mode: Capture) -> &'static str {
    match mode {
        Capture::Split => "split",
        Capture::Merged => "merged",
    }
}

/// A boolean as a task program writes it: `True` or `False`.
const fn starlark_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

/// `stdin` text as verbose output shows it, or `/dev/null` for none.
fn stdin_text(text: Option<&str>) -> String {
    text.map_or_else(|| "/dev/null".to_owned(), |text| format!("{text:?}"))
}

/// `number` followed by `singular`, made plural with `s` unless `number` is 1.
fn count(
    number: usize,
    singular: &str,
) -> String {
    if number == 1 {
        format!("1 {singular}")
    } else {
        format!("{number} {singular}s")
    }
}

/// The place of a reason in the order of the status table ("Statuses"): a step
/// with several reasons shows the one that comes first.
const fn status_rank(reason: &Reason) -> u8 {
    match reason {
        Reason::NeverRun => 0,
        Reason::InputsChanged { .. } => 1,
        Reason::ProgramChanged { .. } => 2,
        Reason::ArgumentsChanged { .. } => 3,
        Reason::EnvironmentChanged { .. } => 4,
        Reason::WorkingDirectoryChanged { .. }
        | Reason::StdinChanged { .. }
        | Reason::CaptureChanged { .. }
        | Reason::IgnoreChanged { .. }
        | Reason::TrackChanged { .. }
        | Reason::TimestampsChanged { .. }
        | Reason::MachineNamesChanged { .. }
        | Reason::TracingChanged { .. } => 5,
        Reason::MachineChanged { .. } => 6,
        Reason::Always | Reason::TaskCacheNever | Reason::RunNoCache | Reason::Interactive => 7,
        Reason::Untraced => 8,
        Reason::NotCached { .. } => 9,
    }
}

/// The name of the run option that `reason` says changed, which the status
/// `options changed (N options)` counts, or `None` for a reason that is not a
/// change of a run option.
const fn option_name(reason: &Reason) -> Option<&'static str> {
    match reason {
        Reason::WorkingDirectoryChanged { .. } => Some("cwd"),
        Reason::StdinChanged { .. } => Some("stdin"),
        Reason::CaptureChanged { .. } => Some("capture"),
        Reason::IgnoreChanged { .. } => Some("ignore"),
        Reason::TrackChanged { .. } => Some("track"),
        Reason::TimestampsChanged { .. } => Some("timestamps"),
        Reason::MachineNamesChanged { .. } => Some("machine"),
        Reason::TracingChanged { .. } => Some("untraced"),
        Reason::NeverRun
        | Reason::ProgramChanged { .. }
        | Reason::ArgumentsChanged { .. }
        | Reason::EnvironmentChanged { .. }
        | Reason::InputsChanged { .. }
        | Reason::MachineChanged { .. }
        | Reason::Always
        | Reason::NotCached { .. }
        | Reason::TaskCacheNever
        | Reason::RunNoCache
        | Reason::Untraced
        | Reason::Interactive => None,
    }
}

/// A status kind with the count of its list: `kind (N units)`, the unit singular
/// for one, or `kind` alone when the list is empty.
#[must_use]
pub fn counted(
    kind: &str,
    number: usize,
    unit: &str,
) -> String {
    if number == 0 {
        kind.to_owned()
    } else {
        format!("{kind} ({})", count(number, unit))
    }
}

/// The access kinds `bits` as output names them, such as `read, probe`.
#[must_use]
pub fn access_kinds(bits: AccessBits) -> String {
    [
        (AccessBits::READ, "read"),
        (AccessBits::PROBE, "probe"),
        (AccessBits::LIST, "list"),
        (AccessBits::WRITE, "write"),
        (AccessBits::EXEC, "exec"),
        (AccessBits::XATTR, "xattr"),
    ]
    .into_iter()
    .filter(|(bit, _)| bits.contains(*bit))
    .map(|(_, name)| name)
    .collect::<Vec<_>>()
    .join(", ")
}

/// How a command used a changed input, as an explanation names it ("Access kinds
/// of a changed input"), in strength order: the order in which an input lists its
/// kinds, the first of which is its summary kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputKind {
    /// The command read the content.
    Read,
    /// The command ran the path as a program, or the kernel loaded it to run one.
    Exec,
    /// The command read the directory's entries.
    List,
    /// The command read or listed the extended attributes.
    Xattr,
    /// The command checked only existence or metadata, and never read the path.
    Probe,
    /// The command looked for the path and did not find it; now it exists.
    Missing,
    /// The command wrote the path.
    Write,
    /// The input holds no access kind.
    Unknown,
}

impl InputKind {
    /// Every kind, in strength order.
    pub const ALL: [Self; 8] = [
        Self::Read,
        Self::Exec,
        Self::List,
        Self::Xattr,
        Self::Probe,
        Self::Missing,
        Self::Write,
        Self::Unknown,
    ];

    /// The kind as output names it, such as `read`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Exec => "exec",
            Self::List => "list",
            Self::Xattr => "xattr",
            Self::Probe => "probe",
            Self::Missing => "missing",
            Self::Write => "write",
            Self::Unknown => "unknown",
        }
    }
}

/// The kinds that an explanation lists for `input`, in strength order: `missing`
/// alone for an input that appeared, whatever its access; `unknown` alone for an
/// input without access or with none of the known kinds; otherwise each recorded
/// kind, with `write` only when the input is self-inflicted or write is its only
/// kind.
#[must_use]
pub fn input_kinds(input: &ChangedInput) -> Vec<InputKind> {
    if input.change == Change::Appeared {
        return vec![InputKind::Missing];
    }
    let Some(bits) = input.access else {
        return vec![InputKind::Unknown];
    };
    let write_only = bits.0 == AccessBits::WRITE;
    let kinds: Vec<InputKind> = [
        (AccessBits::READ, InputKind::Read),
        (AccessBits::EXEC, InputKind::Exec),
        (AccessBits::LIST, InputKind::List),
        (AccessBits::XATTR, InputKind::Xattr),
        (AccessBits::PROBE, InputKind::Probe),
        (AccessBits::WRITE, InputKind::Write),
    ]
    .into_iter()
    .filter(|(bit, kind)| {
        bits.contains(*bit)
            && (*kind != InputKind::Write || write_only || input.self_inflicted.is_some())
    })
    .map(|(_, kind)| kind)
    .collect();
    if kinds.is_empty() {
        vec![InputKind::Unknown]
    } else {
        kinds
    }
}

/// The summary kind of `input`: the first, strongest, of its [`input_kinds`].
#[must_use]
pub fn summary_kind(input: &ChangedInput) -> InputKind {
    input_kinds(input)
        .first()
        .copied()
        .unwrap_or(InputKind::Unknown)
}

/// The kinds label of `input`: its [`input_kinds`] joined with `+`, such as
/// `read+probe`.
#[must_use]
pub fn kinds_label(input: &ChangedInput) -> String {
    input_kinds(input)
        .iter()
        .map(|kind| kind.name())
        .collect::<Vec<_>>()
        .join("+")
}

/// The counts of `inputs` by summary kind, as the status of a step that ran
/// because inputs changed shows them: `<n> <kind>` for each summary kind with at
/// least one input, in strength order, joined with `, `, such as `2 read, 1
/// probe`. An input with several kinds counts once, under its summary kind.
#[must_use]
pub fn kind_counts(inputs: &[ChangedInput]) -> String {
    let summaries: Vec<InputKind> = inputs.iter().map(summary_kind).collect();
    InputKind::ALL
        .iter()
        .filter_map(|kind| {
            let count = summaries.iter().filter(|summary| *summary == kind).count();
            (count > 0).then(|| format!("{count} {}", kind.name()))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The change of a file that the command rewrote itself after it read it, with
/// other content.
pub const REWRITTEN_CHANGED: &str = "rewritten by this command, content changed";

/// The change of a file that the command rewrote itself after it read it, with
/// the same content.
pub const REWRITTEN_SAME: &str = "rewritten by this command with the same content";

/// What follows [`REWRITTEN_CHANGED`] under the run that rewrote the file: the
/// step runs again, to read what it wrote.
pub const RUNS_AGAIN: &str = "runs again next pass";

/// Whether `input` is a file that this command rewrote itself after it read it,
/// as the run that follows such a rewrite holds it: changed content, last written
/// by this command, which writes it and also reads it.
#[must_use]
pub fn is_own_rewrite(input: &ChangedInput) -> bool {
    input.change == Change::Content
        && input.writer == Writer::ThisCommand
        && input.self_inflicted == Some(SelfInflicted::WritesAndReads)
}

/// The text of the change of `input`, as an entry of changed inputs shows it
/// before the writer: `rewritten by this command, content changed` for an input
/// that this command rewrote itself after it read it ([`is_own_rewrite`]);
/// `content changed (hash differs)`, or `the program changed (hash differs)` for
/// an input whose summary kind is `exec`; `metadata only, not read, so not
/// hashed: ` and each differing field as `name old → new`; `looked for and not
/// found, now appeared`; for any other change of an input whose summary kind is
/// `probe`, `not read, so not hashed: ` and the change; and otherwise the change
/// as it reads.
#[must_use]
pub fn change_text(input: &ChangedInput) -> String {
    let summary = summary_kind(input);
    match &input.change {
        Change::Content if is_own_rewrite(input) => REWRITTEN_CHANGED.to_owned(),
        Change::Content if summary == InputKind::Exec => {
            "the program changed (hash differs)".to_owned()
        },
        Change::Metadata { old, new } => {
            let fields: Vec<String> = old
                .changed_fields(new)
                .into_iter()
                .map(|field| format!("{} {} → {}", field.name, field.old, field.new))
                .collect();
            let head = "metadata only, not read, so not hashed";
            if fields.is_empty() {
                head.to_owned()
            } else {
                format!("{head}: {}", fields.join(", "))
            }
        },
        Change::Appeared => "looked for and not found, now appeared".to_owned(),
        change if summary == InputKind::Probe => format!("not read, so not hashed: {change}"),
        change => change.to_string(),
    }
}

/// The fixed word of a change, as machine output names it: `content`,
/// `metadata`, `size`, `permissions`, `owner`, `timestamps`, `type`, `appeared`,
/// `disappeared`, `entries`, `order`, `attributes` or `link_target`.
#[must_use]
pub const fn change_word(change: &Change) -> &'static str {
    match change {
        Change::Content => "content",
        Change::Metadata { .. } => "metadata",
        Change::Size { .. } => "size",
        Change::Permissions { .. } => "permissions",
        Change::Owner { .. } => "owner",
        Change::Timestamps { .. } => "timestamps",
        Change::Type { .. } => "type",
        Change::Appeared => "appeared",
        Change::Disappeared => "disappeared",
        Change::Entries { .. } => "entries",
        Change::Order => "order",
        Change::Attributes { .. } => "attributes",
        Change::LinkTarget { .. } => "link_target",
    }
}

/// One field of a change with its old and new value, as machine output holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedField {
    /// The field's name, such as `inode`.
    pub name: String,
    /// The recorded value.
    pub old: String,
    /// The current value.
    pub new: String,
}

/// Each field of `change` that differs, with its old and new value: every
/// differing field of a metadata change, in the order of
/// [`kizz_store::FileMeta::changed_fields`]; `mode` of a permissions change;
/// `owner`; `size`; `modified` and `changed` of a timestamps change, each when it
/// differs; `type` when both types are known; `target` of a link. None for any
/// other change.
#[must_use]
pub fn changed_fields(change: &Change) -> Vec<ChangedField> {
    let field = |name: &str, old: String, new: String| {
        ChangedField {
            name: name.to_owned(),
            old,
            new,
        }
    };
    match change {
        Change::Metadata { old, new } => {
            old.changed_fields(new)
                .into_iter()
                .map(|changed| field(changed.name, changed.old, changed.new))
                .collect()
        },
        Change::Permissions { old, new } => {
            vec![field(
                "mode",
                format!("{:04o}", permission_bits(*old)),
                format!("{:04o}", permission_bits(*new)),
            )]
        },
        Change::Owner { old, new } => vec![field("owner", old.to_string(), new.to_string())],
        Change::Size { old, new } => vec![field("size", old.to_string(), new.to_string())],
        Change::Timestamps { old, new } => {
            let mut fields = Vec::new();
            if old.mtime_nanos != new.mtime_nanos {
                fields.push(field(
                    "modified",
                    time_text(old.mtime_nanos),
                    time_text(new.mtime_nanos),
                ));
            }
            if old.ctime_nanos != new.ctime_nanos {
                fields.push(field(
                    "changed",
                    time_text(old.ctime_nanos),
                    time_text(new.ctime_nanos),
                ));
            }
            fields
        },
        Change::Type {
            old: Some(old),
            new: Some(new),
        } => vec![field("type", old.to_string(), new.to_string())],
        Change::LinkTarget { old, new } => {
            vec![field(
                "target",
                old.display().to_string(),
                new.display().to_string(),
            )]
        },
        Change::Content
        | Change::Type { .. }
        | Change::Appeared
        | Change::Disappeared
        | Change::Entries { .. }
        | Change::Order
        | Change::Attributes { .. } => Vec::new(),
    }
}

/// The names that a change of entries or of extended attributes adds, removes
/// and retypes (or changes the value of), in the order the change keeps them,
/// every name whole; three empty lists for any other change.
#[must_use]
pub fn changed_names(change: &Change) -> (Vec<String>, Vec<String>, Vec<String>) {
    /// Each name as text.
    fn texts<'a>(names: impl Iterator<Item = &'a [u8]>) -> Vec<String> {
        names
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect()
    }
    match change {
        Change::Entries {
            appeared,
            disappeared,
            retyped,
        } => {
            (
                texts(appeared.iter().map(|entry| entry.name.as_slice())),
                texts(disappeared.iter().map(|entry| entry.name.as_slice())),
                texts(retyped.iter().map(|entry| entry.name.as_slice())),
            )
        },
        Change::Attributes {
            appeared,
            disappeared,
            changed,
        } => {
            (
                texts(appeared.iter().map(|attribute| attribute.name.as_slice())),
                texts(
                    disappeared
                        .iter()
                        .map(|attribute| attribute.name.as_slice()),
                ),
                texts(changed.iter().map(|attribute| attribute.name.as_slice())),
            )
        },
        Change::Content
        | Change::Metadata { .. }
        | Change::Size { .. }
        | Change::Permissions { .. }
        | Change::Owner { .. }
        | Change::Timestamps { .. }
        | Change::Type { .. }
        | Change::Appeared
        | Change::Disappeared
        | Change::Order
        | Change::LinkTarget { .. } => (Vec::new(), Vec::new(), Vec::new()),
    }
}

/// One changed input as machine output holds it: the `input` record of
/// `kizz build --json` and an element of `commands[].changed_inputs` of the
/// observation report. Its kinds and texts are those that the explanation's entry
/// shows, from the same functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFacts {
    /// The absolute path.
    pub path: PathBuf,
    /// The summary kind ([`summary_kind`]).
    pub kind: InputKind,
    /// Every listed kind ([`input_kinds`]), in strength order.
    pub kinds: Vec<InputKind>,
    /// The fixed word of the change ([`change_word`]).
    pub change: &'static str,
    /// The text of the change ([`change_text`]), without the writer.
    pub detail: String,
    /// Each differing field ([`changed_fields`]).
    pub fields: Vec<ChangedField>,
    /// The names that appeared ([`changed_names`]).
    pub added: Vec<String>,
    /// The names that disappeared.
    pub removed: Vec<String>,
    /// The names whose type or value changed.
    pub retyped: Vec<String>,
    /// Who last wrote it, the text after "last written by".
    pub writer: String,
    /// The direct explanation of a self-inflicted input, such as "re-ran because
    /// `out` changed; this command writes that file and also reads it", or `None`.
    pub self_inflicted: Option<String>,
}

impl InputFacts {
    /// The kinds label, the listed kinds joined with `+`.
    #[must_use]
    pub fn label(&self) -> String {
        self.kinds
            .iter()
            .map(|kind| kind.name())
            .collect::<Vec<_>>()
            .join("+")
    }
}

impl Render {
    /// The reason of the warning for a step that re-ran in consecutive builds for
    /// the same self-inflicted reason, without its list of inputs.
    const REPEATED: &'static str = "re-ran in consecutive builds for the same self-inflicted \
                                    reason, and the build itself changes these inputs every \
                                    time; add an ignore pattern for any that is not a real input";

    /// A path as output shows it.
    #[must_use]
    pub fn path(
        &self,
        path: &Path,
    ) -> String {
        if let Ok(relative) = path.strip_prefix(&self.base) {
            return if relative.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                relative.display().to_string()
            };
        }
        if let Some(rest) = self
            .home
            .as_ref()
            .and_then(|home| path.strip_prefix(home).ok())
        {
            return format!("~/{}", rest.display());
        }
        path.display().to_string()
    }

    /// A path in backticks.
    fn quoted_path(
        &self,
        path: &Path,
    ) -> String {
        quoted(&self.path(path))
    }

    /// The detail of why a run could not be cached: the reason, and for a reason
    /// with a list its entries: each file that changed after the command read it,
    /// shown as other paths are, with who changed it, or each system call that the
    /// tracer does not know.
    #[must_use]
    pub fn not_cached(
        &self,
        why: &NotCachedReason,
    ) -> Detail {
        let (reason, entries) = match why {
            NotCachedReason::ChangedAfterRead { files } => {
                (
                    changed_reads_head(files.len()),
                    files
                        .iter()
                        .map(|file| Entry::noted(self.quoted_path(&file.path), file.changed_by()))
                        .collect(),
                )
            },
            NotCachedReason::UnknownSystemCalls { numbers } => {
                (
                    unknown_calls_head(numbers.len()),
                    numbers
                        .iter()
                        .map(|number| Entry::plain(format!("system call {number}")))
                        .collect(),
                )
            },
            NotCachedReason::Signaled { .. }
            | NotCachedReason::Interrupted { .. }
            | NotCachedReason::InterruptedExited { .. }
            | NotCachedReason::Incomplete { .. }
            | NotCachedReason::StartFailed { .. } => (why.to_string(), Vec::new()),
        };
        Detail {
            reason: format!("the previous run could not be cached: {reason}"),
            entries,
        }
    }

    /// A task as output names it: `path/kizz.md:LINE (Heading)`, or the path alone
    /// when the line is unknown.
    #[must_use]
    pub fn task(
        &self,
        label: &TaskLabel,
    ) -> String {
        let file = PathBuf::from(self.path(&label.task.file));
        if label.line == 0 {
            return file.display().to_string();
        }
        location(
            &file,
            usize::try_from(label.line).unwrap_or(usize::MAX),
            label.heading.as_deref(),
        )
    }

    /// A step of a task, such as `step 2 of kizz.md:3 (Build)`.
    fn step_of(
        &self,
        task: &TaskLabel,
        position: u32,
    ) -> String {
        format!("step {} of {}", position.saturating_add(1), self.task(task))
    }

    /// Who last wrote a changed input.
    #[must_use]
    pub fn writer(
        &self,
        writer: &Writer,
    ) -> String {
        match writer {
            Writer::ThisCommand => "this command on its previous run".to_owned(),
            Writer::ThisBuild { task, position } => {
                format!("{} in this build", self.step_of(task, *position))
            },
            Writer::EarlierBuild { task, position } => {
                format!("{} in an earlier build", self.step_of(task, *position))
            },
            Writer::Outside => "something outside kizz".to_owned(),
            Writer::ProgramThisBuild { task } => {
                format!("the program of {} in this build", self.task(task))
            },
            Writer::ProgramEarlierBuild { task } => {
                format!("the program of {} in an earlier build", self.task(task))
            },
        }
    }

    /// Why a changed input is self-inflicted.
    fn self_inflicted(
        &self,
        how: &SelfInflicted,
    ) -> String {
        match how {
            SelfInflicted::WritesAndReads => {
                "this command writes that file and also reads it".to_owned()
            },
            SelfInflicted::WrittenEveryBuild { task, position } => {
                format!(
                    "{} writes that file on every build",
                    self.step_of(task, *position)
                )
            },
        }
    }

    /// The direct explanation of a self-inflicted input, such as "re-ran because
    /// `out` changed; this command writes that file and also reads it".
    fn direct(
        &self,
        input: &ChangedInput,
        how: &SelfInflicted,
    ) -> String {
        format!(
            "re-ran because {} changed; {}",
            self.quoted_path(&input.path),
            self.self_inflicted(how)
        )
    }

    /// The machine form of the changed input `input` ([`InputFacts`]), from the
    /// same kinds and texts as its entry in an explanation.
    #[must_use]
    pub fn input_facts(
        &self,
        input: &ChangedInput,
    ) -> InputFacts {
        let kinds = input_kinds(input);
        let (added, removed, retyped) = changed_names(&input.change);
        InputFacts {
            path: input.path.clone(),
            kind: kinds.first().copied().unwrap_or(InputKind::Unknown),
            kinds,
            change: change_word(&input.change),
            detail: change_text(input),
            fields: changed_fields(&input.change),
            added,
            removed,
            retyped,
            writer: self.writer(&input.writer),
            self_inflicted: input
                .self_inflicted
                .as_ref()
                .map(|how| self.direct(input, how)),
        }
    }

    /// The machine form of every changed input of `explanation`, in the order of
    /// its reasons, each reason's inputs in their order.
    #[must_use]
    pub fn explanation_inputs(
        &self,
        explanation: &Explanation,
    ) -> Vec<InputFacts> {
        explanation
            .reasons
            .iter()
            .flat_map(Reason::inputs)
            .map(|input| self.input_facts(input))
            .collect()
    }

    /// One changed input as an entry: its kinds label ([`kinds_label`]) padded with
    /// spaces to `width`, two spaces and the path, then the text of its change
    /// ([`change_text`]) and who last wrote it, and under it the direct
    /// explanation of a self-inflicted one.
    fn input(
        &self,
        input: &ChangedInput,
        width: usize,
    ) -> Entry {
        let mut entry = Entry::noted(
            format!(
                "{:<width$}  {}",
                kinds_label(input),
                self.quoted_path(&input.path)
            ),
            format!(
                "{}; last written by {}",
                change_text(input),
                self.writer(&input.writer)
            ),
        );
        if let Some(how) = &input.self_inflicted {
            entry.more.push(self.direct(input, how));
        }
        entry
    }

    /// Changed inputs in short: the first self-inflicted one directly, or else the
    /// first one, and how many more there are.
    fn inputs_short(
        &self,
        inputs: &[ChangedInput],
    ) -> String {
        let first = inputs
            .iter()
            .find_map(|input| {
                input
                    .self_inflicted
                    .as_ref()
                    .map(|how| self.direct(input, how))
            })
            .or_else(|| {
                inputs.first().map(|input| {
                    format!(
                        "{} {}: {}",
                        kinds_label(input),
                        self.quoted_path(&input.path),
                        change_text(input)
                    )
                })
            });
        let Some(first) = first else {
            return "no input changed".to_owned();
        };
        match inputs.len().saturating_sub(1) {
            0 => first,
            more => format!("{first}, and {} changed", count(more, "more input")),
        }
    }

    /// The detail of changed inputs: `reason`, then one entry for each input, each
    /// kinds label padded to the longest label of all the inputs, also of those
    /// that a cap leaves out.
    fn inputs_detail(
        &self,
        reason: String,
        inputs: &[ChangedInput],
    ) -> Detail {
        let width = inputs
            .iter()
            .map(|input| kinds_label(input).len())
            .max()
            .unwrap_or(0);
        Detail {
            reason,
            entries: inputs
                .iter()
                .map(|input| self.input(input, width))
                .collect(),
        }
    }

    /// The parts of a changed program: its block, and each loaded module that
    /// changed, was added or was removed.
    fn program_parts(
        &self,
        block: bool,
        modules: &[ModuleChange],
    ) -> Vec<Entry> {
        let mut parts = Vec::new();
        if block {
            parts.push(Entry::plain("its block"));
        }
        for module in modules {
            let name = format!("module {}", self.module(&module.module));
            parts.push(match module.kind {
                ModuleChangeKind::Changed => {
                    match (&module.old_revision, &module.new_revision) {
                        (Some(old), Some(new)) if old != new => {
                            Entry::noted(name, format!("from revision {old} to {new}"))
                        },
                        (_, Some(new)) => Entry::noted(name, format!("now at revision {new}")),
                        (_, None) => Entry::plain(name),
                    }
                },
                ModuleChangeKind::Added => Entry::noted(name, "which it now loads"),
                ModuleChangeKind::Removed => Entry::noted(name, "which it no longer loads"),
            });
        }
        parts
    }

    /// A loaded module as explanations name it: a local module by its path, a
    /// remote module by its canonical URL, both in backticks.
    fn module(
        &self,
        module: &ModuleName,
    ) -> String {
        match module {
            ModuleName::Local { path } => self.quoted_path(path),
            ModuleName::Remote { url } => format!("`{url}`"),
        }
    }

    /// One changed environment variable, with its values only when verbose.
    fn env_change(
        &self,
        change: &EnvChange,
    ) -> String {
        let name = &change.name;
        match (&change.old, &change.new, self.verbose) {
            (None, Some(new), true) => format!("added {name}={new}"),
            (Some(old), None, true) => format!("removed {name}={old}"),
            (Some(old), Some(new), true) => {
                format!("changed {name} from {} to {}", quoted(old), quoted(new))
            },
            (None, ..) => format!("added {name}"),
            (Some(_), None, _) => format!("removed {name}"),
            (Some(_), Some(_), _) => format!("changed {name}"),
        }
    }

    /// The arguments, word by word: each word that changed, was added, or was
    /// removed, counting the program as word 1.
    fn words(
        old: &[String],
        new: &[String],
    ) -> Vec<String> {
        let len = old.len().max(new.len());
        (0..len)
            .filter_map(|index| {
                let number = index.saturating_add(1);
                match (old.get(index), new.get(index)) {
                    (Some(old), Some(new)) if old == new => None,
                    (Some(old), Some(new)) => {
                        Some(format!(
                            "word {number}: {} became {}",
                            quoted(old),
                            quoted(new)
                        ))
                    },
                    (None, Some(new)) => Some(format!("word {number} added: {}", quoted(new))),
                    (Some(old), None) => Some(format!("word {number} removed: {}", quoted(old))),
                    (None, None) => None,
                }
            })
            .collect()
    }

    /// The short form of `stdin` changing, from the text `old` or the bytes or file
    /// `old_source` to the text `new` or the bytes or file `new_source`. Text is
    /// shown only when the output is verbose: without it, a change between texts
    /// and `/dev/null` names no side, and a change that involves bytes or a file
    /// shows text as `text`.
    fn stdin(
        &self,
        (old, old_source): (Option<&str>, Option<&StdinSource>),
        (new, new_source): (Option<&str>, Option<&StdinSource>),
    ) -> String {
        if self.verbose || old_source.is_some() || new_source.is_some() {
            format!(
                "`stdin` changed from {} to {}",
                self.stdin_side(old, old_source),
                self.stdin_side(new, new_source)
            )
        } else {
            "`stdin` changed".to_owned()
        }
    }

    /// One side of a `stdin` change: the file's path, the count of the bytes, the
    /// text when the output is verbose and `text` otherwise, or `/dev/null`.
    fn stdin_side(
        &self,
        text: Option<&str>,
        source: Option<&StdinSource>,
    ) -> String {
        match (source, text) {
            (Some(StdinSource::File { path }), _) => format!("the file {}", self.quoted_path(path)),
            (Some(StdinSource::Bytes { len }), _) => {
                format!(
                    "<{}>",
                    count(usize::try_from(*len).unwrap_or(usize::MAX), "byte")
                )
            },
            (None, Some(_)) if !self.verbose => "text".to_owned(),
            (None, text) => stdin_text(text),
        }
    }

    /// The details of one reason: its reason line and its list, if it has one;
    /// two for a previous run that could not be cached and whose inputs changed
    /// since.
    #[must_use]
    pub fn reason_details(
        &self,
        reason: &Reason,
    ) -> Vec<Detail> {
        let detail = match reason {
            Reason::ProgramChanged { block, modules } => {
                Detail {
                    reason: "the task program changed".to_owned(),
                    entries: self.program_parts(*block, modules),
                }
            },
            Reason::ArgumentsChanged { old, new } => {
                let mut entries = vec![
                    Entry::plain(format!("old: {}", old.join(" "))),
                    Entry::plain(format!("new: {}", new.join(" "))),
                ];
                entries.extend(Self::words(old, new).into_iter().map(Entry::plain));
                Detail {
                    reason: "the arguments changed".to_owned(),
                    entries,
                }
            },
            Reason::EnvironmentChanged { changes } => {
                Detail {
                    reason: "the environment changed".to_owned(),
                    entries: changes
                        .iter()
                        .map(|change| Entry::plain(self.env_change(change)))
                        .collect(),
                }
            },
            Reason::IgnoreChanged { old, new } => {
                Detail {
                    reason: "the ignore patterns changed".to_owned(),
                    entries: pattern_entries(old, new),
                }
            },
            Reason::TrackChanged { old, new } => {
                Detail {
                    reason: "the `track` patterns changed".to_owned(),
                    entries: pattern_entries(old, new),
                }
            },
            Reason::MachineNamesChanged { old, new } => {
                Detail {
                    reason: "the `machine` names changed".to_owned(),
                    entries: pattern_entries(old, new),
                }
            },
            Reason::InputsChanged { inputs } => {
                self.inputs_detail(format!("{} changed", count(inputs.len(), "input")), inputs)
            },
            Reason::MachineChanged { changes } => {
                Detail {
                    reason: "the machine state changed".to_owned(),
                    entries: changes
                        .iter()
                        .map(|change| Entry::plain(change.to_string()))
                        .collect(),
                }
            },
            Reason::NotCached { why, inputs } => {
                let mut details = vec![self.not_cached(why)];
                if !inputs.is_empty() {
                    details.push(self.inputs_detail(
                        format!("{} changed since", count(inputs.len(), "input")),
                        inputs,
                    ));
                }
                return details;
            },
            Reason::NeverRun
            | Reason::WorkingDirectoryChanged { .. }
            | Reason::StdinChanged { .. }
            | Reason::CaptureChanged { .. }
            | Reason::TimestampsChanged { .. }
            | Reason::Always
            | Reason::TaskCacheNever
            | Reason::Untraced
            | Reason::TracingChanged { .. }
            | Reason::RunNoCache
            | Reason::Interactive => Detail::line(self.reason_line(reason)),
        };
        vec![detail]
    }

    /// One reason on one line, as `kizz run` prints it for each command: the
    /// reason with the count of its list, never the list itself; changed inputs
    /// name the first self-inflicted one directly, or else the first one, and
    /// count the rest.
    #[must_use]
    pub fn reason_line(
        &self,
        reason: &Reason,
    ) -> String {
        match reason {
            Reason::NeverRun => "never run: there is no record for this step".to_owned(),
            Reason::ProgramChanged { block, modules } => {
                counted(
                    "the task program changed",
                    self.program_parts(*block, modules).len(),
                    "part",
                )
            },
            Reason::ArgumentsChanged { old, new } => {
                counted("the arguments changed", Self::words(old, new).len(), "word")
            },
            Reason::EnvironmentChanged { changes } => {
                counted("the environment changed", changes.len(), "variable")
            },
            Reason::WorkingDirectoryChanged { old, new } => {
                format!(
                    "the working directory changed from {} to {}",
                    self.quoted_path(old),
                    self.quoted_path(new)
                )
            },
            Reason::StdinChanged {
                old,
                new,
                old_source,
                new_source,
            } => {
                self.stdin(
                    (old.as_deref(), old_source.as_ref()),
                    (new.as_deref(), new_source.as_ref()),
                )
            },
            Reason::CaptureChanged { old, new } => {
                format!(
                    "the capture mode changed from {} to {}",
                    capture(*old),
                    capture(*new)
                )
            },
            Reason::IgnoreChanged { .. } => "the ignore patterns changed".to_owned(),
            Reason::TrackChanged { .. } => "the `track` patterns changed".to_owned(),
            Reason::TimestampsChanged { old, new } => {
                format!(
                    "the `timestamps` option changed from {} to {}",
                    starlark_bool(*old),
                    starlark_bool(*new)
                )
            },
            Reason::MachineNamesChanged { .. } => "the `machine` names changed".to_owned(),
            Reason::InputsChanged { inputs } => self.inputs_short(inputs),
            Reason::MachineChanged { changes } => {
                counted("the machine state changed", changes.len(), "value")
            },
            Reason::Always => "marked `always`".to_owned(),
            Reason::TaskCacheNever => "its task is marked `cache=never`".to_owned(),
            Reason::Untraced => "dependency tracing is disabled; runs on every build".to_owned(),
            Reason::TracingChanged { old, new } => {
                format!(
                    "the `untraced` option changed from {} to {}",
                    starlark_bool(*old),
                    starlark_bool(*new)
                )
            },
            Reason::RunNoCache => "`kizz run --no-cache` was given".to_owned(),
            Reason::Interactive => {
                "the task is interactive, so the command is untraced and runs every time".to_owned()
            },
            Reason::NotCached { why, inputs } => {
                let why = self.not_cached(why).reason;
                if inputs.is_empty() {
                    why
                } else {
                    format!("{why}; {}", self.inputs_short(inputs))
                }
            },
        }
    }

    /// One reason in full, every entry of its lists included, as [`detail_lines`]
    /// formats it.
    #[must_use]
    pub fn reason_full(
        &self,
        reason: &Reason,
    ) -> Vec<String> {
        self.reason_details(reason)
            .iter()
            .flat_map(|detail| detail_lines(detail, None))
            .collect()
    }

    /// The detail of the warning in an explanation whose self-inflicted inputs
    /// also made the step run in its task's previous build: the warning, then each
    /// such input.
    fn repeated_detail(
        &self,
        paths: &[PathBuf],
    ) -> Detail {
        Detail {
            reason: format!("warning: {}", Self::REPEATED),
            entries: self.repeated_entries(paths),
        }
    }

    /// The inputs of a self-inflicted warning, one entry each.
    fn repeated_entries(
        &self,
        paths: &[PathBuf],
    ) -> Vec<Entry> {
        paths
            .iter()
            .map(|path| Entry::plain(self.quoted_path(path)))
            .collect()
    }

    /// The one-line reason of a verdict, as `kizz run` prints it for each command.
    #[must_use]
    pub fn one_line(
        &self,
        verdict: &Verdict,
    ) -> String {
        match verdict {
            Verdict::Cached => CACHED.to_owned(),
            Verdict::Restored { count } => restored_line(*count),
            Verdict::Ran(explanation) => {
                let reasons: Vec<String> = explanation
                    .reasons
                    .iter()
                    .map(|reason| self.reason_line(reason))
                    .collect();
                reasons.join("; ")
            },
        }
    }

    /// The status of a step whose build decided `verdict`, as its progress line
    /// shows it ("Statuses"): `cached` for a step from the cache, and otherwise the
    /// status of its explanation.
    #[must_use]
    pub fn status(
        &self,
        verdict: &Verdict,
    ) -> String {
        match verdict {
            Verdict::Cached => "cached".to_owned(),
            Verdict::Restored { count } => format!("restored ({count})"),
            Verdict::Ran(explanation) => Self::explanation_status(explanation),
        }
    }

    /// The status of a step that ran for the reasons of `explanation`: the short
    /// kind of its reason that comes first in the order of the status table, with
    /// the count of that reason's list when it has one, such as `changed (2 read,
    /// 1 probe)`, which counts changed inputs by summary kind ([`kind_counts`]),
    /// or `uncacheable (14 files)`, and never a path, a name or a value.
    /// Every changed run option counts toward `options changed`. An explanation
    /// without a reason reads `new`.
    #[must_use]
    pub fn explanation_status(explanation: &Explanation) -> String {
        let Some(first) = explanation
            .reasons
            .iter()
            .min_by_key(|reason| status_rank(reason))
        else {
            return "new".to_owned();
        };
        match first {
            Reason::NeverRun => "new".to_owned(),
            Reason::InputsChanged { inputs } if inputs.is_empty() => "changed".to_owned(),
            Reason::InputsChanged { inputs } => format!("changed ({})", kind_counts(inputs)),
            Reason::ProgramChanged { .. } => "program changed".to_owned(),
            Reason::ArgumentsChanged { .. } => "args changed".to_owned(),
            Reason::EnvironmentChanged { changes } => {
                counted("env changed", changes.len(), "variable")
            },
            Reason::WorkingDirectoryChanged { .. }
            | Reason::StdinChanged { .. }
            | Reason::CaptureChanged { .. }
            | Reason::IgnoreChanged { .. }
            | Reason::TrackChanged { .. }
            | Reason::TimestampsChanged { .. }
            | Reason::MachineNamesChanged { .. }
            | Reason::TracingChanged { .. } => {
                let options = explanation.reasons.iter().filter_map(option_name).count();
                counted("options changed", options, "option")
            },
            Reason::MachineChanged { changes } => counted("machine changed", changes.len(), "name"),
            Reason::Always | Reason::TaskCacheNever | Reason::RunNoCache | Reason::Interactive => {
                "always".to_owned()
            },
            Reason::Untraced => "untraced".to_owned(),
            Reason::NotCached { why, .. } => {
                match why {
                    NotCachedReason::ChangedAfterRead { files } => {
                        counted("uncacheable", files.len(), "file")
                    },
                    NotCachedReason::UnknownSystemCalls { numbers } => {
                        counted("uncacheable", numbers.len(), "system call")
                    },
                    NotCachedReason::Signaled { .. }
                    | NotCachedReason::Interrupted { .. }
                    | NotCachedReason::InterruptedExited { .. }
                    | NotCachedReason::Incomplete { .. }
                    | NotCachedReason::StartFailed { .. } => "uncacheable".to_owned(),
                }
            },
        }
    }

    /// The full reasons of a verdict, as `--explain` and `kizz why` print them,
    /// every entry of every list included ([`Render::detail`] without a cap).
    #[must_use]
    pub fn full(
        &self,
        verdict: &Verdict,
    ) -> Vec<String> {
        self.detail(verdict, None)
    }

    /// The detail of a verdict: `ran because:` and the detail of every reason,
    /// each indented by two spaces, then the warning for consecutive builds when it
    /// applies; or the cached line. With `cap`, as `--verbose` prints it under a
    /// progress line ([`VERBOSE_ENTRIES`]), each list shows at most `cap` entries
    /// ([`detail_lines`]).
    #[must_use]
    pub fn detail(
        &self,
        verdict: &Verdict,
        cap: Option<usize>,
    ) -> Vec<String> {
        let explanation = match verdict {
            Verdict::Cached => return vec![CACHED.to_owned()],
            Verdict::Restored { count } => return vec![restored_line(*count)],
            Verdict::Ran(explanation) => explanation,
        };
        let mut lines = vec!["ran because:".to_owned()];
        for reason in &explanation.reasons {
            for detail in self.reason_details(reason) {
                lines.extend(
                    detail_lines(&detail, cap)
                        .into_iter()
                        .map(|line| format!("  {line}")),
                );
            }
        }
        if !explanation.repeated.is_empty() {
            lines.extend(detail_lines(
                &self.repeated_detail(&explanation.repeated),
                cap,
            ));
        }
        lines
    }

    /// The detail of the files that a run rewrote itself after it first read them,
    /// `rewritten`: `rewrote N of its own inputs`, then one entry for each file,
    /// its kinds label, such as `read+write`, padded to the longest label of the
    /// list, two spaces and the path, then `rewritten by this command, content
    /// changed; runs again next pass` or `rewritten by this command with the same
    /// content`; `None` for no file.
    #[must_use]
    pub fn rewrote(
        &self,
        rewritten: &[RewrittenInput],
    ) -> Option<Detail> {
        if rewritten.is_empty() {
            return None;
        }
        let labels: Vec<String> = rewritten
            .iter()
            .map(|input| {
                kinds_label(&ChangedInput {
                    path: input.file.path.clone(),
                    change: Change::Content,
                    writer: Writer::ThisCommand,
                    self_inflicted: Some(SelfInflicted::WritesAndReads),
                    access: Some(input.access),
                })
            })
            .collect();
        let width = labels.iter().map(String::len).max().unwrap_or(0);
        let entries = rewritten
            .iter()
            .zip(labels)
            .map(|(input, label)| {
                let note = if input.file.content == Some(false) {
                    REWRITTEN_SAME.to_owned()
                } else {
                    format!("{REWRITTEN_CHANGED}; {RUNS_AGAIN}")
                };
                Entry::noted(
                    format!("{label:<width$}  {}", self.quoted_path(&input.file.path)),
                    note,
                )
            })
            .collect();
        Some(Detail {
            reason: format!("rewrote {} of its own inputs", rewritten.len()),
            entries,
        })
    }

    /// The detail of the step `decision`, as [`Render::detail`] gives the detail
    /// of its verdict, followed for a step that ran by the files its run rewrote
    /// itself ([`Render::rewrote`]), whose list `cap` cuts the same way.
    #[must_use]
    pub fn decision_detail(
        &self,
        decision: &StepDecision,
        cap: Option<usize>,
    ) -> Vec<String> {
        self.verdict_detail(&decision.verdict, &decision.rewritten, cap)
    }

    /// The full detail of the step `decision`, as `--explain` prints it
    /// ([`Render::decision_detail`] without a cap).
    #[must_use]
    pub fn decision_full(
        &self,
        decision: &StepDecision,
    ) -> Vec<String> {
        self.decision_detail(decision, None)
    }

    /// The detail of `verdict` ([`Render::detail`]), followed, when it ran, by the
    /// files `rewritten` that its run rewrote itself ([`Render::rewrote`]).
    #[must_use]
    pub fn verdict_detail(
        &self,
        verdict: &Verdict,
        rewritten: &[RewrittenInput],
        cap: Option<usize>,
    ) -> Vec<String> {
        let mut lines = self.detail(verdict, cap);
        if matches!(verdict, Verdict::Ran(_))
            && let Some(detail) = self.rewrote(rewritten)
        {
            lines.extend(detail_lines(&detail, cap));
        }
        lines
    }

    /// The loud warning for a step that re-ran in consecutive builds for the same
    /// self-inflicted reason, as the build and `kizz why` print it whole: the step,
    /// its command and the reason, ending with `:`, then each input on its own line
    /// indented by [`ENTRY_INDENT`] ([`detail_lines`]), the lines joined by line
    /// breaks.
    #[must_use]
    pub fn repeated(
        &self,
        warning: &RepeatedWarning,
    ) -> String {
        let step = match &warning.task {
            Some(task) => self.step_of(task, warning.position),
            None => format!("step {}", warning.position.saturating_add(1)),
        };
        let detail = Detail {
            reason: format!("{step} ({}) {}", quoted(&warning.command), Self::REPEATED),
            entries: self.repeated_entries(&warning.paths),
        };
        detail_lines(&detail, None).join("\n")
    }

    /// A fetch as its lines name it: its kind, then its canonical URL in
    /// backticks.
    #[must_use]
    pub fn fetch_named(fetch: &FetchExplanation) -> String {
        format!("{} {}", fetch.kind.name(), quoted(&fetch.url))
    }

    /// The one-line output of a fetch that changed files, as `kizz build` and
    /// `kizz run` print it: how many files it changed, written and removed; `None`
    /// for a fetch that changed none.
    #[must_use]
    pub fn fetch_line(fetch: &FetchExplanation) -> Option<String> {
        let changed = fetch.changed_files();
        (changed > 0).then(|| {
            format!(
                "changed {} ({} written, {} removed)",
                count(usize::try_from(changed).unwrap_or(usize::MAX), "file"),
                fetch.written,
                fetch.removed
            )
        })
    }

    /// The full decision of a fetch, as `--explain` and `kizz why` print it: how
    /// kizz decided, the revision before and after, whether the copy used is
    /// stale, and, for a file or a tree, the files written, removed and adopted.
    #[must_use]
    pub fn fetch_full(fetch: &FetchExplanation) -> Vec<String> {
        let decision = match &fetch.decision {
            FetchDecision::Changed => "checked upstream: changed".to_owned(),
            FetchDecision::Unchanged => "checked upstream: unchanged".to_owned(),
            FetchDecision::Fresh { age_seconds } => {
                format!(
                    "fresh by `ttl`: the last successful check is {} old, so upstream was not \
                     checked",
                    count(
                        usize::try_from(*age_seconds).unwrap_or(usize::MAX),
                        "second"
                    )
                )
            },
            FetchDecision::Reused => {
                "reused from this build: upstream was checked earlier in the build".to_owned()
            },
            FetchDecision::AtCommit => {
                "read at the commit of the module that loads it, which the cache holds, so \
                 upstream was not asked"
                    .to_owned()
            },
            FetchDecision::Immutable => {
                "immutable: the cache holds it, so it is never checked".to_owned()
            },
            FetchDecision::Offline => "offline: used without a check of upstream".to_owned(),
            FetchDecision::ReusedAfterFailure { error } => {
                format!("reused the stored copy after the check failed: {error}")
            },
        };
        let revision = |revision: Option<&String>| {
            revision.map_or_else(|| "none".to_owned(), |revision| quoted(revision))
        };
        let mut lines = vec![
            decision,
            format!(
                "revision: {} before, {} now",
                revision(fetch.old_revision.as_ref()),
                revision(fetch.new_revision.as_ref())
            ),
        ];
        if fetch.stale {
            lines.push("stale: the copy used was not verified upstream".to_owned());
        }
        if fetch.kind != FetchKind::Module {
            lines.push(format!(
                "files: {} written, {} removed, {} adopted",
                fetch.written, fetch.removed, fetch.adopted
            ));
        }
        lines
    }
}

/// Unit tests for the rendering of the parts of explanations.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use kizz_store::TaskId;

    use super::*;

    /// A renderer with base `/w` and home `/home/u`.
    fn render(verbose: bool) -> Render {
        Render {
            base: PathBuf::from("/w"),
            home: Some(PathBuf::from("/home/u")),
            verbose,
        }
    }

    #[test]
    fn paths_are_relative_to_the_base_or_the_home_directory() {
        let render = render(false);
        assert_eq!(render.path(Path::new("/w")), ".");
        assert_eq!(render.path(Path::new("/w/a/b")), "a/b");
        assert_eq!(render.path(Path::new("/home/u/.cache/x")), "~/.cache/x");
        assert_eq!(render.path(Path::new("/etc/hosts")), "/etc/hosts");
    }

    #[test]
    fn tasks_and_access_kinds_read_as_output_shows_them() {
        let render = render(false);
        let mut label = TaskLabel {
            task: TaskId {
                file: PathBuf::from("/w/a/kizz.md"),
                index: 0,
            },
            line: 3,
            heading: Some("Build".to_owned()),
        };
        assert_eq!(render.task(&label), "a/kizz.md:3 (Build)");
        label.heading = None;
        assert_eq!(render.task(&label), "a/kizz.md:3");
        label.line = 0;
        assert_eq!(render.task(&label), "a/kizz.md");
        assert_eq!(
            access_kinds(AccessBits(AccessBits::READ | AccessBits::LIST)),
            "read, list"
        );
        assert_eq!(
            access_kinds(AccessBits(AccessBits::EXEC | AccessBits::XATTR)),
            "exec, xattr"
        );
    }

    #[test]
    fn words_compare_the_arguments_one_by_one() {
        let old = ["cc", "-O2", "a.c"].map(str::to_owned);
        let new = ["cc", "-O0", "a.c", "-g"].map(str::to_owned);
        assert_eq!(Render::words(&old, &new), [
            "word 2: `-O2` became `-O0`",
            "word 4 added: `-g`"
        ]);
        assert_eq!(Render::words(&new, &old), [
            "word 2: `-O0` became `-O2`",
            "word 4 removed: `-g`"
        ]);
    }

    /// A changed input of `path` with `change` and `access`, last written outside
    /// kizz.
    fn changed(
        path: &str,
        change: Change,
        access: Option<u8>,
    ) -> ChangedInput {
        ChangedInput {
            path: PathBuf::from(path),
            change,
            writer: Writer::Outside,
            self_inflicted: None,
            access: access.map(AccessBits),
        }
    }

    #[test]
    fn an_input_used_several_ways_lists_every_kind_in_strength_order() {
        let every = AccessBits::PROBE
            | AccessBits::XATTR
            | AccessBits::LIST
            | AccessBits::EXEC
            | AccessBits::READ
            | AccessBits::WRITE;
        let mut input = changed("/w/a", Change::Content, Some(every));
        assert_eq!(input_kinds(&input), [
            InputKind::Read,
            InputKind::Exec,
            InputKind::List,
            InputKind::Xattr,
            InputKind::Probe,
        ]);
        assert_eq!(summary_kind(&input), InputKind::Read);
        assert_eq!(kinds_label(&input), "read+exec+list+xattr+probe");
        input.self_inflicted = Some(SelfInflicted::WritesAndReads);
        assert_eq!(kinds_label(&input), "read+exec+list+xattr+probe+write");

        let probe_list = changed(
            "/w/b",
            Change::Order,
            Some(AccessBits::PROBE | AccessBits::LIST),
        );
        assert_eq!(kinds_label(&probe_list), "list+probe");
        assert_eq!(summary_kind(&probe_list), InputKind::List);
        assert_eq!(change_text(&probe_list), "order of entries changed");

        let written = changed("/w/c", Change::Disappeared, Some(AccessBits::WRITE));
        assert_eq!(kinds_label(&written), "write");
        let appeared = changed("/w/d", Change::Appeared, Some(AccessBits::PROBE));
        assert_eq!(input_kinds(&appeared), [InputKind::Missing]);
        assert_eq!(
            change_text(&appeared),
            "looked for and not found, now appeared"
        );
        let program = changed("/w/e", Change::Content, Some(AccessBits::EXEC));
        assert_eq!(change_text(&program), "the program changed (hash differs)");
        let probed = changed("/w/f", Change::Disappeared, Some(AccessBits::PROBE));
        assert_eq!(change_text(&probed), "not read, so not hashed: disappeared");

        let render = render(false);
        let detail = render.inputs_detail("3 inputs changed".to_owned(), &[
            changed("/w/src/lib.rs", Change::Content, Some(AccessBits::READ)),
            probe_list,
            written,
        ]);
        assert_eq!(detail_lines(&detail, Some(1)), [
            "3 inputs changed:",
            "  read        `src/lib.rs`: content changed (hash differs); last written by \
             something outside kizz",
            "  … and 2 more",
        ]);
    }

    #[test]
    fn an_input_without_access_renders_unknown() {
        let render = render(false);
        for access in [None, Some(0)] {
            let input = changed("/w/old", Change::Content, access);
            assert_eq!(input_kinds(&input), [InputKind::Unknown]);
            assert_eq!(summary_kind(&input), InputKind::Unknown);
            let explanation = Explanation {
                reasons: vec![Reason::InputsChanged {
                    inputs: vec![input],
                }],
                repeated: Vec::new(),
            };
            let verdict = Verdict::Ran(explanation);
            assert_eq!(render.full(&verdict), [
                "ran because:",
                "  1 input changed:",
                "    unknown  `old`: content changed (hash differs); last written by something \
                 outside kizz",
            ]);
            assert_eq!(
                render.one_line(&verdict),
                "unknown `old`: content changed (hash differs)"
            );
            assert_eq!(render.status(&verdict), "changed (1 unknown)");
        }
    }

    /// The status of a run because inputs changed counts the inputs by summary
    /// kind, in strength order whatever the order of the inputs, without a kind
    /// of count zero, and holds no path, name or value.
    #[test]
    fn the_status_counts_changed_inputs_by_summary_kind() {
        let status = |inputs: Vec<ChangedInput>| {
            Render::explanation_status(&Explanation {
                reasons: vec![Reason::InputsChanged { inputs }],
                repeated: Vec::new(),
            })
        };
        let read = |path: &str| changed(path, Change::Content, Some(AccessBits::READ));
        let probe = changed(
            "/w/p",
            Change::Size { old: 1, new: 2 },
            Some(AccessBits::PROBE),
        );
        assert_eq!(
            status(vec![probe.clone(), read("/w/a"), read("/w/b")]),
            "changed (2 read, 1 probe)"
        );
        assert_eq!(status(vec![read("/w/a")]), "changed (1 read)");
        // A path used several ways counts once, under its summary kind.
        let several = changed(
            "/w/s",
            Change::Content,
            Some(AccessBits::PROBE | AccessBits::LIST | AccessBits::READ),
        );
        assert_eq!(status(vec![probe, several]), "changed (1 read, 1 probe)");
        assert_eq!(
            status(vec![changed(
                "/w/m",
                Change::Appeared,
                Some(AccessBits::PROBE)
            )]),
            "changed (1 missing)"
        );
        assert_eq!(
            status(vec![changed("/w/u", Change::Content, None)]),
            "changed (1 unknown)"
        );
    }
}
