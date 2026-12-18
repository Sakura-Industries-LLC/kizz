// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Observation reports ("Observation reports"): what the commands of
//! `kizz execute` or `kizz run` touched, organized by process, for people and for
//! programs.
//!
//! A [`Report`] is built once from [`CommandInput`]s, in the order the commands
//! ran, and an optional [`TaskProgramInput`]. Each command that ran brings the
//! [`ProcessTree`] of the tracer, the [`CommandOutcome`] and the observations of
//! its program lookup; a command that came from the cache brings only its outcome.
//! The model then:
//!
//! * numbers the processes of every command from 1, across the commands, so a number is
//!   unique in the report, and maps each parent to its new number;
//! * puts the lookup's observations into the first program of the command's first
//!   process, or, when kizz started no process, into a placeholder process without a
//!   process ID or status, whose program is the name that kizz looked up;
//! * lists every reason that a command was traced incompletely, with its process: each
//!   reason of a program, each unknown system call, and a tracer failure;
//! * keeps the network call that the tracer denied, the first that a program of the
//!   command's tree carries, as the command's [`ReportDenial`], live from the run and
//!   never stored;
//! * combines every observation and connection of the report, the task program's
//!   included, and counts the [`Totals`].
//!
//! Processes keep their start order, sorted by the tracer's numbers, programs
//! their order, reasons are sorted, and observations and connections are sets, so
//! the renderings do not depend on the order in which the model receives them.
//!
//! [`Report::render`] writes the report as text or JSON ([`ReportFormat`]), each
//! hierarchical or compact ([`ReportMode`]), from the same model. [`JSON_FIELDS`]
//! lists every field of the JSON format by its path, with the modes that hold it.
//! Paths and arguments that are not valid UTF-8 appear with each invalid sequence
//! replaced by U+FFFD, in both formats. Text then escapes each backslash and
//! control character of every string that it shows ([`escape_text`]), so no string
//! breaks its line and two different strings never read alike; JSON keeps its
//! standard escaping.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    net::IpAddr,
    path::{Path, PathBuf},
};

use kizz_store::{FetchDecision, FetchExplanation, LookupRefusal, LookupsRecord, NameLookup};
use kizz_trace::{
    AbsolutePath, AccessKind, Connection, DenialReason, IncompleteReason, NetworkDenial,
    Observations, Outcome, ProcessTree, Program, Protocol, RefusalKind, SoftRefusal, Termination,
    TraceError,
};

use crate::{
    render::InputFacts,
    why::{lookup_note, omitted_text},
};

/// The name of the JSON format, its `format` field.
pub const FORMAT: &str = "kizz-execute";

/// The version of the JSON format, its `version` field.
///
/// A new field may appear without a new version; a field that changes its meaning
/// or disappears raises it.
pub const VERSION: u32 = 1;

/// Whether a report is written for people or for programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReportFormat {
    /// Readable text, the default.
    Text,
    /// JSON, indented by two spaces and ending with a newline (`--json`).
    Json,
}

/// Whether a report keeps the process hierarchy or combines it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReportMode {
    /// Each command's processes, each with its programs and their observations, the
    /// default.
    Hierarchical,
    /// Every observation and connection of the report, combined into one set
    /// (`--compact`).
    Compact,
}

impl ReportMode {
    /// The mode as the report names it: `hierarchical` or `compact`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hierarchical => "hierarchical",
            Self::Compact => "compact",
        }
    }

    /// The paths of the JSON fields of a report in this mode, in the order of
    /// [`JSON_FIELDS`].
    pub fn json_fields(self) -> impl Iterator<Item = &'static str> {
        JSON_FIELDS
            .iter()
            .filter(move |field| field.is_in(self))
            .map(|field| field.path)
    }
}

/// One field of the JSON format, by its path, with the modes that hold it.
///
/// A path names the members from the top-level object, separated by `.`, with
/// `[]` after the name of an array for its elements, such as
/// `commands[].outcome.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JsonField {
    /// The path of the field.
    pub path: &'static str,
    /// Whether a hierarchical report holds the field.
    pub hierarchical: bool,
    /// Whether a compact report holds the field.
    pub compact: bool,
}

impl JsonField {
    /// A field of both modes.
    const fn both(path: &'static str) -> Self {
        Self {
            path,
            hierarchical: true,
            compact: true,
        }
    }

    /// A field of hierarchical reports only.
    const fn hierarchical(path: &'static str) -> Self {
        Self {
            path,
            hierarchical: true,
            compact: false,
        }
    }

    /// A field of compact reports only.
    const fn compact(path: &'static str) -> Self {
        Self {
            path,
            hierarchical: false,
            compact: true,
        }
    }

    /// Whether a report in `mode` holds the field.
    #[must_use]
    pub const fn is_in(
        self,
        mode: ReportMode,
    ) -> bool {
        match mode {
            ReportMode::Hierarchical => self.hierarchical,
            ReportMode::Compact => self.compact,
        }
    }
}

/// Every field of the JSON format, by its path, in the order the report writes
/// the members of each object ("Observation report fields").
///
/// An object holds only some of its fields when its kind says so: an outcome has
/// `code`, `signal` or `error`, a process's `exit` has `code` or `signal`, and a
/// connection has `address`, `protocol` and `hosts`, `path` or `name`. Every
/// other field is always present, `null` when it has no value; so is a
/// command's `denial`, whose object always holds all of its fields.
pub const JSON_FIELDS: &[JsonField] = &[
    JsonField::both("format"),
    JsonField::both("version"),
    JsonField::both("mode"),
    JsonField::both("complete"),
    JsonField::both("totals"),
    JsonField::both("totals.commands"),
    JsonField::both("totals.cached"),
    JsonField::both("totals.processes"),
    JsonField::both("totals.programs"),
    JsonField::both("totals.paths"),
    JsonField::both("totals.connections"),
    JsonField::both("totals.kinds"),
    JsonField::both("totals.kinds.read"),
    JsonField::both("totals.kinds.probe"),
    JsonField::both("totals.kinds.list"),
    JsonField::both("totals.kinds.write"),
    JsonField::both("totals.kinds.exec"),
    JsonField::both("totals.kinds.xattr"),
    JsonField::both("commands"),
    JsonField::both("commands[].argv"),
    JsonField::both("commands[].program"),
    JsonField::both("commands[].cwd"),
    JsonField::both("commands[].cached"),
    JsonField::both("commands[].outcome"),
    JsonField::both("commands[].outcome.kind"),
    JsonField::both("commands[].outcome.code"),
    JsonField::both("commands[].outcome.signal"),
    JsonField::both("commands[].outcome.error"),
    JsonField::both("commands[].complete"),
    JsonField::both("commands[].denial"),
    JsonField::both("commands[].denial.system_call"),
    JsonField::both("commands[].denial.protocol"),
    JsonField::both("commands[].denial.address"),
    JsonField::both("commands[].denial.port"),
    JsonField::both("commands[].denial.hosts"),
    JsonField::both("commands[].denial.peer_address"),
    JsonField::both("commands[].denial.peer_port"),
    JsonField::both("commands[].denial.program"),
    JsonField::both("commands[].denial.pid"),
    JsonField::hierarchical("commands[].denial.process"),
    JsonField::both("commands[].denial.reason"),
    JsonField::both("commands[].denial.detail"),
    JsonField::both("commands[].incomplete"),
    JsonField::both("commands[].incomplete[].kind"),
    JsonField::both("commands[].incomplete[].detail"),
    JsonField::both("commands[].incomplete[].number"),
    JsonField::hierarchical("commands[].incomplete[].process"),
    JsonField::both("commands[].changed_inputs"),
    JsonField::both("commands[].changed_inputs[].path"),
    JsonField::both("commands[].changed_inputs[].kind"),
    JsonField::both("commands[].changed_inputs[].kinds"),
    JsonField::both("commands[].changed_inputs[].change"),
    JsonField::both("commands[].changed_inputs[].detail"),
    JsonField::both("commands[].changed_inputs[].fields"),
    JsonField::both("commands[].changed_inputs[].fields[].name"),
    JsonField::both("commands[].changed_inputs[].fields[].old"),
    JsonField::both("commands[].changed_inputs[].fields[].new"),
    JsonField::both("commands[].changed_inputs[].added"),
    JsonField::both("commands[].changed_inputs[].removed"),
    JsonField::both("commands[].changed_inputs[].retyped"),
    JsonField::both("commands[].changed_inputs[].writer"),
    JsonField::both("commands[].changed_inputs[].self_inflicted"),
    JsonField::both("commands[].lookups"),
    JsonField::both("commands[].lookups[].name"),
    JsonField::both("commands[].lookups[].count"),
    JsonField::both("commands[].lookups[].addresses"),
    JsonField::both("commands[].lookups[].result"),
    JsonField::both("commands[].lookups[].reason"),
    JsonField::both("commands[].lookups_omitted"),
    JsonField::both("commands[].refusals"),
    JsonField::both("commands[].refusals[].kind"),
    JsonField::both("commands[].refusals[].target"),
    JsonField::both("commands[].refusals[].resolved"),
    JsonField::hierarchical("commands[].processes"),
    JsonField::hierarchical("commands[].processes[].id"),
    JsonField::hierarchical("commands[].processes[].pid"),
    JsonField::hierarchical("commands[].processes[].parent"),
    JsonField::hierarchical("commands[].processes[].exit"),
    JsonField::hierarchical("commands[].processes[].exit.kind"),
    JsonField::hierarchical("commands[].processes[].exit.code"),
    JsonField::hierarchical("commands[].processes[].exit.signal"),
    JsonField::hierarchical("commands[].processes[].programs"),
    JsonField::hierarchical("commands[].processes[].programs[].path"),
    JsonField::hierarchical("commands[].processes[].programs[].args"),
    JsonField::hierarchical("commands[].processes[].programs[].inherited"),
    JsonField::hierarchical("commands[].processes[].programs[].observations"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].path"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.read"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.probe"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.list"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.write"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.exec"),
    JsonField::hierarchical("commands[].processes[].programs[].observations[].access.xattr"),
    JsonField::hierarchical("commands[].processes[].programs[].connections"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].kind"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].address"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].protocol"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].hosts"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].path"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].resolved"),
    JsonField::hierarchical("commands[].processes[].programs[].connections[].name"),
    JsonField::both("task_program"),
    JsonField::both("task_program.task"),
    JsonField::hierarchical("task_program.observations"),
    JsonField::hierarchical("task_program.observations[].path"),
    JsonField::hierarchical("task_program.observations[].access"),
    JsonField::hierarchical("task_program.observations[].access.read"),
    JsonField::hierarchical("task_program.observations[].access.probe"),
    JsonField::hierarchical("task_program.observations[].access.list"),
    JsonField::hierarchical("task_program.observations[].access.write"),
    JsonField::hierarchical("task_program.observations[].access.exec"),
    JsonField::hierarchical("task_program.observations[].access.xattr"),
    JsonField::both("fetches"),
    JsonField::both("fetches[].url"),
    JsonField::both("fetches[].kind"),
    JsonField::both("fetches[].decision"),
    JsonField::both("fetches[].old_revision"),
    JsonField::both("fetches[].new_revision"),
    JsonField::both("fetches[].age"),
    JsonField::both("fetches[].error"),
    JsonField::both("fetches[].stale"),
    JsonField::both("fetches[].written"),
    JsonField::both("fetches[].removed"),
    JsonField::both("fetches[].adopted"),
    JsonField::compact("observations"),
    JsonField::compact("observations[].path"),
    JsonField::compact("observations[].access"),
    JsonField::compact("observations[].access.read"),
    JsonField::compact("observations[].access.probe"),
    JsonField::compact("observations[].access.list"),
    JsonField::compact("observations[].access.write"),
    JsonField::compact("observations[].access.exec"),
    JsonField::compact("observations[].access.xattr"),
    JsonField::compact("connections"),
    JsonField::compact("connections[].kind"),
    JsonField::compact("connections[].address"),
    JsonField::compact("connections[].protocol"),
    JsonField::compact("connections[].hosts"),
    JsonField::compact("connections[].path"),
    JsonField::compact("connections[].resolved"),
    JsonField::compact("connections[].name"),
];

/// How a command ended, or why it did not run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CommandOutcome {
    /// The command exited with this exit code: `exited`, with `code`.
    Exited(i32),
    /// A signal with this number killed the command: `signaled`, with `signal`.
    Signaled(i32),
    /// The program was not found: `not_found`, with `error`.
    NotFound(String),
    /// The program was found but cannot be run: `not_executable`, with `error`.
    NotExecutable(String),
    /// The program could not be started for another reason: `start_failed`, with
    /// `error`.
    StartFailed(String),
    /// Kizz or its tracer failed: `failed`, with `error`. The command's trace is
    /// then incomplete, with a `tracer_failed` reason.
    Failed(String),
}

impl CommandOutcome {
    /// The outcome of a command that ended as `termination` says.
    #[must_use]
    pub const fn from_termination(termination: Termination) -> Self {
        match termination {
            Termination::Exited(code) => Self::Exited(code),
            Termination::Signaled(signal) => Self::Signaled(signal),
        }
    }

    /// The outcome of a request that failed with `error`, whose message it keeps.
    #[must_use]
    pub fn from_error(error: &TraceError) -> Self {
        let message = error.to_string();
        match error {
            TraceError::ProgramNotFound { .. } => Self::NotFound(message),
            TraceError::ProgramNotExecutable { .. } => Self::NotExecutable(message),
            TraceError::StartFailed { .. } => Self::StartFailed(message),
            TraceError::Tracer { .. } => Self::Failed(message),
        }
    }

    /// The outcome's `kind`, as JSON names it, such as `not_found`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Exited(_) => "exited",
            Self::Signaled(_) => "signaled",
            Self::NotFound(_) => "not_found",
            Self::NotExecutable(_) => "not_executable",
            Self::StartFailed(_) => "start_failed",
            Self::Failed(_) => "failed",
        }
    }

    /// The outcome as text shows it, such as `exited with 0` or
    /// `not found: MESSAGE`, with the message escaped as [`escape_text`] escapes
    /// it.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Exited(code) => format!("exited with {code}"),
            Self::Signaled(signal) => format!("signaled with {signal}"),
            Self::NotFound(error) => format!("not found: {}", escape_text(error)),
            Self::NotExecutable(error) => format!("not executable: {}", escape_text(error)),
            Self::StartFailed(error) => format!("start failed: {}", escape_text(error)),
            Self::Failed(error) => format!("failed: {}", escape_text(error)),
        }
    }
}

/// What happened to one command of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Execution {
    /// The result came from the cache, so nothing was traced.
    Cached {
        /// How the cached run ended.
        outcome: CommandOutcome,
    },
    /// The command ran, or kizz tried to run it.
    Ran {
        /// How it ended, or why it did not run.
        outcome: CommandOutcome,
        /// The tracer's process tree, or `None` when kizz started no process, as
        /// when the lookup found no program or the tracer failed before the start.
        tree: Option<ProcessTree>,
        /// Every location that the program lookup checked, with its outcome.
        lookup: Observations,
        /// The names that the command looked up through its intercepted DNS, as
        /// its decider recorded them, or `None` when it looked nothing up or
        /// none was intercepted: live from the run, like the step record's.
        lookups: Option<LookupsRecord>,
    },
}

/// One command, as the report receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInput {
    /// The arguments, starting with the program as given.
    pub argv: Vec<OsString>,
    /// The absolute path of the program, or `None` when the lookup found none.
    pub program: Option<AbsolutePath>,
    /// The working directory.
    pub cwd: AbsolutePath,
    /// What happened to the command.
    pub execution: Execution,
}

/// The task program's own accesses, as the report of `kizz run` receives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProgramInput {
    /// The task, as output names it.
    pub task: String,
    /// The paths that the task program touched, with their kinds and outcomes.
    pub observations: Observations,
}

/// The kind of a reason that a command was traced incompletely, in the order
/// the report sorts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReasonKind {
    /// A system call through a non-native interface.
    NonNativeSystemCall,
    /// A system call that kizz cannot trace.
    UntraceableSystemCall,
    /// A system call that the tracer does not know.
    UnknownSystemCall,
    /// The tracer itself failed.
    TracerFailed,
    /// Any other reason that the tracer reported.
    Other,
}

impl ReasonKind {
    /// The kind as JSON names it, such as `unknown_system_call`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NonNativeSystemCall => "non_native_system_call",
            Self::UntraceableSystemCall => "untraceable_system_call",
            Self::UnknownSystemCall => "unknown_system_call",
            Self::TracerFailed => "tracer_failed",
            Self::Other => "other",
        }
    }

    /// The kind as text shows it, such as `unknown system call`.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::NonNativeSystemCall => "non-native system call",
            Self::UntraceableSystemCall => "untraceable system call",
            Self::UnknownSystemCall => "unknown system call",
            Self::TracerFailed => "tracer failed",
            Self::Other => "other",
        }
    }
}

/// One reason that a command was traced incompletely.
///
/// Reasons sort by their process, then kind, number and detail.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reason {
    /// The process that caused it, by its number in the report.
    pub process: Option<u32>,
    /// What kind of reason it is.
    pub kind: ReasonKind,
    /// The number of an unknown system call, and `None` for other kinds.
    pub number: Option<u32>,
    /// What the reason is about.
    pub detail: String,
}

impl Reason {
    /// The reason of `reason`, which the tracer reported for `process`.
    fn of_tracer(
        reason: IncompleteReason,
        process: u32,
    ) -> Self {
        let (kind, detail) = match reason {
            IncompleteReason::NonNativeSystemCall { detail } => {
                (ReasonKind::NonNativeSystemCall, detail)
            },
            IncompleteReason::UntraceableSystemCall { detail } => {
                (ReasonKind::UntraceableSystemCall, detail)
            },
            IncompleteReason::Other { detail } => (ReasonKind::Other, detail),
        };
        Self {
            process: Some(process),
            kind,
            number: None,
            detail,
        }
    }

    /// The reason for the unknown system call `number` of `process`.
    fn unknown(
        number: u32,
        process: u32,
    ) -> Self {
        Self {
            process: Some(process),
            kind: ReasonKind::UnknownSystemCall,
            number: Some(number),
            detail: format!("the tracer does not know system call {number}"),
        }
    }
}

/// One program of a process in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportProgram {
    /// The path of the program, or for a placeholder process the name that kizz
    /// looked up.
    pub path: PathBuf,
    /// The arguments that the program received, starting with its `argv[0]`.
    pub args: Vec<OsString>,
    /// Whether the process runs the program because its creator ran it.
    pub inherited: bool,
    /// The paths that the program touched, with their kinds and outcomes.
    pub observations: Observations,
    /// The connections that the program made.
    pub connections: BTreeSet<Connection>,
}

impl ReportProgram {
    /// The program named `path` with `args`, to which nothing is attributed.
    fn named(
        path: PathBuf,
        args: Vec<OsString>,
    ) -> Self {
        Self {
            path,
            args,
            inherited: false,
            observations: Observations::new(),
            connections: BTreeSet::new(),
        }
    }

    /// The placeholder program of a command that started no process: the name
    /// that kizz looked up, `argv[0]`, with the arguments.
    fn looked_up(argv: &[OsString]) -> Self {
        let name = argv.first().map_or_default(PathBuf::from);
        Self::named(name, argv.to_vec())
    }
}

/// One process of a command in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportProcess {
    /// Its number, unique in the report, counting from 1 across every command.
    pub id: u32,
    /// Its process ID, or `None` when kizz started no process or none is known.
    pub pid: Option<u32>,
    /// The number of the process that created it, or `None`.
    pub parent: Option<u32>,
    /// How it ended, or `None` when the tracer did not see it end.
    pub exit: Option<Termination>,
    /// Its programs, in order.
    pub programs: Vec<ReportProgram>,
}

/// The network call of a command that the tracer denied, as the report shows it.
///
/// The data is live: it comes from the run's process tree and the names that
/// the command looked up, and is never read from or written to the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportDenial {
    /// The process that made the call, by its number in the report.
    pub process: u32,
    /// The denial, as the tracer reported it.
    pub denial: NetworkDenial,
    /// The names that the command looked up and that answered the address of
    /// the destination, sorted; empty when none did or the destination is
    /// unknown.
    pub hosts: Vec<String>,
}

impl ReportDenial {
    /// The denial as text shows it, on one line, such as `connect to
    /// 127.0.0.1:9 by /usr/bin/curl (process 42): not allowed`, as
    /// [`denial_text`] writes it with its names, escaped as [`escape_text`]
    /// escapes it.
    #[must_use]
    pub fn text(&self) -> String {
        escape_text(&denial_text(&self.denial, &self.hosts))
    }
}

/// `denial` on one line, as [`NetworkDenial`] displays it, with `hosts`, the
/// names looked up that answered the address of its destination, in
/// parentheses after the destination when there are any, such as `connect to
/// TCP 140.82.112.3:22 (github.com) by /usr/bin/ssh (process 42): not
/// allowed`, as `kizz why` names a connection.
#[must_use]
pub fn denial_text(
    denial: &NetworkDenial,
    hosts: &[String],
) -> String {
    let text = denial.to_string();
    match denial.destination {
        Some(destination) if !hosts.is_empty() => {
            let address = destination.to_string();
            text.replacen(&address, &format!("{address} ({})", hosts.join(", ")), 1)
        },
        _ => text,
    }
}

/// The names of `lookups` that answered `address`, in the order of the
/// record, which is sorted by name, each once; an IPv4 address and the same
/// address mapped into IPv6 are one. A name past the cap of the record is not
/// kept, so an address that only such a name answered has none.
#[must_use]
pub fn looked_up_hosts(
    lookups: &[NameLookup],
    address: IpAddr,
) -> Vec<String> {
    let mut hosts: Vec<String> = lookups
        .iter()
        .filter(|looked_up| {
            looked_up
                .addresses
                .iter()
                .any(|answered| answered.0.to_canonical() == address.to_canonical())
        })
        .map(|looked_up| looked_up.name.clone())
        .collect();
    hosts.dedup();
    hosts
}

/// The name of the soft refusal `kind` in JSON, such as `encrypted_dns`.
const fn refusal_kind_name(kind: RefusalKind) -> &'static str {
    match kind {
        RefusalKind::ResolverSocket => "resolver_socket",
        RefusalKind::UnixSocket => "unix_socket",
        RefusalKind::EncryptedDns => "encrypted_dns",
        RefusalKind::NoEndpoint => "no_endpoint",
        RefusalKind::MemoryNotWritten => "memory_not_written",
    }
}

/// The name of the refusal reason of a looked-up name in JSON, such as
/// `network_false`.
const fn lookup_reason_name(reason: LookupRefusal) -> &'static str {
    match reason {
        LookupRefusal::Unlisted => "unlisted",
        LookupRefusal::NetworkFalse => "network_false",
        LookupRefusal::NotAnAllowedDnsServer => "not_an_allowed_dns_server",
    }
}

/// The name of `protocol` in JSON: `tcp`, `udp`, or `protocol` and the kernel's
/// number, such as `protocol 132`.
fn protocol_name(protocol: Protocol) -> String {
    match protocol {
        Protocol::Tcp => "tcp".to_owned(),
        Protocol::Udp => "udp".to_owned(),
        Protocol::Other(number) => format!("protocol {number}"),
    }
}

/// The name of `reason` in JSON, such as `not_allowed`, and its detail, if it
/// has one.
fn denial_reason(reason: &DenialReason) -> (&'static str, Option<&str>) {
    match reason {
        DenialReason::NotAllowed => ("not_allowed", None),
        DenialReason::NonNativeCall { detail } => ("non_native_call", Some(detail.as_str())),
        DenialReason::UnreadDestination { detail } => ("unread_destination", Some(detail.as_str())),
        DenialReason::UnspecifiedFamily => ("unspecified_family", None),
        DenialReason::UninspectableSocket { detail } => {
            ("uninspectable_socket", Some(detail.as_str()))
        },
        DenialReason::PeerMismatch => ("peer_mismatch", None),
        DenialReason::RedirectChanged => ("redirect_changed", None),
    }
}

/// One command of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportCommand {
    /// The arguments, starting with the program as given.
    pub argv: Vec<OsString>,
    /// The absolute path of the program, or `None` when the lookup found none.
    pub program: Option<AbsolutePath>,
    /// The working directory.
    pub cwd: AbsolutePath,
    /// Whether the result came from the cache.
    pub cached: bool,
    /// How it ended, or why it did not run.
    pub outcome: CommandOutcome,
    /// The network call that the tracer denied, which killed the command, or
    /// `None` when it denied none; always `None` for a cached command.
    pub denial: Option<ReportDenial>,
    /// Every reason that it was traced incompletely, sorted, each once.
    pub incomplete: Vec<Reason>,
    /// Its processes, in the order they started; none for a cached command.
    pub processes: Vec<ReportProcess>,
    /// The changed inputs that made it run, in the order of its reasons; none for
    /// a cached command, for one that ran for another reason, and under
    /// `kizz execute`, which has no cache.
    pub changed_inputs: Vec<InputFacts>,
    /// The names that it looked up through its intercepted DNS, sorted by name,
    /// up to the cap of its record; none for a cached command. Live data.
    pub lookups: Vec<NameLookup>,
    /// The lookups of names past the cap, which the record does not keep; 0
    /// for a command under the cap and for a cached command.
    pub lookups_omitted: u64,
    /// The calls of its programs that the tracer refused softly, sorted, each
    /// once; none for a cached command. Live data: the step record keeps only
    /// the Unix sockets that its `sockets` policy refused, which `kizz why` lists.
    pub refusals: BTreeSet<SoftRefusal>,
}

impl ReportCommand {
    /// Whether the command was traced completely, or `None` when it came from the
    /// cache.
    #[must_use]
    pub const fn complete(&self) -> Option<bool> {
        if self.cached {
            None
        } else {
            Some(self.incomplete.is_empty())
        }
    }

    /// The command of `input`, whose processes are numbered from `next_id`, which
    /// moves past them.
    fn build(
        input: CommandInput,
        next_id: &mut u32,
    ) -> Self {
        let CommandInput {
            argv,
            program,
            cwd,
            execution,
        } = input;
        let (outcome, tree, lookup, lookups) = match execution {
            Execution::Cached { outcome } => {
                return Self {
                    argv,
                    program,
                    cwd,
                    cached: true,
                    outcome,
                    denial: None,
                    incomplete: Vec::new(),
                    processes: Vec::new(),
                    changed_inputs: Vec::new(),
                    lookups: Vec::new(),
                    lookups_omitted: 0,
                    refusals: BTreeSet::new(),
                };
            },
            Execution::Ran {
                outcome,
                tree,
                lookup,
                lookups,
            } => (outcome, tree, lookup, lookups),
        };
        let LookupsRecord {
            names: mut lookups,
            omitted: lookups_omitted,
        } = lookups.unwrap_or_default();
        lookups.sort_by(|left, right| left.name.cmp(&right.name));
        let mut refusals = BTreeSet::new();
        let (mut processes, mut incomplete, mut denial) =
            renumber(tree.unwrap_or_default(), next_id, &mut refusals);
        if let Some(denial) = &mut denial {
            denial.hosts = denial
                .denial
                .destination
                .map_or_default(|destination| looked_up_hosts(&lookups, destination.ip()));
        }
        if processes.is_empty() {
            processes.push(ReportProcess {
                id: take_id(next_id),
                pid: None,
                parent: None,
                exit: None,
                programs: Vec::new(),
            });
        }
        let first_id = processes.first().map(|process| process.id);
        if let Some(first) = processes.first_mut() {
            if first.programs.is_empty() {
                first.programs.push(ReportProgram::looked_up(&argv));
            }
            if let Some(program) = first.programs.first_mut() {
                program.observations.merge(&lookup);
            }
        }
        if let CommandOutcome::Failed(message) = &outcome {
            incomplete.push(Reason {
                process: first_id,
                kind: ReasonKind::TracerFailed,
                number: None,
                detail: message.clone(),
            });
        }
        incomplete.sort();
        incomplete.dedup();
        Self {
            argv,
            program,
            cwd,
            cached: false,
            outcome,
            denial,
            incomplete,
            processes,
            changed_inputs: Vec::new(),
            lookups,
            lookups_omitted,
            refusals,
        }
    }
}

/// The names of `lookups` that answered the address of `connection`, an IP
/// connection, as [`looked_up_hosts`] gives them; none for a Unix socket.
fn connection_hosts(
    lookups: &[NameLookup],
    connection: &Connection,
) -> Vec<String> {
    match connection {
        Connection::Ip(address, _) => looked_up_hosts(lookups, address.ip()),
        Connection::UnixPath(..) | Connection::UnixAbstract(_) => Vec::new(),
    }
}

/// The next process number of the report, moving `next_id` past it.
fn take_id(next_id: &mut u32) -> u32 {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    id
}

/// The processes of `tree` in their start order, the order of the tracer's
/// numbers, numbered from `next_id`, with their parents renumbered, every
/// reason that their programs made the trace incomplete, and the first network
/// denial of their programs in that order, if any, adding the soft refusals of
/// their programs to `refusals`.
fn renumber(
    tree: ProcessTree,
    next_id: &mut u32,
    refusals: &mut BTreeSet<SoftRefusal>,
) -> (Vec<ReportProcess>, Vec<Reason>, Option<ReportDenial>) {
    let mut processes = tree.processes;
    processes.sort_by_key(|process| process.number);
    let mut ids = BTreeMap::new();
    let numbered: Vec<_> = processes
        .into_iter()
        .map(|process| {
            let id = take_id(next_id);
            ids.entry(process.number).or_insert(id);
            (id, process)
        })
        .collect();
    let mut reasons = Vec::new();
    let mut denial = None;
    let renumbered = numbered
        .into_iter()
        .map(|(id, process)| {
            let programs = process
                .programs
                .into_iter()
                .map(|program| {
                    refusals.extend(program.refusals.iter().cloned());
                    report_program(program, id, &mut reasons, &mut denial)
                })
                .collect();
            ReportProcess {
                id,
                pid: process.pid,
                parent: process.parent.and_then(|parent| ids.get(&parent).copied()),
                exit: process.status,
                programs,
            }
        })
        .collect();
    (renumbered, reasons, denial)
}

/// The report's program of `program`, which the process numbered `process` ran,
/// adding each reason that it made the trace incomplete to `reasons`, and its
/// network denial to `denial` unless `denial` already holds one.
fn report_program(
    program: Program,
    process: u32,
    reasons: &mut Vec<Reason>,
    denial: &mut Option<ReportDenial>,
) -> ReportProgram {
    let Program {
        path,
        args,
        inherited,
        observations,
        connections,
        refusals: _,
        unknown_system_calls,
        incomplete,
        denial: denied,
    } = program;
    if denial.is_none() {
        *denial = denied.map(|denied| {
            ReportDenial {
                process,
                denial: denied,
                hosts: Vec::new(),
            }
        });
    }
    reasons.extend(
        incomplete
            .into_iter()
            .map(|reason| Reason::of_tracer(reason, process)),
    );
    reasons.extend(
        unknown_system_calls
            .into_iter()
            .map(|number| Reason::unknown(number, process)),
    );
    ReportProgram {
        path: path.into_path_buf(),
        args,
        inherited,
        observations,
        connections,
    }
}

/// The task program of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportTaskProgram {
    /// The task, as output names it.
    pub task: String,
    /// The paths that the task program touched, with their kinds and outcomes.
    pub observations: Observations,
}

/// The totals of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Totals {
    /// The commands.
    pub commands: usize,
    /// The commands that came from the cache.
    pub cached: usize,
    /// The processes of every command, placeholder processes included.
    pub processes: usize,
    /// The programs of every process that are not inherited.
    pub programs: usize,
    /// The paths of the report, each once.
    pub paths: usize,
    /// The connections of the report, each once.
    pub connections: usize,
    /// The paths of each access kind, every kind listed.
    pub kinds: BTreeMap<AccessKind, usize>,
}

impl Totals {
    /// The totals of `commands`, whose combined observations and connections,
    /// with the task program's, are `observations` and `connections`.
    fn count(
        commands: &[ReportCommand],
        observations: &Observations,
        connections: &BTreeSet<Connection>,
    ) -> Self {
        let mut totals = Self {
            commands: commands.len(),
            cached: 0,
            processes: 0,
            programs: 0,
            paths: observations.len(),
            connections: connections.len(),
            kinds: AccessKind::ALL.iter().map(|kind| (*kind, 0)).collect(),
        };
        for command in commands {
            if command.cached {
                totals.cached = totals.cached.saturating_add(1);
            }
            for process in &command.processes {
                totals.processes = totals.processes.saturating_add(1);
                for program in &process.programs {
                    if !program.inherited {
                        totals.programs = totals.programs.saturating_add(1);
                    }
                }
            }
        }
        for (_, kinds) in observations {
            for kind in kinds.keys() {
                let count = totals.kinds.entry(*kind).or_default();
                *count = count.saturating_add(1);
            }
        }
        totals
    }

    /// The number of paths of `kind`.
    #[must_use]
    pub fn kind(
        &self,
        kind: AccessKind,
    ) -> usize {
        self.kinds.get(&kind).copied().unwrap_or_default()
    }
}

/// The names that answered the address of each IP connection that has any,
/// sorted, each once.
pub type Hosts = BTreeMap<Connection, Vec<String>>;

/// The names of `lookups` that answered each connection of `connections` that
/// any of them answered.
fn program_hosts(
    lookups: &[NameLookup],
    connections: &BTreeSet<Connection>,
) -> Hosts {
    connections
        .iter()
        .filter_map(|connection| {
            let hosts = connection_hosts(lookups, connection);
            (!hosts.is_empty()).then(|| (connection.clone(), hosts))
        })
        .collect()
}

/// Add the names of `more` to those of `hosts`, keeping each list sorted and
/// each name once.
fn merge_hosts(
    hosts: &mut Hosts,
    more: Hosts,
) {
    for (connection, names) in more {
        let list = hosts.entry(connection).or_default();
        list.extend(names);
        list.sort();
        list.dedup();
    }
}

/// An observation report: its commands in the order they ran, the task program,
/// every observation and connection combined, and the totals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The commands, in the order they ran.
    pub commands: Vec<ReportCommand>,
    /// The task program's own accesses, for `kizz run`.
    pub task_program: Option<ReportTaskProgram>,
    /// The task's fetches, remote modules included, in the order its program made
    /// them, for `kizz run`.
    pub fetches: Option<Vec<FetchExplanation>>,
    /// Every observation of every program of every command and of the task
    /// program, combined.
    pub observations: Observations,
    /// Every connection of every program, combined.
    pub connections: BTreeSet<Connection>,
    /// The names that answered the address of each IP connection of
    /// `connections`, combined over the commands that made it, each looked up
    /// by the command that made the connection; a connection that no name
    /// answered is not listed.
    pub hosts: Hosts,
    /// The totals.
    pub totals: Totals,
}

impl Report {
    /// The report of `commands`, in the order they ran, and of the task program's
    /// own accesses, if any.
    #[must_use]
    pub fn new(
        commands: Vec<CommandInput>,
        task_program: Option<TaskProgramInput>,
    ) -> Self {
        let mut next_id = 1;
        let commands: Vec<ReportCommand> = commands
            .into_iter()
            .map(|command| ReportCommand::build(command, &mut next_id))
            .collect();
        let task_program = task_program.map(|input| {
            ReportTaskProgram {
                task: input.task,
                observations: input.observations,
            }
        });
        let mut observations = Observations::new();
        let mut connections = BTreeSet::new();
        let mut hosts = Hosts::new();
        for command in &commands {
            for process in &command.processes {
                for program in &process.programs {
                    observations.merge(&program.observations);
                    connections.extend(program.connections.iter().cloned());
                    merge_hosts(
                        &mut hosts,
                        program_hosts(&command.lookups, &program.connections),
                    );
                }
            }
        }
        if let Some(task_program) = &task_program {
            observations.merge(&task_program.observations);
        }
        let totals = Totals::count(&commands, &observations, &connections);
        Self {
            commands,
            task_program,
            fetches: None,
            observations,
            connections,
            hosts,
            totals,
        }
    }

    /// The report with the task's fetches `fetches`, remote modules included, in
    /// the order its program made them, as `kizz run` reports them.
    #[must_use]
    pub fn with_fetches(
        mut self,
        fetches: Vec<FetchExplanation>,
    ) -> Self {
        self.fetches = Some(fetches);
        self
    }

    /// The report with the changed inputs `inputs` of its commands, the first list
    /// for the first command, in order, as `kizz run` reports them; a command
    /// without a list keeps none.
    #[must_use]
    pub fn with_changed_inputs(
        mut self,
        inputs: Vec<Vec<InputFacts>>,
    ) -> Self {
        for (command, inputs) in self.commands.iter_mut().zip(inputs) {
            command.changed_inputs = inputs;
        }
        self
    }

    /// Whether every command that ran was traced completely; cached commands do
    /// not count.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.commands
            .iter()
            .all(|command| command.complete() != Some(false))
    }

    /// The report in `format` and `mode`.
    #[must_use]
    pub fn render(
        &self,
        format: ReportFormat,
        mode: ReportMode,
    ) -> String {
        match format {
            ReportFormat::Text => self.text(mode),
            ReportFormat::Json => self.json(mode),
        }
    }

    /// The report as text, in `mode`: a header with the completeness and the
    /// totals, each command with its processes in a hierarchical report, the task
    /// program, and in a compact report every observation and connection once.
    #[must_use]
    pub fn text(
        &self,
        mode: ReportMode,
    ) -> String {
        let mut blocks = vec![self.text_header(mode)];
        for (index, command) in self.commands.iter().enumerate() {
            blocks.push(text_command(index.saturating_add(1), command, mode));
        }
        if let Some(task_program) = &self.task_program {
            let mut block = format!("task program: {}\n", escape_text(&task_program.task));
            if mode == ReportMode::Hierarchical {
                text_groups(&mut block, &task_program.observations, None, 1);
            }
            blocks.push(block);
        }
        // The text block is left out when the task made no fetch; JSON still has
        // `fetches: []`.
        if let Some(fetches) = self.fetches.as_ref().filter(|fetches| !fetches.is_empty()) {
            blocks.push(text_fetches(fetches));
        }
        if mode == ReportMode::Compact {
            let mut block = String::new();
            text_groups(
                &mut block,
                &self.observations,
                Some((&self.connections, &self.hosts)),
                0,
            );
            if !block.is_empty() {
                blocks.push(block);
            }
        }
        blocks.join("\n")
    }

    /// The header of the text report.
    fn text_header(
        &self,
        mode: ReportMode,
    ) -> String {
        let totals = &self.totals;
        let kinds: Vec<String> = AccessKind::ALL
            .iter()
            .map(|kind| format!("{} {}", kind.name(), totals.kind(*kind)))
            .collect();
        format!(
            "kizz observation report, version {VERSION}, {}\ntrace: {}\ntotals: commands {}, cached \
             {}, processes {}, programs {}, paths {}, connections {}\npaths by access: {}\n",
            mode.name(),
            if self.complete() {
                "complete"
            } else {
                "incomplete"
            },
            totals.commands,
            totals.cached,
            totals.processes,
            totals.programs,
            totals.paths,
            totals.connections,
            kinds.join(", ")
        )
    }

    /// The report as JSON, in `mode`, indented by two spaces and ending with a
    /// newline.
    #[must_use]
    pub fn json(
        &self,
        mode: ReportMode,
    ) -> String {
        let totals = &self.totals;
        let kinds = AccessKind::ALL
            .iter()
            .map(|kind| (kind.name(), Json::count(totals.kind(*kind))))
            .collect();
        let mut members = vec![
            ("format", Json::text(FORMAT)),
            ("version", Json::Number(VERSION.to_string())),
            ("mode", Json::text(mode.name())),
            ("complete", Json::Bool(self.complete())),
            (
                "totals",
                Json::Object(vec![
                    ("commands", Json::count(totals.commands)),
                    ("cached", Json::count(totals.cached)),
                    ("processes", Json::count(totals.processes)),
                    ("programs", Json::count(totals.programs)),
                    ("paths", Json::count(totals.paths)),
                    ("connections", Json::count(totals.connections)),
                    ("kinds", Json::Object(kinds)),
                ]),
            ),
            (
                "commands",
                Json::Array(
                    self.commands
                        .iter()
                        .map(|command| json_command(command, mode))
                        .collect(),
                ),
            ),
            (
                "task_program",
                self.task_program
                    .as_ref()
                    .map_or(Json::Null, |task_program| {
                        let mut members = vec![("task", Json::text(&task_program.task))];
                        if mode == ReportMode::Hierarchical {
                            members.push((
                                "observations",
                                json_observations(&task_program.observations),
                            ));
                        }
                        Json::Object(members)
                    }),
            ),
            (
                "fetches",
                self.fetches.as_ref().map_or(Json::Null, |fetches| {
                    Json::Array(fetches.iter().map(json_fetch).collect())
                }),
            ),
        ];
        if mode == ReportMode::Compact {
            members.push(("observations", json_observations(&self.observations)));
            members.push((
                "connections",
                json_connections(&self.connections, &self.hosts),
            ));
        }
        let mut text = String::new();
        Json::Object(members).write(&mut text, 0);
        text.push('\n');
        text
    }
}

/// `text` as it appears in a report: each sequence that is not valid UTF-8
/// replaced by U+FFFD.
fn lossy(text: &OsStr) -> String {
    text.to_string_lossy().into_owned()
}

/// `path` as it appears in a report, as [`lossy`] makes it.
fn lossy_path(path: &Path) -> String {
    lossy(path.as_os_str())
}

/// `text` as a text report shows it: a backslash as `\\`, a newline as `\n`, a tab
/// as `\t`, a carriage return as `\r`, every other control character, U+0000
/// through U+001F and U+007F through U+009F, and the separators U+2028 and U+2029
/// as `\u{`, the code in lowercase hexadecimal without leading zeros, and `}`, as
/// [`char::escape_unicode`] writes it, and every other character as it is.
///
/// So no string breaks its line, and since the backslash is escaped too, each
/// escape reads one way and two different strings never give the same text.
#[must_use]
pub fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            other if other.is_control() || matches!(other, '\u{2028}' | '\u{2029}') => {
                escaped.extend(other.escape_unicode());
            },
            other => escaped.push(other),
        }
    }
    escaped
}

/// `path` as a text report shows it: as [`lossy`] makes it, then escaped as
/// [`escape_text`] escapes it.
fn text_path(path: &Path) -> String {
    escape_text(&lossy_path(path))
}

/// Whether `word` reads the same to a POSIX shell without quotes: it is not empty
/// and holds only letters, digits and `-_./=:,+@%^`.
fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_./=:,+@%^".contains(character))
}

/// `args` as text shows them: separated by spaces, each escaped as
/// [`escape_text`] escapes it, then quoted for a POSIX shell when it is empty or
/// holds another character than [`is_plain_word`] allows, so an argument with an
/// escape is always quoted.
fn shell_words(args: &[OsString]) -> String {
    let words: Vec<String> = args
        .iter()
        .map(|arg| {
            let word = escape_text(&lossy(arg));
            if is_plain_word(&word) {
                word
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect();
    words.join(" ")
}

/// `head`, followed by `: ` and the arguments when there are any.
fn with_args(
    head: String,
    args: &[OsString],
) -> String {
    if args.is_empty() {
        head
    } else {
        format!("{head}: {}", shell_words(args))
    }
}

/// Append `depth` levels of two-space indentation to `text`.
fn indent(
    text: &mut String,
    depth: usize,
) {
    for _ in 0..depth {
        text.push_str("  ");
    }
}

/// Append `content`, indented `depth` levels, and a newline to `text`.
fn line(
    text: &mut String,
    depth: usize,
    content: &str,
) {
    indent(text, depth);
    text.push_str(content);
    text.push('\n');
}

/// `outcomes`, separated by `, `, in their order, each escaped as [`escape_text`]
/// escapes it.
fn outcome_list<'a>(outcomes: impl Iterator<Item = &'a Outcome>) -> String {
    let outcomes: Vec<String> = outcomes
        .map(|outcome| escape_text(&outcome.to_string()))
        .collect();
    outcomes.join(", ")
}

/// A connection as text shows it: `ip`, the protocol when it is known, and the
/// address, such as `ip TCP 127.0.0.1:80` or `ip 127.0.0.1:80`; `unix PATH`,
/// followed by `(resolved to PATH)` when the tracer resolved the path to
/// another; or `abstract NAME`, with the paths and the name as [`lossy`] makes
/// them, escaped as [`escape_text`] escapes them.
pub(crate) fn connection_text(connection: &Connection) -> String {
    match connection {
        Connection::Ip(address, Some(protocol)) => format!("ip {protocol} {address}"),
        Connection::Ip(address, None) => format!("ip {address}"),
        Connection::UnixPath(path, None) => format!("unix {}", text_path(path.as_path())),
        Connection::UnixPath(path, Some(resolved)) => {
            format!(
                "unix {} (resolved to {})",
                text_path(path.as_path()),
                text_path(resolved.as_path())
            )
        },
        Connection::UnixAbstract(name) => {
            format!("abstract {}", escape_text(&String::from_utf8_lossy(name)))
        },
    }
}

/// A connection as text shows it, as [`connection_text`] writes it, followed by
/// `hosts`, the names looked up that answered its address, in parentheses and
/// separated by `, ` when there are any, each escaped as [`escape_text`]
/// escapes it, such as `ip TCP 140.82.112.3:443 (github.com)`, as `kizz why`
/// names a connection.
fn connection_line(
    connection: &Connection,
    hosts: Option<&Vec<String>>,
) -> String {
    let text = connection_text(connection);
    match hosts.filter(|hosts| !hosts.is_empty()) {
        Some(hosts) => {
            let names: Vec<String> = hosts.iter().map(|host| escape_text(host)).collect();
            format!("{text} ({})", names.join(", "))
        },
        None => text,
    }
}

/// Append to `text`, at `depth`, each access kind of `observations` that has
/// paths, with its paths as `PATH: OUTCOMES`, then the `connections` group when
/// `connections` has any, each connection with the names of `hosts` that
/// answered its address.
fn text_groups(
    text: &mut String,
    observations: &Observations,
    connections: Option<(&BTreeSet<Connection>, &Hosts)>,
    depth: usize,
) {
    let inner = depth.saturating_add(1);
    for kind in AccessKind::ALL {
        let paths: Vec<_> = observations
            .iter()
            .filter_map(|(path, kinds)| kinds.get(&kind).map(|outcomes| (path, outcomes)))
            .collect();
        if paths.is_empty() {
            continue;
        }
        line(text, depth, &format!("{}:", kind.name()));
        for (path, outcomes) in paths {
            line(
                text,
                inner,
                &format!(
                    "{}: {}",
                    text_path(path.as_path()),
                    outcome_list(outcomes.iter())
                ),
            );
        }
    }
    if let Some((connections, hosts)) =
        connections.filter(|(connections, _)| !connections.is_empty())
    {
        line(text, depth, "connections:");
        for connection in connections {
            line(
                text,
                inner,
                &connection_line(connection, hosts.get(connection)),
            );
        }
    }
}

/// How a process ended, as text shows it: `exited with C` or `signaled with S`.
fn exit_text(exit: Termination) -> String {
    match exit {
        Termination::Exited(code) => format!("exited with {code}"),
        Termination::Signaled(signal) => format!("signaled with {signal}"),
    }
}

/// The line of `process`: `process N`, then `pid P` or `no pid`, `child of
/// process M` when it has a parent, and how it ended; a process without a process
/// ID or status is `not started`.
fn process_line(process: &ReportProcess) -> String {
    if process.pid.is_none() && process.exit.is_none() {
        return format!("process {}, not started", process.id);
    }
    let mut parts = vec![format!("process {}", process.id)];
    parts.push(
        process
            .pid
            .map_or_else(|| "no pid".to_owned(), |pid| format!("pid {pid}")),
    );
    if let Some(parent) = process.parent {
        parts.push(format!("child of process {parent}"));
    }
    parts.push(
        process
            .exit
            .map_or_else(|| "end not seen".to_owned(), exit_text),
    );
    parts.join(", ")
}

/// The line of `reason`, with its process in a hierarchical report.
fn reason_line(
    reason: &Reason,
    mode: ReportMode,
) -> String {
    match (mode, reason.process) {
        (ReportMode::Hierarchical, Some(process)) => {
            format!(
                "{}, process {process}: {}",
                reason.kind.text(),
                escape_text(&reason.detail)
            )
        },
        _ => format!("{}: {}", reason.kind.text(), escape_text(&reason.detail)),
    }
}

/// The text block of the command numbered `number`.
fn text_command(
    number: usize,
    command: &ReportCommand,
    mode: ReportMode,
) -> String {
    let mut text = String::new();
    line(
        &mut text,
        0,
        &with_args(format!("command {number}"), &command.argv),
    );
    let program = command.program.as_ref().map_or_else(
        || "not found".to_owned(),
        |program| text_path(program.as_path()),
    );
    line(&mut text, 1, &format!("program: {program}"));
    line(
        &mut text,
        1,
        &format!("directory: {}", text_path(command.cwd.as_path())),
    );
    line(
        &mut text,
        1,
        &format!("outcome: {}", command.outcome.text()),
    );
    if let Some(denial) = &command.denial {
        let head = match mode {
            ReportMode::Hierarchical => format!("denied, process {}", denial.process),
            ReportMode::Compact => "denied".to_owned(),
        };
        line(&mut text, 1, &format!("{head}: {}", denial.text()));
    }
    let trace = match command.complete() {
        None => "cached, not traced",
        Some(true) => "complete",
        Some(false) => "incomplete",
    };
    line(&mut text, 1, &format!("trace: {trace}"));
    for reason in &command.incomplete {
        line(&mut text, 2, &reason_line(reason, mode));
    }
    text_changed_inputs(&mut text, &command.changed_inputs);
    text_lookups(&mut text, &command.lookups, command.lookups_omitted);
    text_refusals(&mut text, &command.refusals);
    if mode == ReportMode::Hierarchical {
        text_processes(&mut text, &command.processes, &command.lookups);
    }
    text
}

/// Append the names that a command looked up to `text`, when it looked any up:
/// `names looked up:`, then each name, escaped as [`escape_text`] escapes it,
/// with its note as [`lookup_note`] writes it, then, when `omitted` is not 0,
/// the line of the lookups past the cap of the record, as `kizz why` shows it.
fn text_lookups(
    text: &mut String,
    lookups: &[NameLookup],
    omitted: u64,
) {
    if lookups.is_empty() && omitted == 0 {
        return;
    }
    line(text, 1, "names looked up:");
    for looked_up in lookups {
        line(
            text,
            2,
            &format!(
                "{}: {}",
                escape_text(&looked_up.name),
                lookup_note(looked_up)
            ),
        );
    }
    if omitted != 0 {
        line(text, 2, &omitted_text(omitted));
    }
}

/// Append the calls that the tracer refused softly to `text`, when there are
/// any: `refused softly:`, then each refusal as its target, as a connection
/// shows it, `: ` and its kind, such as `ip TCP 192.0.2.1:853: encrypted DNS`.
fn text_refusals(
    text: &mut String,
    refusals: &BTreeSet<SoftRefusal>,
) {
    if refusals.is_empty() {
        return;
    }
    line(text, 1, "refused softly:");
    for refusal in refusals {
        line(
            text,
            2,
            &format!("{}: {}", connection_text(&refusal.target), refusal.kind),
        );
    }
}

/// Append the changed inputs `inputs` of a command to `text`, when it has any:
/// a line that counts them, then each as an explanation shows it, its kinds label
/// padded to the longest of the list, two spaces, the path in backticks, then the
/// text of its change and who last wrote it, and under a self-inflicted one its
/// direct explanation; every string escaped as [`escape_text`] escapes it.
fn text_changed_inputs(
    text: &mut String,
    inputs: &[InputFacts],
) {
    if inputs.is_empty() {
        return;
    }
    let width = inputs
        .iter()
        .map(|input| input.label().len())
        .max()
        .unwrap_or(0);
    let head = if inputs.len() == 1 {
        "1 input changed:".to_owned()
    } else {
        format!("{} inputs changed:", inputs.len())
    };
    line(text, 1, &head);
    for input in inputs {
        line(
            text,
            2,
            &format!(
                "{:<width$}  `{}`: {}; last written by {}",
                input.label(),
                text_path(&input.path),
                escape_text(&input.detail),
                escape_text(&input.writer)
            ),
        );
        if let Some(direct) = &input.self_inflicted {
            line(text, 3, &escape_text(direct));
        }
    }
}

/// The text block of the task's fetches: a line that counts them, then each fetch
/// with its kind and URL, how kizz decided, its revisions, whether the copy used
/// was stale, and the counts of files written, removed and adopted.
fn text_fetches(fetches: &[FetchExplanation]) -> String {
    let mut text = String::new();
    line(&mut text, 0, &format!("fetches: {}", fetches.len()));
    for (index, fetch) in fetches.iter().enumerate() {
        line(
            &mut text,
            1,
            &format!(
                "fetch {}: {} {}",
                index.saturating_add(1),
                fetch.kind.name(),
                escape_text(&fetch.url)
            ),
        );
        let decision = match &fetch.decision {
            FetchDecision::Fresh { age_seconds } => {
                format!("fresh, age {age_seconds} seconds")
            },
            FetchDecision::ReusedAfterFailure { error } => {
                format!("reused_after_failure, error: {}", escape_text(error))
            },
            other => other.name().to_owned(),
        };
        line(&mut text, 2, &format!("decision: {decision}"));
        let revision = |revision: Option<&String>| {
            revision.map_or_else(|| "none".to_owned(), |revision| escape_text(revision))
        };
        line(
            &mut text,
            2,
            &format!(
                "revision: {} before, {} now",
                revision(fetch.old_revision.as_ref()),
                revision(fetch.new_revision.as_ref())
            ),
        );
        line(
            &mut text,
            2,
            &format!("stale: {}", if fetch.stale { "yes" } else { "no" }),
        );
        line(
            &mut text,
            2,
            &format!(
                "files: written {}, removed {}, adopted {}",
                fetch.written, fetch.removed, fetch.adopted
            ),
        );
    }
    text
}

/// The JSON object of one fetch, with its members in the order of
/// "Observation report fields".
fn json_fetch(fetch: &FetchExplanation) -> Json {
    let optional_text =
        |value: Option<&String>| value.map_or(Json::Null, |value| Json::text(value));
    let (age, error) = match &fetch.decision {
        FetchDecision::Fresh { age_seconds } => (Json::optional(Some(age_seconds)), Json::Null),
        FetchDecision::ReusedAfterFailure { error } => (Json::Null, Json::text(error)),
        _ => (Json::Null, Json::Null),
    };
    Json::Object(vec![
        ("url", Json::text(&fetch.url)),
        ("kind", Json::text(fetch.kind.name())),
        ("decision", Json::text(fetch.decision.name())),
        ("old_revision", optional_text(fetch.old_revision.as_ref())),
        ("new_revision", optional_text(fetch.new_revision.as_ref())),
        ("age", age),
        ("error", error),
        ("stale", Json::Bool(fetch.stale)),
        ("written", Json::optional(Some(fetch.written))),
        ("removed", Json::optional(Some(fetch.removed))),
        ("adopted", Json::optional(Some(fetch.adopted))),
    ])
}

/// Append the processes of one command to `text`, each nested under the process
/// that created it, in the order they started, each connection with the names
/// of the command's `lookups` that answered its address.
///
/// A process is nested under its parent only when the parent started before it,
/// so every process appears once, whatever the parents say.
fn text_processes(
    text: &mut String,
    processes: &[ReportProcess],
    lookups: &[NameLookup],
) {
    let positions: BTreeMap<u32, usize> = processes
        .iter()
        .enumerate()
        .rev()
        .map(|(position, process)| (process.id, position))
        .collect();
    let mut children: Vec<Vec<&ReportProcess>> = processes.iter().map(|_| Vec::new()).collect();
    let mut roots = Vec::new();
    for (position, process) in processes.iter().enumerate() {
        let parent = process
            .parent
            .and_then(|parent| positions.get(&parent).copied())
            .filter(|parent| *parent < position);
        match parent.and_then(|parent| children.get_mut(parent)) {
            Some(siblings) => siblings.push(process),
            None => roots.push(process),
        }
    }
    let mut stack: Vec<(&ReportProcess, usize)> = roots
        .into_iter()
        .rev()
        .map(|process| (process, 1))
        .collect();
    while let Some((process, depth)) = stack.pop() {
        line(text, depth, &process_line(process));
        let inner = depth.saturating_add(1);
        for program in &process.programs {
            let head = if program.inherited {
                format!("program {}, inherited", text_path(&program.path))
            } else {
                format!("program {}", text_path(&program.path))
            };
            line(text, inner, &with_args(head, &program.args));
            text_groups(
                text,
                &program.observations,
                Some((
                    &program.connections,
                    &program_hosts(lookups, &program.connections),
                )),
                inner.saturating_add(1),
            );
        }
        let own = positions
            .get(&process.id)
            .and_then(|position| children.get(*position));
        for child in own.into_iter().flatten().rev() {
            stack.push((*child, inner));
        }
    }
}

/// A JSON value of the report, whose objects keep their members in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Json {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, already written in decimal.
    Number(String),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Self>),
    /// An object, with its members in order.
    Object(Vec<(&'static str, Self)>),
}

impl Json {
    /// The string `text`.
    fn text(text: &str) -> Self {
        Self::String(text.to_owned())
    }

    /// The number `count`.
    fn count(count: usize) -> Self {
        Self::Number(count.to_string())
    }

    /// `value` as a number, or `null` when it is `None`.
    fn optional<T: ToString>(value: Option<T>) -> Self {
        value.map_or(Self::Null, |value| Self::Number(value.to_string()))
    }

    /// Append the value, nested `level` deep, to `text`: each element and member
    /// on a line of its own, indented by two spaces per level, with `": "` after
    /// each key, and empty arrays and objects as `[]` and `{}`.
    fn write(
        &self,
        text: &mut String,
        level: usize,
    ) {
        let inner = level.saturating_add(1);
        match self {
            Self::Null => text.push_str("null"),
            Self::Bool(value) => text.push_str(if *value { "true" } else { "false" }),
            Self::Number(number) => text.push_str(number),
            Self::String(value) => write_json_string(text, value),
            Self::Array(items) if items.is_empty() => text.push_str("[]"),
            Self::Object(members) if members.is_empty() => text.push_str("{}"),
            Self::Array(items) => {
                text.push('[');
                for (index, item) in items.iter().enumerate() {
                    text.push_str(if index == 0 { "\n" } else { ",\n" });
                    indent(text, inner);
                    item.write(text, inner);
                }
                text.push('\n');
                indent(text, level);
                text.push(']');
            },
            Self::Object(members) => {
                text.push('{');
                for (index, (key, member)) in members.iter().enumerate() {
                    text.push_str(if index == 0 { "\n" } else { ",\n" });
                    indent(text, inner);
                    write_json_string(text, key);
                    text.push_str(": ");
                    member.write(text, inner);
                }
                text.push('\n');
                indent(text, level);
                text.push('}');
            },
        }
    }
}

/// Append `value` to `text` as a JSON string, escaped as `serde_json` escapes it:
/// `"` and `\` with a backslash, the control characters with a short escape where
/// JSON has one and `\u00XX` otherwise, and everything else as it is.
pub(crate) fn write_json_string(
    text: &mut String,
    value: &str,
) {
    text.push('"');
    for character in value.chars() {
        match character {
            '"' => text.push_str("\\\""),
            '\\' => text.push_str("\\\\"),
            '\n' => text.push_str("\\n"),
            '\r' => text.push_str("\\r"),
            '\t' => text.push_str("\\t"),
            '\u{08}' => text.push_str("\\b"),
            '\u{0c}' => text.push_str("\\f"),
            control if control < ' ' => {
                // Below U+0020, the code is `0x1N` or `0x0N`: its high digit is
                // the bit 0x10, and its low digit the bits 0x0F.
                let code = u32::from(control);
                text.push_str(if code & 0x10 == 0 { "\\u000" } else { "\\u001" });
                let low = usize::try_from(code & 0x0F).unwrap_or_default();
                text.push(char::from(
                    b"0123456789abcdef".get(low).copied().unwrap_or(b'0'),
                ));
            },
            other => text.push(other),
        }
    }
    text.push('"');
}

/// The strings of `args`, as [`lossy`] makes them.
fn json_args(args: &[OsString]) -> Json {
    Json::Array(args.iter().map(|arg| Json::String(lossy(arg))).collect())
}

/// The JSON of `outcome`: its `kind`, with `code`, `signal` or `error`.
fn json_outcome(outcome: &CommandOutcome) -> Json {
    let detail = match outcome {
        CommandOutcome::Exited(code) => ("code", Json::Number(code.to_string())),
        CommandOutcome::Signaled(signal) => ("signal", Json::Number(signal.to_string())),
        CommandOutcome::NotFound(error)
        | CommandOutcome::NotExecutable(error)
        | CommandOutcome::StartFailed(error)
        | CommandOutcome::Failed(error) => ("error", Json::text(error)),
    };
    Json::Object(vec![("kind", Json::text(outcome.kind())), detail])
}

/// The JSON of how a process ended: `exited`, with `code`, or `signaled`, with
/// `signal`.
fn json_exit(exit: Termination) -> Json {
    match exit {
        Termination::Exited(code) => {
            Json::Object(vec![
                ("kind", Json::text("exited")),
                ("code", Json::Number(code.to_string())),
            ])
        },
        Termination::Signaled(signal) => {
            Json::Object(vec![
                ("kind", Json::text("signaled")),
                ("signal", Json::Number(signal.to_string())),
            ])
        },
    }
}

/// The JSON of `reason`, with its process in a hierarchical report.
fn json_reason(
    reason: &Reason,
    mode: ReportMode,
) -> Json {
    let mut members = vec![
        ("kind", Json::text(reason.kind.name())),
        ("detail", Json::text(&reason.detail)),
        ("number", Json::optional(reason.number)),
    ];
    if mode == ReportMode::Hierarchical {
        members.push(("process", Json::optional(reason.process)));
    }
    Json::Object(members)
}

/// The JSON of `observations`: each path with its `access` object, which maps each
/// access kind of the path to its outcomes.
fn json_observations(observations: &Observations) -> Json {
    Json::Array(
        observations
            .iter()
            .map(|(path, kinds)| {
                let access = kinds
                    .iter()
                    .map(|(kind, outcomes)| {
                        (
                            kind.name(),
                            Json::Array(
                                outcomes
                                    .iter()
                                    .map(|outcome| Json::String(outcome.to_string()))
                                    .collect(),
                            ),
                        )
                    })
                    .collect();
                Json::Object(vec![
                    ("path", Json::String(lossy_path(path.as_path()))),
                    ("access", Json::Object(access)),
                ])
            })
            .collect(),
    )
}

/// The JSON of an array of `names`, as strings.
fn json_names(names: &[String]) -> Json {
    Json::Array(names.iter().map(|name| Json::text(name)).collect())
}

/// The JSON of `connections`: each with its `kind`, `ip`, `unix` or `abstract`,
/// and its `address`, `protocol`, `null` when it is unknown, and `hosts`, the
/// names of `hosts` that answered its address; its `path`, followed by
/// `resolved`, the path that the tracer resolved it to, only when that
/// differs; or its `name`.
fn json_connections(
    connections: &BTreeSet<Connection>,
    hosts: &Hosts,
) -> Json {
    Json::Array(
        connections
            .iter()
            .map(|connection| {
                let (kind, members) = match connection {
                    Connection::Ip(address, protocol) => {
                        ("ip", vec![
                            ("address", Json::String(address.to_string())),
                            (
                                "protocol",
                                protocol.map_or(Json::Null, |protocol| {
                                    Json::String(protocol_name(protocol))
                                }),
                            ),
                            (
                                "hosts",
                                json_names(hosts.get(connection).map_or(&[][..], Vec::as_slice)),
                            ),
                        ])
                    },
                    Connection::UnixPath(path, resolved) => {
                        let mut members = vec![("path", Json::String(lossy_path(path.as_path())))];
                        members.extend(json_resolved(resolved.as_ref()));
                        ("unix", members)
                    },
                    Connection::UnixAbstract(name) => {
                        ("abstract", vec![(
                            "name",
                            Json::String(String::from_utf8_lossy(name).into_owned()),
                        )])
                    },
                };
                let mut object = vec![("kind", Json::text(kind))];
                object.extend(members);
                Json::Object(object)
            })
            .collect(),
    )
}

/// The JSON of `program`, each connection with the names of the command's
/// `lookups` that answered its address.
fn json_program(
    program: &ReportProgram,
    lookups: &[NameLookup],
) -> Json {
    Json::Object(vec![
        ("path", Json::String(lossy_path(&program.path))),
        ("args", json_args(&program.args)),
        ("inherited", Json::Bool(program.inherited)),
        ("observations", json_observations(&program.observations)),
        (
            "connections",
            json_connections(
                &program.connections,
                &program_hosts(lookups, &program.connections),
            ),
        ),
    ])
}

/// The JSON of `process`, a process of a command that looked up `lookups`.
fn json_process(
    process: &ReportProcess,
    lookups: &[NameLookup],
) -> Json {
    Json::Object(vec![
        ("id", Json::Number(process.id.to_string())),
        ("pid", Json::optional(process.pid)),
        ("parent", Json::optional(process.parent)),
        ("exit", process.exit.map_or(Json::Null, json_exit)),
        (
            "programs",
            Json::Array(
                process
                    .programs
                    .iter()
                    .map(|program| json_program(program, lookups))
                    .collect(),
            ),
        ),
    ])
}

/// The JSON of the looked-up name `looked_up`, with the members of
/// `commands[].lookups[]`.
fn json_lookup(looked_up: &NameLookup) -> Json {
    Json::Object(vec![
        ("name", Json::text(&looked_up.name)),
        ("count", Json::Number(looked_up.count.to_string())),
        (
            "addresses",
            Json::Array(
                looked_up
                    .addresses
                    .iter()
                    .map(|answered| Json::String(answered.0.to_string()))
                    .collect(),
            ),
        ),
        (
            "result",
            Json::text(if looked_up.refused.is_some() {
                "refused"
            } else {
                "answered"
            }),
        ),
        (
            "reason",
            looked_up
                .refused
                .map_or(Json::Null, |reason| Json::text(lookup_reason_name(reason))),
        ),
    ])
}

/// The `resolved` member of a Unix socket path that the tracer resolved to the
/// path `resolved`, which differs from the path as given; none for `None`.
fn json_resolved(resolved: Option<&AbsolutePath>) -> Option<(&'static str, Json)> {
    resolved.map(|resolved| ("resolved", Json::String(lossy_path(resolved.as_path()))))
}

/// The JSON of the soft refusal `refusal`, with the members of
/// `commands[].refusals[]`: its kind; its target as a string: the address
/// and port, the path of a Unix socket as the command gave it, or the name of
/// an abstract one; and, only for a Unix socket path that the tracer resolved
/// to another path, `resolved`, that path.
fn json_refusal(refusal: &SoftRefusal) -> Json {
    let (target, resolved) = match &refusal.target {
        Connection::Ip(address, _) => (address.to_string(), None),
        Connection::UnixPath(path, resolved) => (lossy_path(path.as_path()), resolved.as_ref()),
        Connection::UnixAbstract(name) => (String::from_utf8_lossy(name).into_owned(), None),
    };
    let mut members = vec![
        ("kind", Json::text(refusal_kind_name(refusal.kind))),
        ("target", Json::String(target)),
    ];
    members.extend(json_resolved(resolved));
    Json::Object(members)
}

/// The JSON of `denial`, with the members of `commands[].denial`, its process
/// in a hierarchical report.
fn json_denial(
    denial: &ReportDenial,
    mode: ReportMode,
) -> Json {
    let call = &denial.denial;
    let (reason, detail) = denial_reason(&call.reason);
    let mut members = vec![
        ("system_call", Json::text(&call.system_call)),
        (
            "protocol",
            call.protocol
                .map_or(Json::Null, |protocol| Json::String(protocol_name(protocol))),
        ),
        (
            "address",
            call.destination
                .map_or(Json::Null, |address| Json::String(address.ip().to_string())),
        ),
        (
            "port",
            Json::optional(call.destination.map(|address| address.port())),
        ),
        ("hosts", json_names(&denial.hosts)),
        (
            "peer_address",
            call.peer
                .map_or(Json::Null, |peer| Json::String(peer.ip().to_string())),
        ),
        (
            "peer_port",
            Json::optional(call.peer.map(|peer| peer.port())),
        ),
        (
            "program",
            call.program.as_ref().map_or(Json::Null, |program| {
                Json::String(lossy_path(program.as_path()))
            }),
        ),
        ("pid", Json::Number(call.pid.to_string())),
    ];
    if mode == ReportMode::Hierarchical {
        members.push(("process", Json::Number(denial.process.to_string())));
    }
    members.push(("reason", Json::text(reason)));
    members.push(("detail", detail.map_or(Json::Null, Json::text)));
    Json::Object(members)
}

/// The JSON of `command`, with its processes in a hierarchical report.
fn json_command(
    command: &ReportCommand,
    mode: ReportMode,
) -> Json {
    let mut members = vec![
        ("argv", json_args(&command.argv)),
        (
            "program",
            command.program.as_ref().map_or(Json::Null, |program| {
                Json::String(lossy_path(program.as_path()))
            }),
        ),
        ("cwd", Json::String(lossy_path(command.cwd.as_path()))),
        ("cached", Json::Bool(command.cached)),
        ("outcome", json_outcome(&command.outcome)),
        (
            "complete",
            command.complete().map_or(Json::Null, Json::Bool),
        ),
        (
            "denial",
            command
                .denial
                .as_ref()
                .map_or(Json::Null, |denial| json_denial(denial, mode)),
        ),
        (
            "incomplete",
            Json::Array(
                command
                    .incomplete
                    .iter()
                    .map(|reason| json_reason(reason, mode))
                    .collect(),
            ),
        ),
        (
            "changed_inputs",
            Json::Array(command.changed_inputs.iter().map(json_input).collect()),
        ),
        (
            "lookups",
            Json::Array(command.lookups.iter().map(json_lookup).collect()),
        ),
        (
            "lookups_omitted",
            Json::Number(command.lookups_omitted.to_string()),
        ),
        (
            "refusals",
            Json::Array(command.refusals.iter().map(json_refusal).collect()),
        ),
    ];
    if mode == ReportMode::Hierarchical {
        members.push((
            "processes",
            Json::Array(
                command
                    .processes
                    .iter()
                    .map(|process| json_process(process, &command.lookups))
                    .collect(),
            ),
        ));
    }
    Json::Object(members)
}

/// The JSON of the changed input `input`, with the members of
/// `commands[].changed_inputs[]`.
fn json_input(input: &InputFacts) -> Json {
    let texts =
        |values: &[String]| Json::Array(values.iter().map(|value| Json::text(value)).collect());
    Json::Object(vec![
        ("path", Json::String(lossy_path(&input.path))),
        ("kind", Json::text(input.kind.name())),
        (
            "kinds",
            Json::Array(
                input
                    .kinds
                    .iter()
                    .map(|kind| Json::text(kind.name()))
                    .collect(),
            ),
        ),
        ("change", Json::text(input.change)),
        ("detail", Json::text(&input.detail)),
        (
            "fields",
            Json::Array(
                input
                    .fields
                    .iter()
                    .map(|field| {
                        Json::Object(vec![
                            ("name", Json::text(&field.name)),
                            ("old", Json::text(&field.old)),
                            ("new", Json::text(&field.new)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("added", texts(&input.added)),
        ("removed", texts(&input.removed)),
        ("retyped", texts(&input.retyped)),
        ("writer", Json::text(&input.writer)),
        ("self_inflicted", Json::Bool(input.self_inflicted.is_some())),
    ])
}

/// Unit tests of the report's private helpers.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::ffi::OsString;

    use super::{Json, escape_text, is_plain_word, shell_words, write_json_string};

    /// Strings are escaped as `serde_json` escapes them, so it reads them back.
    #[test]
    fn strings_escape_as_serde_json_does() -> Result<(), serde_json::Error> {
        let value = format!(
            "quote \" backslash \\ newline \n tab \t bell \u{07} back \u{08} feed \u{0c} return \
             \r unit \u{1f} delete \u{7f} replacement {}",
            char::REPLACEMENT_CHARACTER
        );
        let mut text = String::new();
        write_json_string(&mut text, &value);
        assert_eq!(text, serde_json::to_string(&value)?);
        assert_eq!(serde_json::from_str::<String>(&text)?, value);
        Ok(())
    }

    /// Empty arrays and objects are written as `[]` and `{}`, and members keep
    /// their order.
    #[test]
    fn values_write_in_order() {
        let mut text = String::new();
        Json::Object(vec![
            ("b", Json::Array(Vec::new())),
            ("a", Json::Object(Vec::new())),
            ("c", Json::Array(vec![Json::Null, Json::Bool(false)])),
        ])
        .write(&mut text, 0);
        assert_eq!(
            text,
            "{\n  \"b\": [],\n  \"a\": {},\n  \"c\": [\n    null,\n    false\n  ]\n}"
        );
    }

    /// A word is quoted when it is empty or holds a character outside the plain
    /// set, and a single quote in it is written as `'\''`.
    #[test]
    fn words_are_quoted_for_a_shell() {
        assert!(is_plain_word("a-Z_0./=:,+@%^"));
        assert!(!is_plain_word(""));
        assert!(!is_plain_word("a b"));
        assert!(!is_plain_word("caf\u{e9}"));
        let args: Vec<OsString> = ["cc", "", "it's", "$HOME", "a*b"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(shell_words(&args), "cc '' 'it'\\''s' '$HOME' 'a*b'");
    }

    /// Each escape of text: a backslash, a newline, a tab and a carriage return
    /// with their short escapes, every other control character and the two
    /// separators as `\u{...}` in lowercase hexadecimal without leading zeros.
    #[test]
    fn text_escapes_backslashes_and_control_characters() {
        let cases = [
            ("\\", "\\\\"),
            ("\n", "\\n"),
            ("\t", "\\t"),
            ("\r", "\\r"),
            ("\u{0}", "\\u{0}"),
            ("\u{1}", "\\u{1}"),
            ("\u{1b}", "\\u{1b}"),
            ("\u{1f}", "\\u{1f}"),
            ("\u{7f}", "\\u{7f}"),
            ("\u{85}", "\\u{85}"),
            ("\u{9f}", "\\u{9f}"),
            ("\u{2028}", "\\u{2028}"),
            ("\u{2029}", "\\u{2029}"),
            ("a\nb\\c", "a\\nb\\\\c"),
        ];
        for (text, escaped) in cases {
            assert_eq!(escape_text(text), escaped, "{text:?}");
        }
    }

    /// Every other character stays as it is, such as letters, quotes, `é`, U+FFFD,
    /// U+00A0 and U+200B, so a string without a backslash or a control character
    /// reads as before.
    #[test]
    fn text_keeps_every_other_character() {
        for text in [
            "plain /work/main.c",
            "it's \"quoted\" $HOME",
            "caf\u{e9}",
            "�",
            "\u{a0}",
            "\u{200b}",
            "\u{1f600}",
            "",
        ] {
            assert_eq!(escape_text(text), text, "{text:?}");
        }
    }

    /// Two strings that would read alike without the backslash's escape read
    /// differently, such as a newline and a backslash followed by `n`.
    #[test]
    fn escapes_keep_different_strings_apart() {
        let pairs = [
            ("\n", "\\n"),
            ("\t", "\\t"),
            ("\r", "\\r"),
            ("\u{1b}", "\\u{1b}"),
            ("\u{0}", "\\u{0}"),
            ("\u{2028}", "\\u{2028}"),
            ("a\\", "a\\\\"),
        ];
        for (first, second) in pairs {
            assert_ne!(first, second);
            assert_ne!(
                escape_text(first),
                escape_text(second),
                "{first:?} {second:?}"
            );
        }
    }

    /// An argument is escaped before it is quoted, so an argument with an escape is
    /// always quoted, and the escape of a single quote stays as it is.
    #[test]
    fn arguments_are_escaped_before_they_are_quoted() {
        let args: Vec<OsString> = ["a\nb", "back\\slash", "it's\t"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(shell_words(&args), "'a\\nb' 'back\\\\slash' 'it'\\''s\\t'");
    }
}
