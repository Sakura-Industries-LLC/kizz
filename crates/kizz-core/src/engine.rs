// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The engine side of the step executor.
//!
//! An [`Engine`] holds what every task of one build shares: the tracer, the store,
//! where live output goes, the cancellation flag, the caller's home directory, the
//! in-memory cache of file states and hashes, the results of the `always` steps
//! that already ran, the results that were not cached, and the tracer failures of
//! the build. For each run of a task program, [`Engine::task`] makes a
//! [`TaskSteps`], the [`StepExecutor`] that the runtime hands each `run()` call to.
//! For each step it:
//!
//! 1. derives the step key, counting identical commands earlier in the run;
//! 2. compiles the step's ignore and `track` patterns, checks that a bare program name
//!    has a `PATH` in the step's environment, and checks that a `stdin` file is a regular
//!    file that kizz can read;
//! 3. returns the tracer failure that the build keeps for the step key, if any;
//! 4. decides whether the step runs, with the cache check;
//! 5. on a cache hit, returns the recorded exit status and raw output, with `cached` set,
//!    storing new metadata the check found;
//! 6. otherwise looks the program up through the `PATH` of the step's environment,
//!    recording every location checked, queries the machine state that the command starts
//!    with, through the tracer's machine query, notes that the step ran, and runs the
//!    command through the tracer;
//! 7. drops the cached hash of every path the step wrote, and records the state of every
//!    touched path, concurrently, applying the step's ignore and `track` patterns; and
//! 8. stores the step record, with the machine state, under the step key; a result that
//!    is not cached replaces any older record with a record marked as not cached.
//!
//! The cache check ("Cache check"): with no record for the key, the step runs, and
//! the reason is that it never ran. With a record, every recorded observation is
//! compared with the file system by the [cache checker](mod@crate::check). The step
//! is a hit only when nothing changed, and otherwise it runs, with every
//! difference as the reason.
//!
//! Machine state ("Machine state"): a cache hit queries no machine state to record.
//! When the record names parts of the machine state, with `run(..., machine =
//! [...])`, the check queries the current state for the record's working directory
//! and compares each value of those parts with the recorded one; a difference makes
//! the step run, and the reason names each changed value, old and new. Each step key
//! is compared at most once per build, and not after its step ran in the build, so a
//! step that names a part that changes all the time, such as `memory`, runs at most
//! once per build and the build still settles.
//!
//! A step marked `always` runs at most once per build, when a pass first reaches it:
//! the first time its key comes up in the build, normally in the first pass, and it
//! is recorded like any other step. Every later time in the same build, whatever
//! changed, its first result is returned again without running ("Commands that
//! always run"). A key first reached in a later pass runs once then. Every step of a
//! task marked `cache=never` runs the same way, as if it were marked `always`, and
//! its reason names the task option. With [`Engine::with_no_cache`] (`kizz run
//! --no-cache`), every step runs the same way too, without a cache check, and is
//! still recorded; its reason names the option, unless the step is marked `always`,
//! its task is marked `cache=never`, or it never ran, whose reasons come first. The
//! option never makes a step cached.
//!
//! Step events ("Running one task with `kizz run`"): a run made with
//! [`TaskSteps::with_events`] tells its [`StepEvents`] when a step starts to run,
//! before its command starts and so before any of its output, and when a step comes
//! from the cache, with the result that the step returns. With
//! [`Engine::with_echo_every_step`], every command's output is echoed live, as `kizz
//! run` asks; without it, as in a build, no command's output is echoed, whatever
//! `stream` says. Neither the option nor `stream` is in a step key.
//!
//! Observation reports ("Running one task with `kizz run`"): with
//! [`Engine::with_report`] (`kizz run --output`), every request asks the tracer for
//! the process tree, and each run of a task program keeps, in the order its steps
//! came, the [`CommandInput`] of each step ([`TaskSteps::commands`]): a step that
//! ran, or whose program kizz did not find, with its outcome, its tree, and every
//! location that the lookup checked with its outcome, named through the tracer's
//! error-name query; and a cache hit as cached, with its recorded outcome and no
//! observations. Without it, as in every build, no request asks for the tree and
//! nothing more is kept. The option is in no step key or record.
//!
//! Results that are not cached ("Results that are not cached"): a command killed by
//! a signal, every run that returns once cancellation has been requested, whether a
//! signal ended it or it exited with a code after it handled the interrupt, a run
//! that the tracer reports as incompletely traced, a run in which a file changed
//! after the command first read it or ran it, and a command that could not start
//! for a reason other than a missing or non-executable program. A run that made a
//! system call that the tracer does not know is not cached either, unless the build
//! caches such results (`kizz build --cache-unknown-syscalls`, see
//! [`Engine::with_cache_unknown_system_calls`]); the tracer reports only the
//! numbers of such calls, and the record lists them either way. After it records
//! the states, the engine compares the first-read metadata that the tracer noted
//! with them (see [`changed_after_read`]); a change, when no other reason applies,
//! is the reason, and lists each changed file with whether the command wrote it.
//! Their record is marked with why, which makes it a record that is never a cache
//! hit and replaces any older record of the step key, so no older result is
//! replayed. The engine also keeps the paths such a command touched, with their
//! states, in memory for the rest of the build: when the step comes up again, it
//! runs again only if one of them changed, and otherwise its result is returned
//! again without running. In a later build, the marked record makes the step run
//! again, with that stated as the reason.
//!
//! A run's connections to IPv4 and IPv6 addresses and to Unix sockets, which the
//! tracer reports, never keep its result out of the cache: the record lists them.
//! Each traced command runs under the Unix socket policy of its step's `sockets`
//! ([`SocketsPolicy::access`](crate::SocketsPolicy::access)), which the tracer
//! enforces by refusing softly what it does not allow, so a connection gives no
//! warning.
//!
//! Unchecked steps ("Exit codes and failure"): with [`Engine::with_fail_unchecked`],
//! a task run that leaves a non-zero exit unchecked fails when its program ends.
//! Which unchecked steps warn is the build's to say, from the results that stand
//! when it settles (see [`BuildReport::unchecked`](crate::BuildReport::unchecked)).
//!
//! A missing or non-executable program fails the task and is recorded like any
//! other failure, with every path checked and the failure message, which a cache hit
//! fails with again.
//!
//! Commands that ran ("Order of execution"): a step is noted as ran, with its
//! decision, its warning for a repeated reason and its step event, only once kizz is
//! about to record that its program is missing or not executable, or to ask the
//! tracer to run its command: after the lookup and the query of the machine state.
//! A `run()` that fails before that point has no decision, so it is neither a
//! command that ran nor a cached one, and it does no work for its pass. A bare
//! program name without `PATH` in the step's environment, a malformed pattern and a
//! `stdin` file that is missing, no regular file or unreadable fail the task
//! without a record; kizz checks them before the cache check, so kizz never
//! attempts such a call. The other failures before that point are failures of kizz's
//! own state: the store's reads of the cache check and of the explanation, and the
//! locks of the build's shared state. They leave nothing in the build's memories,
//! neither an `always` result nor a compared machine state, so a later pass
//! evaluates the call again, since that state can change. A tracer failure counts as
//! a command that ran, because the engine cannot tell whether the tracer started
//! anything, and it leaves no record; the engine keeps it by step key for the rest
//! of the build, so a later pass returns the same failure before the cache check,
//! without a decision and without asking the tracer again. A record that cannot be
//! stored belongs to a command that ran, and the engine does not keep it.
//!
//! Explanations ("Explaining decisions"): before a step runs, the engine turns the
//! cache check's reason into an [`Explanation`] (see [`explain`](crate::explain)), and
//! each step's [`StepDecision`] is kept for the step line and status that `kizz build`
//! prints. For a task
//! run made with [`Engine::task_for`], which knows its [`TaskIdentity`], the engine
//! also stores, with each step record it writes, a last-writer record for every path
//! the step wrote and the step-position record with the explanation; a cached step's
//! position is stored when [`TaskSteps::finish`] stores the task record, which also
//! removes the positions the run no longer reached. [`Engine::program_wrote`] stores
//! a task program as the last writer of each file it changed through `fs.write` or
//! `fs.write_json`. A step that re-runs in consecutive builds for the same
//! self-inflicted reason adds a [`RepeatedWarning`].
//!
//! Owners ("Cleaning up the cache"): every step record carries the tasks that own
//! it, by [`TaskId`]. A run made with [`Engine::task_for`] adds
//! its task to the owners of the record it stores, in the transaction that stores
//! it, and keeps the owners of the record it replaces under the same key, a record
//! marked as not cached included; a run without a task identity
//! adds no owner and keeps the others. A step noted as cached, whether a hit on a
//! stored record or a result reused within the build, makes its task an owner of
//! the record under its key in the transaction of [`TaskSteps::finish`] that stores
//! its position; a hit that refreshes a record's observations keeps its owners. So
//! after a build, every task that stores a step position for a key owns the record
//! under that key. A path reset and `kizz cache clean` use the owners (see
//! [`cleanup`](crate::cleanup)).
//!
//! Shared state ("Kizz never panics"): the engine's state that the threads of a
//! build share is locked with `kizz_threads::lock_within`, never with
//! `Mutex::lock`, which may panic when the calling thread holds the lock; a lock
//! that stays held for the engine's lock patience, `kizz_threads::LOCK_PATIENCE`
//! unless [`Engine::with_lock_patience`] sets another, is an error of the step, or
//! of the call that reads the state. The state of one task run lives in `Cell`s
//! that the private `cells` module changes, never in a `RefCell`, whose borrows
//! panic while the cell is borrowed.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsString,
    fmt,
    io::{self, IsTerminal as _},
    mem,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use kizz_fetch::Registry;
use kizz_resolve::{EndpointFactory, HostName, NameLookup, RefusalReason};
use kizz_store::{
    AccessBits, BuildId, Capture, ChangedInput, Connection, ContentHash, DiskRecord, Explanation,
    FetchExplanation, FileSystemRecord, KernelRecord, LastWriter, LimitRecord, LookupAddress,
    LookupRefusal, LookupsRecord, MAX_COUNTER, MAX_MILLIS, MachineChange, MachinePart,
    MachineStateRecord, MemoryRecord, NameLookup as StoredLookup, NotCachedReason, Observation,
    PathKey, PositionKey, ProgramPath, Reason, RecordedOutput, RefusedSocketsRecord,
    RestorableOutput, RunReason, Stamp, StepExit, StepKey, StepPosition, StepRecord,
    StepSpecRecord, Store, StoreError, TaskId, TaskLabel, TaskRecord, Txn, Verdict, WrittenBy,
    machine_changes,
};
use kizz_threads::{LOCK_PATIENCE, LockError};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, Cancellation, CaptureMode, CapturedOutput, DnsRedirect,
    EchoSink, FirstReads, MachineState, NetworkAccess, NetworkDenial, Observations, ProcessTree,
    RefusalKind, RunRequest, RunResult, SocketAccess, SoftRefusal, Stdin, Termination, TraceError,
    Tracer,
};
use thiserror::Error;

use crate::{
    cells,
    check::{Checked, check_with_ignores},
    dns::{CommandDecider, CommandRedirect, DnsServers, LookupOutcome, command_decider_redirect},
    execute::run_tree,
    explain::{
        Baseline, InputContext, RepeatedWarning, RewrittenInput, StepDecision, TaskIdentity,
        carried_from, changed_inputs, combine_fetches, rewrite_differences, rewritten_inputs,
        spec_reasons,
    },
    fetch::{FetchCache, FetchWarning, LoadNotice, WallClock},
    files::FileChanges,
    key::Occurrences,
    lookup::{NoPathError, ProgramLookup, check_path, search_step_program},
    names::{NameCache, NameLookups},
    network::{NetworkPolicy, SystemNameservers},
    observe::{changed_after_read, is_device, is_device_state, observe},
    outputs::{capture_outputs, plan_restore, refresh_restored_observations, restore_outputs},
    patterns::PathPatterns,
    pool::WorkerPool,
    report::{CommandInput, CommandOutcome, Execution, denial_text, looked_up_hosts},
    runtime::ProgramHash,
    states::FileStates,
    step::{StepError, StepExecutor, StepOutcome, StepSpec, StepStdin},
};

/// Follows the steps of a task run as they start, end or come from the cache, for
/// the live output of `kizz run` and for the step events of a build.
pub trait StepEvents {
    /// The step `decision` starts to run: its command has not started yet, so this
    /// comes before any of its output.
    fn step_started(
        &self,
        _decision: &StepDecision,
    ) {
    }

    /// The step `decision` came from the cache, or was returned again within the
    /// build, and returns `result`: its stored exit status and output, or its stored
    /// failure.
    fn step_cached(
        &self,
        _decision: &StepDecision,
        _result: &Result<StepOutcome, StepError>,
    ) {
    }

    /// The step `decision`, which [`StepEvents::step_started`] announced, ended
    /// with `result`: its exit status and captured output, or its failure. The
    /// decision holds how long its command ran.
    fn step_finished(
        &self,
        _decision: &StepDecision,
        _result: &Result<StepOutcome, StepError>,
    ) {
    }
}

/// Follows no step.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoStepEvents;

impl StepEvents for NoStepEvents {}

/// Which commands' output the engine echoes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveOutput {
    /// No command's output, whatever `stream` says, as in a build: a build never
    /// streams, and shows captured output only once a step ended.
    Nothing,
    /// Every command's output, as `kizz run` asks, which is what `stream = True`
    /// means.
    Every,
}

impl LiveOutput {
    /// Whether the output of a step is echoed live.
    const fn echoes(self) -> bool {
        matches!(self, Self::Every)
    }
}

/// What the engine keeps of each command for an observation report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportKeeping {
    /// Nothing, and no request asks for the process tree, as in a build.
    Nothing,
    /// The command of each step, with its outcome, its process tree and the
    /// lookup's observations, as `kizz run --output` asks.
    Commands,
}

/// A new build identity: the next stamp of the process's generator, so every build
/// gets a larger one than the last. Should the generator fail (it ran out of
/// stamps, or another thread kept it locked), the identity is the largest stamp of
/// the current millisecond instead, so the build still runs.
fn next_build() -> BuildId {
    Stamp::now().map_or_else(
        |_| {
            let millis = now_nanos() / 1_000_000;
            BuildId(
                Stamp::from_parts(millis.min(MAX_MILLIS), MAX_COUNTER)
                    .unwrap_or_else(|| Stamp::from_millis(millis)),
            )
        },
        BuildId,
    )
}

/// A result that was not cached, kept in memory for the rest of the build.
#[derive(Debug, Clone)]
struct NotCachedRun {
    /// Why it was not cached.
    why: NotCachedReason,
    /// Whether tracing was deliberately disabled, rather than failing to observe a run.
    untraced: bool,
    /// Every touched path that no ignore pattern matched, with its state.
    observations: Vec<Observation>,
    /// When the engine began recording the states, in nanoseconds since the Unix
    /// epoch.
    recorded_at_nanos: u64,
    /// How long the run took, in nanoseconds, as its record holds it.
    duration_nanos: u64,
    /// What the step returned.
    result: Result<StepOutcome, StepError>,
}

/// A run of a step that made system calls that the tracer does not know, as the
/// engine keeps it for the build's warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownCalls {
    /// The step key.
    pub key: StepKey,
    /// The number of each such call, sorted and without repeats.
    pub numbers: Vec<u32>,
    /// Whether the result was cached: only when the build caches such results and
    /// no other reason kept it out of the cache.
    pub cached: bool,
}

/// A run of a step under `network=False` whose command looked names up, all of
/// them refused, as the engine keeps it for the build's warnings ("DNS
/// interception").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepLookupsRefused {
    /// The step key.
    pub key: StepKey,
    /// The names looked up, as the step record keeps them, with the lookups past
    /// the cap.
    pub lookups: LookupsRecord,
    /// Whether the result was cached: refused lookups never keep it out of the
    /// cache, but another reason may.
    pub cached: bool,
}

/// A network call of a step's command that the tracer denied, as the engine keeps
/// it for the build: the build stops after it ("Network policy of commands").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDenial {
    /// The step key.
    pub key: StepKey,
    /// The task of the step, when the run has one.
    pub task: Option<TaskLabel>,
    /// The position of the step in its task's run, counting from zero.
    pub position: u32,
    /// The command: the argument vector joined with spaces.
    pub command: String,
    /// The step's network rules, as the denial names them, such as
    /// `network=False`.
    pub rules: String,
    /// The denied call, as the tracer reported it.
    pub denial: NetworkDenial,
    /// The names that the command looked up and that answered the address of
    /// the denied call's destination, sorted; empty when none did. Live data,
    /// never stored.
    pub hosts: Vec<String>,
}

impl fmt::Display for StepDenial {
    /// Two lines: `network call denied: ` and the denied call, with the names
    /// looked up that answered its destination as [`denial_text`] writes them,
    /// then `the step's network rules: ` and the rules.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(
            f,
            "network call denied: {}\nthe step's network rules: {}",
            denial_text(&self.denial, &self.hosts),
            self.rules
        )
    }
}

/// What every task of a build shares to run, check, and record its steps.
pub struct Engine<'a> {
    /// Runs and traces the commands.
    tracer: &'a dyn Tracer,
    /// Holds the step records.
    store: &'a Store,
    /// Where live output goes, under `kizz run`.
    echo: &'a dyn EchoSink,
    /// Stops a running command when set.
    cancel: Cancellation,
    /// The caller's home directory, which a leading `~/` in a pattern means.
    home: Option<AbsolutePath>,
    /// The file states and hashes of the build.
    states: FileStates,
    /// The `always` steps that already ran in the build, by step key, with their
    /// result, which is `None` until the run ends.
    always_ran: Mutex<HashMap<StepKey, Option<Result<StepOutcome, StepError>>>>,
    /// The results of the build that were not cached, by step key.
    not_cached: Mutex<HashMap<StepKey, NotCachedRun>>,
    /// The tracer failures of the build, by step key: a step whose request the
    /// tracer failed returns the same failure every later time it comes up in the
    /// build, before the cache check, without a decision and without asking the
    /// tracer again.
    tracer_failed: Mutex<HashMap<StepKey, StepError>>,
    /// The identity of the build.
    build: BuildId,
    /// The warnings for steps that re-ran in consecutive builds for the same
    /// self-inflicted reason, in the order they ran.
    warnings: Mutex<Vec<RepeatedWarning>>,
    /// Whether a run that made system calls that the tracer does not know is cached
    /// as if it had made none.
    cache_unknown_system_calls: bool,
    /// The runs of the build that made system calls that the tracer does not know,
    /// in the order they ended.
    unknown_calls: Mutex<Vec<UnknownCalls>>,
    /// The runs of the build under `network=False` that looked names up, in the
    /// order they ended.
    lookups_refused: Mutex<Vec<StepLookupsRefused>>,
    /// The first network call of the build that the tracer denied, which
    /// cancelled the build.
    denial: OnceLock<StepDenial>,
    /// Whether a task run that leaves a step unchecked fails when its program
    /// ends, as `kizz build --fail-unchecked` asks.
    fail_unchecked: bool,
    /// The command that runs the engine, as messages name it with one of its
    /// options: `kizz build` unless [`Engine::with_command_name`] sets another, such
    /// as `kizz run`.
    command_name: &'static str,
    /// The step keys whose recorded machine state the build already compared, or
    /// whose step ran in the build. The machine state is compared at most once per
    /// step key and build, so a step that names a part that changes all the time,
    /// such as `memory`, runs at most once per build, and the build still settles.
    machine_compared: Mutex<HashSet<StepKey>>,
    /// How long a lock of the shared state above may stay held by another holder
    /// before the step or the reader that waits for it fails: [`LOCK_PATIENCE`]
    /// unless [`Engine::with_lock_patience`] sets another.
    lock_patience: Duration,
    /// Whether every step runs, as if it were marked `always`, and is still
    /// recorded, as `kizz run --no-cache` asks.
    no_cache: bool,
    /// Which commands' output is echoed live: every command's, as `kizz run` asks,
    /// or none, as in a build, whatever `stream` says.
    live_output: LiveOutput,
    /// Whether every request asks for the process tree and each task run keeps the
    /// commands of its steps for the observation report, as `kizz run --output`
    /// asks.
    report: ReportKeeping,
    /// The fetch cache of the build: the scheme registry, the memo of the fetched
    /// sources, the offline switch and the wall clock that ages their checks.
    fetch: FetchCache<'a>,
    /// Answers whether an interactive task can have the terminal: kizz's own
    /// standard input unless [`Engine::with_terminal_check`] sets another.
    terminal: &'a dyn TerminalCheck,
    /// The resolvers of the invocation, asked for the first time a step with a
    /// list of rules runs: none unless [`Engine::with_name_lookups`] gives them.
    name_lookups: &'a dyn NameLookups,
    /// The shared name cache of the invocation, made on first use; the miss hook
    /// of each command's live list holds it too.
    names: OnceLock<Arc<NameCache>>,
    /// The nameservers of the system's `resolv.conf`, the allowed DNS servers of
    /// each command's endpoint, asked for the first time a traced command gets its
    /// endpoint: none unless [`Engine::with_system_nameservers`] gives them.
    system_nameservers: &'a dyn SystemNameservers,
    /// The nameservers once asked for.
    nameservers: OnceLock<Vec<IpAddr>>,
    /// The factory of the DNS endpoint of each traced command and the addresses
    /// of the extra DNS servers, which every command may ask: none unless
    /// [`Engine::with_dns_endpoints`] gives them, so that no DNS is intercepted.
    dns: Option<(&'a dyn EndpointFactory, Vec<IpAddr>)>,
}

/// The resolvers of an engine that was given none.
static NO_NAME_LOOKUPS: Vec<Arc<dyn NameLookup>> = Vec::new();

/// The nameservers of an engine that was given none.
static NO_NAMESERVERS: Vec<IpAddr> = Vec::new();

/// Why an interactive task cannot have the terminal: the precondition that failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{reason}")]
pub struct NoTerminal {
    /// The precondition that failed, as the task's failure names it, such as
    /// "kizz's standard input is not a terminal".
    pub reason: String,
}

/// Answers, before any of an interactive task's program runs, whether the task
/// can have the terminal ("Interactive tasks", the terminal check).
pub trait TerminalCheck: Sync {
    /// `Ok` when every precondition holds, else the one that failed.
    ///
    /// # Errors
    ///
    /// A [`NoTerminal`] that names the precondition that failed.
    fn check(&self) -> Result<(), NoTerminal>;
}

/// The terminal check of kizz itself: its standard input must be a terminal.
/// Standard input that is closed, `/dev/null`, a pipe or a file fails it.
#[derive(Debug, Clone, Copy, Default)]
pub struct StandardInput;

impl TerminalCheck for StandardInput {
    fn check(&self) -> Result<(), NoTerminal> {
        if io::stdin().is_terminal() {
            Ok(())
        } else {
            Err(NoTerminal {
                reason: "kizz's standard input is not a terminal".to_owned(),
            })
        }
    }
}

impl fmt::Debug for Engine<'_> {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("Engine")
            .field("store", &self.store)
            .field("home", &self.home)
            .field("states", &self.states)
            .field("always_ran", &self.always_ran)
            .field("not_cached", &self.not_cached)
            .field("tracer_failed", &self.tracer_failed)
            .field("build", &self.build)
            .field("warnings", &self.warnings)
            .field(
                "cache_unknown_system_calls",
                &self.cache_unknown_system_calls,
            )
            .field("unknown_calls", &self.unknown_calls)
            .field("denial", &self.denial)
            .field("fail_unchecked", &self.fail_unchecked)
            .field("command_name", &self.command_name)
            .field("machine_compared", &self.machine_compared)
            .field("lock_patience", &self.lock_patience)
            .field("no_cache", &self.no_cache)
            .field("live_output", &self.live_output)
            .field("report", &self.report)
            .field("fetch", &self.fetch)
            .finish_non_exhaustive()
    }
}

/// What the engine's field `always_ran` holds, as a [`LockError`] names it.
const ALWAYS_RAN: &str = "the results of the build's `always` steps";

/// What the engine's field `not_cached` holds, as a [`LockError`] names it.
const NOT_CACHED: &str = "the build's results that were not cached";

/// What the engine's field `tracer_failed` holds, as a [`LockError`] names it.
const TRACER_FAILED: &str = "the build's tracer failures";

/// What the engine's field `warnings` holds, as a [`LockError`] names it.
const WARNINGS: &str = "the build's warnings for repeated reasons";

/// What the engine's field `unknown_calls` holds, as a [`LockError`] names it.
const UNKNOWN_CALLS: &str = "the build's runs that made unknown system calls";

/// What the engine's field `lookups_refused` holds, as a [`LockError`] names it.
const LOOKUPS_REFUSED: &str = "the build's runs whose lookups were refused";

/// What the engine's field `machine_compared` holds, as a [`LockError`] names it.
const MACHINE_COMPARED: &str = "the build's compared machine states";

/// The error of an interactive step that reaches a step executor that may not run
/// one, as in every build.
const INTERACTIVE_REFUSED: &str = "an interactive command runs only under `kizz run`, in a task \
                                   marked `interactive=true`, so it did not start";

/// Lock `mutex`, which guards `what`, whether or not a thread panicked while
/// holding it, with `kizz_threads::lock_within`, which never panics, waiting at
/// most `patience` while another holder keeps it.
fn lock<'m, T>(
    mutex: &'m Mutex<T>,
    what: &'static str,
    patience: Duration,
) -> Result<MutexGuard<'m, T>, LockError> {
    kizz_threads::lock_within(mutex, what, patience)
}

/// [`lock`], with a lock that stays held as the error of the step.
fn step_lock<'m, T>(
    mutex: &'m Mutex<T>,
    what: &'static str,
    patience: Duration,
) -> Result<MutexGuard<'m, T>, StepError> {
    lock(mutex, what, patience).map_err(StepError::new)
}

impl<'a> Engine<'a> {
    /// An engine for one build that runs commands with `tracer`, echoes live output
    /// to `echo`, stops commands when `cancel` is set, stores records in `store`,
    /// expands `~/` in patterns to `home`, the caller's home directory, and runs its
    /// parallel work, hashing included, on `pool`.
    #[must_use]
    pub fn new(
        tracer: &'a dyn Tracer,
        store: &'a Store,
        echo: &'a dyn EchoSink,
        cancel: Cancellation,
        home: Option<AbsolutePath>,
        pool: &WorkerPool,
    ) -> Self {
        Self {
            tracer,
            store,
            echo,
            fetch: FetchCache::new(store, cancel.clone()),
            cancel,
            home,
            states: FileStates::new(pool.clone()),
            always_ran: Mutex::new(HashMap::new()),
            not_cached: Mutex::new(HashMap::new()),
            tracer_failed: Mutex::new(HashMap::new()),
            build: next_build(),
            warnings: Mutex::new(Vec::new()),
            cache_unknown_system_calls: false,
            unknown_calls: Mutex::new(Vec::new()),
            lookups_refused: Mutex::new(Vec::new()),
            denial: OnceLock::new(),
            fail_unchecked: false,
            command_name: "kizz build",
            machine_compared: Mutex::new(HashSet::new()),
            lock_patience: LOCK_PATIENCE,
            no_cache: false,
            live_output: LiveOutput::Nothing,
            report: ReportKeeping::Nothing,
            terminal: &StandardInput,
            name_lookups: &NO_NAME_LOOKUPS,
            names: OnceLock::new(),
            system_nameservers: &NO_NAMESERVERS,
            nameservers: OnceLock::new(),
            dns: None,
        }
    }

    /// The engine, whose shared name cache asks the resolvers of `lookups` for the
    /// host names of the steps' network rules. They are asked for only when a
    /// step with a list of rules is about to run. Without it, no resolver is
    /// asked and every name of a rule is unresolved.
    #[must_use]
    pub fn with_name_lookups(
        mut self,
        lookups: &'a dyn NameLookups,
    ) -> Self {
        self.name_lookups = lookups;
        self
    }

    /// The shared name cache, which the first call makes with the resolvers and
    /// their clock.
    fn name_cache(&self) -> &Arc<NameCache> {
        self.names.get_or_init(|| {
            Arc::new(NameCache::new(
                self.name_lookups.lookups(),
                self.name_lookups.clock(),
            ))
        })
    }

    /// The engine, whose DNS endpoints allow the nameservers that `nameservers`
    /// gives, as DNS servers of the system. They are asked for once, when the first
    /// traced command gets its endpoint. No allow-list holds them: port 53 is
    /// allowed only by a rule. Without it, no nameserver is a DNS server.
    #[must_use]
    pub fn with_system_nameservers(
        mut self,
        nameservers: &'a dyn SystemNameservers,
    ) -> Self {
        self.system_nameservers = nameservers;
        self
    }

    /// The nameservers of the system, which the first call asks for.
    fn system_nameservers(&self) -> &[IpAddr] {
        self.nameservers
            .get_or_init(|| self.system_nameservers.nameservers())
    }

    /// The engine, which opens a DNS endpoint with `endpoints` for each traced
    /// command that is about to run, and redirects the command's DNS to it
    /// ("DNS interception" in `architecture.md`). The command's decider allows,
    /// besides the system's nameservers, the servers at `extra_servers`: the
    /// addresses of `--dns-server` and `KIZZ_DNS_SERVERS`. Without it, no DNS is
    /// intercepted. A cache hit and an untraced command open no endpoint.
    #[must_use]
    pub fn with_dns_endpoints(
        mut self,
        endpoints: &'a dyn EndpointFactory,
        extra_servers: Vec<IpAddr>,
    ) -> Self {
        self.dns = Some((endpoints, extra_servers));
        self
    }

    /// The DNS redirect of the traced command of `step`, whose request asks for
    /// `network`: its endpoint, opened now for its own decider, or `None` when
    /// the engine intercepts no DNS. The request holds it, so the endpoint lives
    /// until the command's result is read.
    fn command_dns(
        &self,
        step: &StepSpec,
        network: &NetworkAccess,
    ) -> Option<Arc<CommandRedirect>> {
        let (endpoints, extra) = self.dns.as_ref()?;
        let servers = DnsServers {
            system: self.system_nameservers().to_vec(),
            extra: extra.clone(),
        };
        Some(command_decider_redirect(
            *endpoints,
            &step.network,
            network,
            || Arc::clone(self.name_cache()),
            servers,
        ))
    }

    /// The network access of the command of `step`, which is about to run traced.
    /// For a list of rules, the step's names are warmed in the shared cache first,
    /// and the step fails when one of them is unresolved; the allow-list then holds
    /// this step's rules alone, with no port 53 unless a rule gives it. The cache
    /// is read here into the command's own live list, which grants may only
    /// extend while the command runs: a name whose addresses all expired between
    /// the warm and this reading fails the step too. A check of the list that
    /// finds nothing re-reads the cache for the step's names, with no lookup
    /// ([`NetworkPolicy::follow_cache`]).
    fn network_access(
        &self,
        step: &StepSpec,
    ) -> Result<NetworkAccess, StepError> {
        let rules = match &step.network {
            NetworkPolicy::Deny => return Ok(NetworkAccess::Deny),
            NetworkPolicy::AllowAll => return Ok(NetworkAccess::AllowAll),
            NetworkPolicy::Rules(rules) => rules,
        };
        let cache = self.name_cache();
        let unresolved = cache
            .warm(rules.iter().map(|rule| &rule.host))
            .map_err(StepError::new)?;
        if !unresolved.is_empty() {
            return Err(StepError::new(unresolved_message(cache, &unresolved)));
        }
        let list = step
            .network
            .activate(cache)
            .map_err(|expired| StepError::new(unresolved_message(cache, &expired)))?;
        step.network.follow_cache(Arc::clone(cache), &list);
        Ok(NetworkAccess::Allow(list))
    }

    /// The engine, which asks `terminal` whether an interactive task can have the
    /// terminal, instead of looking at kizz's own standard input
    /// ([`StandardInput`]). Tests answer without a terminal.
    #[must_use]
    pub const fn with_terminal_check(
        mut self,
        terminal: &'a dyn TerminalCheck,
    ) -> Self {
        self.terminal = terminal;
        self
    }

    /// Whether an interactive task can have the terminal, as the engine's
    /// [`TerminalCheck`] answers, once per run of such a task.
    pub(crate) fn check_terminal(&self) -> Result<(), NoTerminal> {
        self.terminal.check()
    }

    /// The engine, for a build that kizz runs in the directory `dir`: the preload
    /// file `dir/.kizz.json` is never a dependency of any step or task ("Never a
    /// dependency" in the architecture). Every access to it is left out of step
    /// records and counted with the ignored ones, its entry is left out of the
    /// listings of `dir` that are recorded and compared, and a task program may not
    /// write it: a build's task programs fail at such a write ([`FileStates::run_file`]).
    /// A command's write of it makes no last writer and no learned-order edge. A
    /// `.kizz.json` anywhere else is an ordinary file. No option, setting, or
    /// pattern changes this.
    #[must_use]
    pub fn with_run_directory(
        mut self,
        dir: &Path,
    ) -> Self {
        self.states = self.states.with_run_directory(dir);
        self
    }

    /// The engine, whose readers and steps wait at most `patience` for its shared
    /// state while another holder keeps it locked, and then fail with a
    /// [`LockError`] or a step error, instead of [`LOCK_PATIENCE`]. Tests use a
    /// short patience to reach those errors without waiting for the default.
    #[must_use]
    pub const fn with_lock_patience(
        mut self,
        patience: Duration,
    ) -> Self {
        self.lock_patience = patience;
        self.fetch.set_lock_patience(patience);
        self
    }

    /// The engine, whose fetches of remote modules and files reach upstream through
    /// the fetchers of `registry`, one per scheme, which the binary builds from the
    /// fetchers it is compiled with. Without it, the registry is empty, and every
    /// source fails with the error that lists the supported schemes. The registry
    /// is in no step key or record.
    #[must_use]
    pub fn with_fetchers(
        mut self,
        registry: Registry,
    ) -> Self {
        self.fetch.set_registry(registry);
        self
    }

    /// The engine, whose fetches never check upstream when `offline` is set, and
    /// use the content of the fetch store instead. Without it, the build is online.
    /// The switch is in no step key or record.
    #[must_use]
    pub const fn with_offline(
        mut self,
        offline: bool,
    ) -> Self {
        self.fetch.set_offline(offline);
        self
    }

    /// The engine, whose fetch cache ages the checks of fetched sources by `clock`
    /// instead of the system's wall clock, as tests ask.
    #[must_use]
    pub fn with_wall_clock(
        mut self,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        self.fetch.set_clock(clock);
        self
    }

    /// The fetch cache of the build, through which remote modules, fetched files
    /// and mirrors reach upstream.
    #[must_use]
    pub const fn fetch_cache(&self) -> &FetchCache<'a> {
        &self.fetch
    }

    /// The warnings of the `"warn"` failure policy so far: each stored copy that a
    /// fetch used because upstream gave no answer, one per source, in order, for
    /// the caller to print and repeat in the summary.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the warnings stay locked.
    pub fn fetch_warnings(&self) -> Result<Vec<FetchWarning>, LockError> {
        self.fetch.warnings()
    }

    /// The notices of remote `load()`s so far: each remote module whose content
    /// changed since the previous build, and each fragment option that fell back to
    /// its built-in default because a variable was unset or empty, each once, in
    /// order, for the caller to print and repeat in the summary.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the notices stay locked.
    pub fn load_notices(&self) -> Result<Vec<LoadNotice>, LockError> {
        self.fetch.notices()
    }

    /// Hold the build's warnings for repeated reasons locked until the returned
    /// guard is dropped, so a test of a caller can reach what a reader does when
    /// the engine's state stays locked; only builds with debug assertions, such as
    /// tests, have it.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the warnings stay locked for the engine's patience.
    #[cfg(debug_assertions)]
    pub fn hold_warnings(&self) -> Result<impl Sized + '_, LockError> {
        lock(&self.warnings, WARNINGS, self.lock_patience)
    }

    /// The engine, which caches the result of a run that made system calls that
    /// the tracer does not know, as if it had made none, when `cache` is set, as
    /// `kizz build --cache-unknown-syscalls` asks. Without it, such a result is not
    /// cached unless no other reason applies. The option is in no step key or
    /// record.
    #[must_use]
    pub const fn with_cache_unknown_system_calls(
        mut self,
        cache: bool,
    ) -> Self {
        self.cache_unknown_system_calls = cache;
        self
    }

    /// Whether the engine caches the results of runs that made system calls that
    /// the tracer does not know.
    #[must_use]
    pub const fn caches_unknown_system_calls(&self) -> bool {
        self.cache_unknown_system_calls
    }

    /// The engine, which runs every step as if it were marked `always` when
    /// `no_cache` is set, as `kizz run --no-cache` asks: no cache check decides
    /// whether a step runs, every result is still recorded as usual, and the reason
    /// of a step that has a record names the option, unless the step is marked
    /// `always` or its task `cache=never`. Nothing makes a step cached that would
    /// run without it. The option is in no step key or record.
    #[must_use]
    pub const fn with_no_cache(
        mut self,
        no_cache: bool,
    ) -> Self {
        self.no_cache = no_cache;
        self
    }

    /// The engine, which echoes every command's output live when `echo` is set, as
    /// `kizz run` asks. Without it, as in a build, no command's output is echoed,
    /// even that of a `run()` with `stream = True`. The option is in no step key or
    /// record.
    #[must_use]
    pub const fn with_echo_every_step(
        mut self,
        echo: bool,
    ) -> Self {
        self.live_output = if echo {
            LiveOutput::Every
        } else {
            LiveOutput::Nothing
        };
        self
    }

    /// The engine, which asks the tracer for the process tree of every command and
    /// keeps the commands of each task run for the observation report when `report`
    /// is set, as `kizz run --output` asks (see [`TaskSteps::commands`]). Without
    /// it, no request asks for the tree and nothing more is kept. The option is in
    /// no step key or record.
    #[must_use]
    pub const fn with_report(
        mut self,
        report: bool,
    ) -> Self {
        self.report = if report {
            ReportKeeping::Commands
        } else {
            ReportKeeping::Nothing
        };
        self
    }

    /// Whether the engine keeps what the observation report needs.
    #[must_use]
    pub const fn reports(&self) -> bool {
        matches!(self.report, ReportKeeping::Commands)
    }

    /// The tracer that runs the commands, whose error-name query names the
    /// outcomes of a report.
    pub(crate) fn tracer(&self) -> &'a dyn Tracer {
        self.tracer
    }

    /// The runs of the build that made system calls that the tracer does not know,
    /// in the order they ended, each with whether its result was cached.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the runs stay locked.
    pub fn unknown_system_calls(&self) -> Result<Vec<UnknownCalls>, LockError> {
        Ok(lock(&self.unknown_calls, UNKNOWN_CALLS, self.lock_patience)?.clone())
    }

    /// The runs of the build under `network=False` whose command looked names up,
    /// each refused, in the order they ended, each with its names and whether its
    /// result was cached. A cache hit is no run, so it adds nothing.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the runs stay locked.
    pub fn lookups_refused(&self) -> Result<Vec<StepLookupsRefused>, LockError> {
        Ok(lock(&self.lookups_refused, LOOKUPS_REFUSED, self.lock_patience)?.clone())
    }

    /// The engine, which makes a task run that leaves a step unchecked fail when
    /// its program ends, when `fail` is set, as `kizz build --fail-unchecked` asks.
    /// Without it, an unchecked step only warns. The option is in no step key or
    /// record.
    #[must_use]
    pub const fn with_fail_unchecked(
        mut self,
        fail: bool,
    ) -> Self {
        self.fail_unchecked = fail;
        self
    }

    /// Whether a task run that leaves a step unchecked fails.
    #[must_use]
    pub const fn fails_unchecked(&self) -> bool {
        self.fail_unchecked
    }

    /// The engine, whose messages name the command that runs it as `name`, such as
    /// `kizz run`, with the option they mention, as in the failure of a task that
    /// `--fail-unchecked` fails. Without it, they name `kizz build`. The name is in
    /// no step key or record.
    #[must_use]
    pub const fn with_command_name(
        mut self,
        name: &'static str,
    ) -> Self {
        self.command_name = name;
        self
    }

    /// The command that runs the engine, as messages name it: `kizz build` unless
    /// [`Engine::with_command_name`] set another.
    #[must_use]
    pub const fn command_name(&self) -> &'static str {
        self.command_name
    }

    /// The identity of the build.
    #[must_use]
    pub const fn build(&self) -> BuildId {
        self.build
    }

    /// Whether cancellation was requested, so the build starts nothing new.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// The first network call of the build that the tracer denied, which
    /// cancelled the build, or `None` when the tracer denied none.
    #[must_use]
    pub fn denial(&self) -> Option<&StepDenial> {
        self.denial.get()
    }

    /// Keep `denial`, unless the build already keeps an earlier one, and request
    /// the cancellation of the build: no further step starts, and running ones
    /// stop.
    fn deny(
        &self,
        denial: StepDenial,
    ) {
        // The first denial wins; a later one in the same build is only its
        // step's failure.
        let _first = self.denial.set(denial);
        self.cancel.cancel();
    }

    /// The store that holds the build's records.
    #[must_use]
    pub(crate) const fn store(&self) -> &'a Store {
        self.store
    }

    /// The warnings for steps that re-ran in consecutive builds for the same
    /// self-inflicted reason, in the order they ran, one per step.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the warnings stay locked.
    pub fn warnings(&self) -> Result<Vec<RepeatedWarning>, LockError> {
        Ok(lock(&self.warnings, WARNINGS, self.lock_patience)?.clone())
    }

    /// Keep `warning`, unless the same step already has one in this build.
    fn warn(
        &self,
        warning: RepeatedWarning,
    ) -> Result<(), StepError> {
        let mut warnings = step_lock(&self.warnings, WARNINGS, self.lock_patience)?;
        let known = warnings.iter().any(|known| {
            known.task.as_ref().map(|task| &task.task)
                == warning.task.as_ref().map(|task| &task.task)
                && known.position == warning.position
                && known.command == warning.command
        });
        if !known {
            warnings.push(warning);
        }
        Ok(())
    }

    /// The number of files whose content this engine has hashed, to record steps
    /// and to check the cache.
    #[must_use]
    pub fn files_hashed(&self) -> u64 {
        self.states.files_hashed()
    }

    /// The file states and hashes of the build.
    #[must_use]
    pub const fn file_states(&self) -> &FileStates {
        &self.states
    }

    /// Store the program of the task `task` as the last writer of each file in
    /// `changes`, the files it changed through `fs.write` and `fs.write_json` in this
    /// build, with the time of each change, and drop their cached hashes. A file
    /// whose last writer wrote it later, such as a step that the program ran after
    /// its write, keeps that writer, and a device gets no last writer (see
    /// [`is_device_state`]). The preload file of the directory where kizz runs is
    /// never among `changes`, because a task program may not write it.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] when a record cannot be read or written.
    pub fn program_wrote(
        &self,
        task: &TaskId,
        changes: &FileChanges,
    ) -> Result<(), StoreError> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut written = Accesses::new();
        for file in changes.files() {
            written.record(file.path.clone(), AccessKind::Write);
        }
        self.states.forget_written(&written);
        let mut txn = self.store.write()?;
        for file in changes.files() {
            if is_device(file.path.as_path()) {
                continue;
            }
            let key = PathKey(file.path.as_path().to_path_buf());
            if txn
                .get::<LastWriter>(&key)?
                .is_some_and(|entry| entry.written_at_nanos > file.at_nanos)
            {
                continue;
            }
            txn.put(&key, &LastWriter {
                task: task.clone(),
                by: WrittenBy::Program,
                build: self.build,
                written_at_nanos: file.at_nanos,
            })?;
        }
        txn.commit()
    }

    /// The steps of the build whose last result was not cached, with why, sorted by
    /// step key.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the results stay locked.
    pub fn not_cached(&self) -> Result<Vec<(StepKey, NotCachedReason)>, LockError> {
        let mut steps: Vec<_> = lock(&self.not_cached, NOT_CACHED, self.lock_patience)?
            .iter()
            .map(|(key, run)| (*key, run.why.clone()))
            .collect();
        steps.sort_by_key(|(key, _)| *key);
        Ok(steps)
    }

    /// Whether a result was explicitly untraced, so it needs no incomplete-trace warning.
    ///
    /// # Errors
    ///
    /// Returns a lock error when the build's results stay locked.
    pub fn was_untraced(
        &self,
        key: &StepKey,
    ) -> Result<bool, LockError> {
        Ok(lock(&self.not_cached, NOT_CACHED, self.lock_patience)?
            .get(key)
            .is_some_and(|run| run.untraced))
    }

    /// The step executor of one run of a task program whose hash is `program` and
    /// whose directory is `task_dir`, without a task identity: its steps are checked,
    /// run, recorded, and explained, but no step position, last writer, or task
    /// record is stored for them, and no task becomes an owner of their records,
    /// whose other owners are kept. Builds use [`Engine::task_for`].
    #[must_use]
    pub fn task(
        &self,
        program: ProgramHash,
        task_dir: AbsolutePath,
    ) -> TaskSteps<'_> {
        TaskSteps {
            engine: self,
            program,
            task_dir,
            identity: None,
            occurrences: Cell::new(Occurrences::new()),
            keys: Cell::new(Vec::new()),
            decisions: Cell::new(Vec::new()),
            cached_positions: Cell::new(Vec::new()),
            hits: Cell::new(Vec::new()),
            cache_never: false,
            interactive: false,
            commands: Cell::new(Vec::new()),
            events: &NoStepEvents,
        }
    }

    /// The step executor of one run of the task `identity`, which stores the step
    /// positions and last writers of its steps, makes the task an owner of the
    /// record of every step it runs or finds cached, and stores its task record when
    /// the run ends with [`TaskSteps::finish`].
    #[must_use]
    pub fn task_for(
        &self,
        identity: TaskIdentity,
    ) -> TaskSteps<'_> {
        TaskSteps {
            engine: self,
            program: identity.program,
            task_dir: identity.dir.clone(),
            identity: Some(identity),
            occurrences: Cell::new(Occurrences::new()),
            keys: Cell::new(Vec::new()),
            decisions: Cell::new(Vec::new()),
            cached_positions: Cell::new(Vec::new()),
            hits: Cell::new(Vec::new()),
            cache_never: false,
            interactive: false,
            commands: Cell::new(Vec::new()),
            events: &NoStepEvents,
        }
    }

    /// The result of the `always` step `key` when it already ran in this build, as
    /// a result that did not run; otherwise mark it as running and return `None`.
    fn first_always_result(
        &self,
        key: StepKey,
    ) -> Result<Option<Result<StepOutcome, StepError>>, StepError> {
        let mut ran = step_lock(&self.always_ran, ALWAYS_RAN, self.lock_patience)?;
        Ok(match ran.get(&key) {
            Some(Some(result)) => Some(result.clone()),
            Some(None) => {
                Some(Err(StepError::new(
                    "an `always` step came up again while its one run in the build had not ended",
                )))
            },
            None => {
                ran.insert(key, None);
                None
            },
        })
    }

    /// Keep `result`, the result of the one run of the `always` step `key` in this
    /// build, to return every later time the step comes up in the build.
    fn finish_always(
        &self,
        key: StepKey,
        result: &Result<StepOutcome, StepError>,
    ) -> Result<(), StepError> {
        let result = result.clone().map(|outcome| {
            StepOutcome {
                cached: true,
                ..outcome
            }
        });
        step_lock(&self.always_ran, ALWAYS_RAN, self.lock_patience)?.insert(key, Some(result));
        Ok(())
    }

    /// Take back what the step `key` marked in the build's memories, as `marks`
    /// says, before it failed without being noted as ran: its `always` run, which
    /// had not ended, and its compared machine state. So a later pass evaluates the
    /// call again, with the cache check, instead of returning a result of a run that
    /// never started.
    fn forget_marks(
        &self,
        key: StepKey,
        marks: Marks,
    ) -> Result<(), StepError> {
        if marks.always {
            let mut ran = step_lock(&self.always_ran, ALWAYS_RAN, self.lock_patience)?;
            if matches!(ran.get(&key), Some(None)) {
                ran.remove(&key);
            }
        }
        if marks.compared {
            step_lock(&self.machine_compared, MACHINE_COMPARED, self.lock_patience)?.remove(&key);
        }
        Ok(())
    }

    /// The tracer failure that a run of the step `key` met earlier in this build,
    /// if one did.
    fn tracer_failure(
        &self,
        key: StepKey,
    ) -> Result<Option<StepError>, StepError> {
        Ok(
            step_lock(&self.tracer_failed, TRACER_FAILED, self.lock_patience)?
                .get(&key)
                .cloned(),
        )
    }

    /// Keep `failure`, the tracer failure of the run of the step `key`, to return
    /// every later time the step comes up in the build.
    fn remember_tracer_failure(
        &self,
        key: StepKey,
        failure: &StepError,
    ) -> Result<(), StepError> {
        step_lock(&self.tracer_failed, TRACER_FAILED, self.lock_patience)?
            .insert(key, failure.clone());
        Ok(())
    }
}

/// The step executor of one run of a task program.
pub struct TaskSteps<'a> {
    /// The engine.
    engine: &'a Engine<'a>,
    /// The hash of the task program.
    program: ProgramHash,
    /// The task directory, at which relative patterns are anchored.
    task_dir: AbsolutePath,
    /// The task's identity, when the run stores step positions, last writers, and a
    /// task record.
    identity: Option<TaskIdentity>,
    /// Counts identical commands in the run.
    occurrences: Cell<Occurrences>,
    /// The key of each step of the run, in order.
    keys: Cell<Vec<StepKey>>,
    /// What the build decided about each step of the run, in order.
    decisions: Cell<Vec<StepDecision>>,
    /// The step positions of the cached steps, stored by [`TaskSteps::finish`],
    /// which also makes the task an owner of the record each of them names.
    cached_positions: Cell<Vec<(PositionKey, StepPosition)>>,
    /// The keys of the cache hits whose record the hit did not write, one entry per
    /// hit, which [`TaskSteps::finish`] stamps and counts in its transaction.
    hits: Cell<Vec<StepKey>>,
    /// Whether the task is marked `cache=never`, so every step runs as if it were
    /// marked `always`.
    cache_never: bool,
    /// Whether the steps are those of a task marked `interactive=true` that `kizz
    /// run` runs: every step then runs untraced, never checks the cache and never
    /// replays, and a step marked interactive may keep the terminal. Otherwise a
    /// step marked interactive is refused and never run, as in every build.
    interactive: bool,
    /// The command of each step of the run that reached a decision, and of each
    /// step whose bare program name has no `PATH`, in order, with its step key and
    /// the changed inputs that made it run, kept for the observation report only
    /// when the engine writes one ([`Engine::with_report`]).
    commands: Cell<Vec<(StepKey, CommandInput, Vec<ChangedInput>)>>,
    /// Follows the steps as they start or come from the cache.
    events: &'a dyn StepEvents,
}

impl fmt::Debug for TaskSteps<'_> {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("TaskSteps")
            .field("engine", &self.engine)
            .field("program", &self.program)
            .field("task_dir", &self.task_dir)
            .field("identity", &self.identity)
            .field("keys", &cells::cloned(&self.keys))
            .field("decisions", &cells::cloned(&self.decisions))
            .field("cache_never", &self.cache_never)
            .field("interactive", &self.interactive)
            .finish_non_exhaustive()
    }
}

/// What is known about a step before it runs.
struct Pending {
    /// The step key.
    key: StepKey,
    /// The number of identical commands earlier in the run.
    occurrence: u32,
    /// Why the step runs.
    reason: RunReason,
    /// The step's ignore patterns.
    ignore: PathPatterns,
    /// The step's `track` patterns.
    track: PathPatterns,
    /// The position of the step in the task's run.
    position: u32,
    /// Why the step runs, explained.
    explanation: Explanation,
    /// The self-inflicted inputs that made the step run in its task's previous
    /// build, for its step position.
    carried: Vec<PathBuf>,
    /// The duration of the record that the cache check compared the step with, in
    /// nanoseconds, when it compared one.
    previous_duration_nanos: Option<u64>,
}

/// Whether a step runs, as the cache check decided.
enum Decision {
    /// The step runs, for this reason; with the recorded state the cache check
    /// compared, when it compared one, and the duration of the record or result
    /// that holds that state, in nanoseconds.
    Run(RunReason, Option<Baseline>, Option<u64>),
    /// The record is a cache hit.
    Hit {
        /// The record.
        record: Box<StepRecord>,
        /// The comparison of its observations with the file system.
        checked: Checked,
        /// When the check began, in nanoseconds since the Unix epoch.
        checked_at_nanos: u64,
    },
    /// The record is a cache hit after restoring missing or modified pure outputs.
    Restore {
        /// The record.
        record: Box<StepRecord>,
        /// Observations refreshed after restoring the changed outputs.
        observations: Vec<Observation>,
        /// The outputs restored on disk.
        restored: Vec<RestorableOutput>,
        /// When restoration began, in nanoseconds since the Unix epoch.
        restored_at_nanos: u64,
    },
    /// A result of this build that was not cached is returned again, because
    /// nothing it touched changed.
    Replay(Result<StepOutcome, StepError>),
}

/// What a step marked in the build's memories before it was noted as ran, which
/// [`Engine::forget_marks`] takes back when the step fails before that point.
#[derive(Debug, Clone, Copy, Default)]
struct Marks {
    /// The step marked its `always` run in the build as started.
    always: bool,
    /// The step added its key to the build's compared machine states.
    compared: bool,
}

/// How a step that the cache check let run ended: before it was noted as ran, or
/// after.
enum Attempt {
    /// The step failed before it was noted as ran: kizz neither recorded it nor
    /// asked the tracer to run it, and it has no decision.
    NotStarted(StepError),
    /// The step was noted as ran, because kizz was about to record that its
    /// program is missing or not executable or to ask the tracer to run it, and
    /// this is its result.
    Ran(Result<StepOutcome, StepError>),
}

/// How a step ended, before its record is stored.
struct Finished {
    /// The program that ran, if one was found.
    program: Option<AbsolutePath>,
    /// Every path touched, the locations the lookup checked included.
    accesses: Accesses,
    /// How the command ended.
    exit: StepExit,
    /// The raw captured output.
    output: CapturedOutput,
    /// How long the command ran, measured with the monotonic clock.
    duration: Duration,
    /// The failure message of a missing or non-executable program, or of a command
    /// that could not start.
    failure: Option<String>,
    /// The first-read metadata the tracer noted, empty for a command that did not
    /// run.
    first_reads: FirstReads,
    /// The numbers of the system calls that the command made and that the tracer
    /// does not know, sorted and without repeats; empty for a command that did not
    /// run.
    unknown_system_calls: Vec<u32>,
    /// The connections that the command made, sorted and without repeats; empty
    /// for a command that did not run.
    connections: Vec<Connection>,
    /// The names that the command looked up through its intercepted DNS, or
    /// `None` when it looked nothing up or did not run.
    lookups: Option<LookupsRecord>,
    /// The Unix sockets that the command was refused softly under its step's
    /// `sockets` policy, or `None` when it was refused none or did not run.
    refused_sockets: Option<RefusedSocketsRecord>,
    /// The machine state that the command started with, queried right before the
    /// lookup of its program.
    machine: MachineStateRecord,
}

/// The machine state `state` that the tracer reported, as a record keeps it.
fn machine_record(state: &MachineState) -> MachineStateRecord {
    MachineStateRecord {
        kernel: state.kernel.as_ref().map(|kernel| {
            KernelRecord {
                release: kernel.release.clone(),
                version: kernel.version.clone(),
            }
        }),
        limits: state.limits.as_ref().map(|limits| {
            limits
                .iter()
                .map(|limit| {
                    LimitRecord {
                        resource: limit.resource.clone(),
                        soft: limit.soft,
                        hard: limit.hard,
                    }
                })
                .collect()
        }),
        affinity: state.affinity.clone(),
        memory: state.memory.map(|memory| {
            MemoryRecord {
                total: memory.total,
                available: memory.available,
            }
        }),
        filesystem: state.filesystem.map(|filesystem| {
            FileSystemRecord {
                kind: filesystem.kind,
                flags: filesystem.flags,
            }
        }),
        disk: state.disk.map(|disk| {
            DiskRecord {
                size: disk.size,
                free: disk.free,
            }
        }),
    }
}

/// The connection `connection` that the tracer reported, as a record keeps it:
/// an IPv4 or IPv6 connection by its address and port, without the protocol,
/// which is live data only and is never stored; a Unix socket by its path as
/// the command gave it, with the path that the tracer resolved it to when that
/// differs.
fn stored_connection(connection: &kizz_trace::Connection) -> Connection {
    match connection {
        kizz_trace::Connection::Ip(SocketAddr::V4(address), _) => {
            Connection::Ipv4 {
                address: address.ip().octets(),
                port: address.port(),
            }
        },
        kizz_trace::Connection::Ip(SocketAddr::V6(address), _) => {
            Connection::Ipv6 {
                address: address.ip().octets(),
                port: address.port(),
                scope: address.scope_id(),
            }
        },
        kizz_trace::Connection::UnixPath(path, resolved) => {
            Connection::UnixPath {
                path: path.as_path().to_path_buf(),
                resolved: resolved
                    .as_ref()
                    .map(|resolved| resolved.as_path().to_path_buf()),
            }
        },
        kizz_trace::Connection::UnixAbstract(name) => {
            Connection::UnixAbstract { name: name.clone() }
        },
    }
}

/// The connections `connections` that the tracer reported, as a record keeps them:
/// sorted and without repeats, so that two that differ only in their protocol
/// are stored as one.
fn stored_connections(connections: &BTreeSet<kizz_trace::Connection>) -> Vec<Connection> {
    connections
        .iter()
        .map(stored_connection)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The Unix sockets of the soft refusals `refusals` of kind
/// [`RefusalKind::UnixSocket`], as a record keeps them: each as a connection is
/// stored, sorted, without repeats and capped ([`RefusedSocketsRecord::of`]);
/// `None` when there is none. The other kinds stay live data only.
fn stored_refused_sockets(refusals: &BTreeSet<SoftRefusal>) -> Option<RefusedSocketsRecord> {
    RefusedSocketsRecord::of(
        refusals
            .iter()
            .filter(|refusal| refusal.kind == RefusalKind::UnixSocket)
            .map(|refusal| stored_connection(&refusal.target)),
    )
}

/// The names that `decider` recorded for its command, as a record keeps them:
/// sorted by name, with the lookups past the cap; `None` when the command looked
/// nothing up. They are never read by the cache check or hashed into a step key.
pub(crate) fn stored_lookups(decider: &CommandDecider) -> Option<LookupsRecord> {
    let names: Vec<StoredLookup> = decider
        .lookups()
        .into_iter()
        .map(|looked_up| {
            StoredLookup {
                name: looked_up.name,
                count: looked_up.count,
                addresses: looked_up.addresses.into_iter().map(LookupAddress).collect(),
                refused: match looked_up.outcome {
                    LookupOutcome::Answered => None,
                    LookupOutcome::Refused(reason) => Some(stored_refusal(reason)),
                },
            }
        })
        .collect();
    let omitted = decider.lookups_omitted();
    (!names.is_empty() || omitted != 0).then_some(LookupsRecord { names, omitted })
}

/// The refusal reason `reason` of a decider, as a record keeps it.
const fn stored_refusal(reason: RefusalReason) -> LookupRefusal {
    match reason {
        RefusalReason::Unlisted => LookupRefusal::Unlisted,
        RefusalReason::NetworkFalse => LookupRefusal::NetworkFalse,
        RefusalReason::NotAnAllowedDnsServer => LookupRefusal::NotAnAllowedDnsServer,
    }
}

/// A step error from a store error.
fn store_error(error: &StoreError) -> StepError {
    StepError::new(format_args!("cannot record the step in the cache: {error}"))
}

/// The paths in `checked`, as a list for messages.
fn checked_list(checked: &Accesses) -> String {
    checked
        .iter()
        .map(|(path, _)| path.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The message of a step whose program `name` the lookup did not find.
fn missing_program_message(
    name: &str,
    lookup: &ProgramLookup,
) -> String {
    let checked = checked_list(lookup.checked());
    match lookup {
        ProgramLookup::NotExecutable { candidate, .. } => {
            format!("program `{name}` is not executable: {candidate}; checked {checked}")
        },
        ProgramLookup::NotFound { .. } | ProgramLookup::Found { .. } => {
            format!(
                "program `{name}` was not found in the task environment's PATH; checked \
                 {checked}"
            )
        },
    }
}

/// The message of a step whose found program the tracer reports as missing or not
/// executable, as `error` says, with the locations `checked` that the lookup
/// checked, when it checked any.
fn missing_message(
    error: &TraceError,
    checked: Option<&str>,
) -> String {
    match checked {
        None => error.to_string(),
        Some(list) => format!("{error}; checked {list}"),
    }
}

/// The capture mode as the store records it.
const fn capture(mode: CaptureMode) -> Capture {
    match mode {
        CaptureMode::Split => Capture::Split,
        CaptureMode::Merged => Capture::Merged,
    }
}

/// Captured output as the store records it.
fn recorded_output(output: CapturedOutput) -> RecordedOutput {
    match output {
        CapturedOutput::Split { stdout, stderr } => RecordedOutput::Split { stdout, stderr },
        CapturedOutput::Merged { output } => RecordedOutput::Merged { output },
    }
}

/// Recorded output as the program receives it.
fn captured_output(output: RecordedOutput) -> CapturedOutput {
    match output {
        RecordedOutput::Split { stdout, stderr } => CapturedOutput::Split { stdout, stderr },
        RecordedOutput::Merged { output } => CapturedOutput::Merged { output },
    }
}

/// A duration in nanoseconds.
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// A time in nanoseconds since the Unix epoch.
fn epoch_nanos(time: SystemTime) -> u64 {
    nanos(
        time.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

/// Now, in nanoseconds since the Unix epoch.
fn now_nanos() -> u64 {
    epoch_nanos(SystemTime::now())
}

/// How a command that ran ended, as the store records it.
const fn step_exit(termination: Termination) -> StepExit {
    match termination {
        Termination::Exited(code) => StepExit::Exited { code },
        Termination::Signaled(signal) => StepExit::Signaled { signal },
    }
}

/// The output of `step` as its result and record keep it: `output`, or for a step
/// marked interactive, which kept the terminal and captured nothing, the empty
/// output of its capture mode, whatever the tracer gave.
fn kept_output(
    step: &StepSpec,
    output: CapturedOutput,
) -> CapturedOutput {
    if step.interactive {
        CapturedOutput::empty(step.capture)
    } else {
        output
    }
}

/// Check that the `stdin` file of `step`, if it has one, is a regular file that
/// kizz can read, before the cache check and before its command starts. An
/// interactive step, whose `stdin` the runtime refuses, is not checked.
///
/// # Errors
///
/// `stdin file <path>: <reason>` when the file is missing, is no regular file, or
/// cannot be opened for reading.
fn check_stdin_file(step: &StepSpec) -> Result<(), StepError> {
    let StepStdin::File(path) = &step.stdin else {
        return Ok(());
    };
    if step.interactive {
        return Ok(());
    }
    let failed = |reason: &dyn std::fmt::Display| {
        StepError::new(format_args!("stdin file {path}: {reason}"))
    };
    let metadata = std::fs::metadata(path.as_path()).map_err(|error| failed(&error))?;
    if !metadata.is_file() {
        return Err(failed(&"not a regular file"));
    }
    std::fs::File::open(path.as_path()).map_err(|error| failed(&error))?;
    Ok(())
}

/// The request that runs `step` with the found program `program`: its exact
/// arguments, environment, working directory, `stdin`, capture mode and echo,
/// which `live_output` decides, with the process tree only when `tree` is set,
/// which a build never asks for and `kizz run --output` does. An interactive step
/// keeps the terminal, with no `stdin` and no echo. The request asks for the
/// network access `network`: [`NetworkAccess::Deny`] for a step without
/// `network`, [`NetworkAccess::AllowAll`] for one with `network=True`, and the
/// step's own [`NetworkAccess::Allow`] list for one with rules
/// ([`Engine::network_access`]); a command run untraced is never checked. Its
/// socket access is [`SocketAccess::AllowAll`] here; [`TaskSteps::run`] gives a
/// traced command the access of its step's `sockets`.
fn run_request(
    step: &StepSpec,
    program: AbsolutePath,
    live_output: LiveOutput,
    tree: bool,
    network: NetworkAccess,
) -> RunRequest {
    RunRequest {
        program,
        args: step_argv(step),
        env: step
            .env
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect(),
        cwd: step.cwd.clone(),
        stdin: if step.interactive {
            Stdin::Null
        } else {
            match &step.stdin {
                StepStdin::None => Stdin::Null,
                StepStdin::Text(text) => Stdin::Bytes(text.as_bytes().to_vec()),
                StepStdin::Bytes(bytes) => Stdin::Bytes(bytes.clone()),
                StepStdin::File(path) => Stdin::File(path.clone()),
            }
        },
        capture: step.capture,
        echo: live_output.echoes() && !step.interactive,
        tree,
        terminal: step.interactive,
        network,
        dns: None,
        refused_sockets: BTreeSet::new(),
        sockets: SocketAccess::AllowAll,
    }
}

/// The network rules of `step`, as a denial names them: `network=False` for a
/// step without `network`, `network=True` for one with it, and the list in full
/// for one with rules.
fn network_rules(step: &StepSpec) -> String {
    step.network.rules_text()
}

/// The failure of a step whose network rules name the hosts `unresolved`, which
/// no resolver of `cache` resolved: each name with the reason each resolver gave,
/// and the resolvers asked.
fn unresolved_message(
    cache: &NameCache,
    unresolved: &[HostName],
) -> String {
    let resolvers = cache.resolver_names();
    let asked = if resolvers.is_empty() {
        "no resolver".to_owned()
    } else {
        resolvers.join(", ")
    };
    let names: Vec<String> = unresolved
        .iter()
        .map(|name| {
            let reasons: Vec<String> = cache
                .failures(name)
                .iter()
                .map(ToString::to_string)
                .collect();
            if reasons.is_empty() {
                format!("`{name}`")
            } else {
                format!("`{name}` ({})", reasons.join("; "))
            }
        })
        .collect();
    format!(
        "the command did not start: no resolver gave an address for the host name(s) of its \
         network rules {} (asked: {asked})",
        names.join(", ")
    )
}

/// The arguments of `step`, starting with its program as given.
fn step_argv(step: &StepSpec) -> Vec<OsString> {
    step.argv.iter().map(OsString::from).collect()
}

/// The command of `step`, which ran, or whose program kizz did not find, for the
/// observation report: with the found program `program`, if any, how it ended,
/// the tracer's `tree`, or `None` when kizz started no process, the lookup's
/// observations `lookup`, and the names that it looked up through its
/// intercepted DNS, `lookups`.
fn ran_command(
    step: &StepSpec,
    program: Option<AbsolutePath>,
    outcome: CommandOutcome,
    tree: Option<ProcessTree>,
    lookup: Observations,
    lookups: Option<LookupsRecord>,
) -> CommandInput {
    CommandInput {
        argv: step_argv(step),
        program,
        cwd: step.cwd.clone(),
        execution: Execution::Ran {
            outcome,
            tree,
            lookup,
            lookups,
        },
    }
}

/// The command of `step`, a cache hit on `record`, for the observation report:
/// cached, with the recorded program and outcome, and no observations.
fn cached_command(
    step: &StepSpec,
    record: &StepRecord,
) -> CommandInput {
    CommandInput {
        argv: step_argv(step),
        program: record
            .program
            .as_ref()
            .and_then(|program| AbsolutePath::new(&program.0).ok()),
        cwd: step.cwd.clone(),
        execution: Execution::Cached {
            outcome: recorded_outcome(record),
        },
    }
}

/// How the run that `record` recorded ended, as a report names it, with the
/// recorded failure as the message of a command that did not start.
fn recorded_outcome(record: &StepRecord) -> CommandOutcome {
    let failure = || record.failure.clone().unwrap_or_default();
    match record.exit {
        StepExit::Exited { code } => CommandOutcome::Exited(code),
        StepExit::Signaled { signal } => CommandOutcome::Signaled(signal),
        StepExit::ProgramNotFound => CommandOutcome::NotFound(failure()),
        StepExit::ProgramNotExecutable => CommandOutcome::NotExecutable(failure()),
        StepExit::NotStarted => CommandOutcome::StartFailed(failure()),
    }
}

/// What a step whose record is `record` returns on a cache hit: the recorded exit
/// status and raw output, with `cached` set, or the recorded failure of a missing or
/// non-executable program.
fn replay(record: StepRecord) -> Result<StepOutcome, StepError> {
    let termination = match record.exit {
        StepExit::Exited { code } => Termination::Exited(code),
        StepExit::Signaled { signal } => Termination::Signaled(signal),
        StepExit::ProgramNotFound | StepExit::ProgramNotExecutable | StepExit::NotStarted => {
            let program = record.spec.argv.first().map_or("", String::as_str);
            return Err(StepError::new(record.failure.unwrap_or_else(|| {
                format!("program `{program}` could not be run")
            })));
        },
    };
    Ok(StepOutcome {
        termination,
        output: captured_output(record.output),
        cached: true,
    })
}

impl<'a> TaskSteps<'a> {
    /// The step executor, which tells `events` when each step starts to run and
    /// when each comes from the cache, as `kizz run` asks for its live output.
    #[must_use]
    pub const fn with_events(
        mut self,
        events: &'a dyn StepEvents,
    ) -> Self {
        self.events = events;
        self
    }
}

impl TaskSteps<'_> {
    /// The step executor, which runs every step as if it were marked `always`, with
    /// the reason that names the task option, when `never` says that the task is
    /// marked `cache=never`. The option is in no step key.
    #[must_use]
    pub const fn with_cache_never(
        mut self,
        never: bool,
    ) -> Self {
        self.cache_never = never;
        self
    }

    /// The step executor of a task marked `interactive=true` that `kizz run` runs,
    /// when `interactive` is set: every step runs untraced with the reason
    /// [`RunReason::Interactive`], every time it is reached, and a step marked
    /// interactive keeps the terminal. Without it, as in every build, a step marked
    /// interactive is refused with an error and never run.
    #[must_use]
    pub const fn with_interactive(
        mut self,
        interactive: bool,
    ) -> Self {
        self.interactive = interactive;
        self
    }

    /// The key of each step so far, in order.
    #[must_use]
    pub fn keys(&self) -> Vec<StepKey> {
        cells::cloned(&self.keys)
    }

    /// What the build decided about each step so far, in order: why each one ran,
    /// or that it was cached.
    #[must_use]
    pub fn decisions(&self) -> Vec<StepDecision> {
        cells::cloned(&self.decisions)
    }

    /// The command of each step so far that reached a decision, in order, for the
    /// observation report: a step that ran, or whose program kizz did not find,
    /// with its outcome, its process tree and the lookup's observations, and a step
    /// that came from the cache as cached. A step whose bare program name has no
    /// `PATH` is in it too, as a command that started no process, although it has
    /// no decision. Empty unless the engine writes a report
    /// ([`Engine::with_report`]).
    #[must_use]
    pub fn commands(&self) -> Vec<CommandInput> {
        cells::update(&self.commands, |commands| {
            commands
                .iter()
                .map(|(_, command, _)| command.clone())
                .collect()
        })
    }

    /// The command of each step so far, as [`TaskSteps::commands`] gives them,
    /// each with the changed inputs that made it run, in the order of the step's
    /// reasons; none for a command that came from the cache, that ran for a
    /// reason without changed inputs, or that started no process for a missing
    /// `PATH`.
    #[must_use]
    pub fn kept(&self) -> Vec<(CommandInput, Vec<ChangedInput>)> {
        cells::update(&self.commands, |commands| {
            commands
                .iter()
                .map(|(_, command, inputs)| (command.clone(), inputs.clone()))
                .collect()
        })
    }

    /// Keep the command that `command` makes, the command of the step `key`, for
    /// the observation report, when the engine writes one; otherwise make nothing.
    fn keep(
        &self,
        key: StepKey,
        command: impl FnOnce() -> CommandInput,
    ) {
        if self.engine.reports() {
            let command = command();
            cells::update(&self.commands, |commands| {
                commands.push((key, command, Vec::new()));
            });
        }
    }

    /// Keep the command that `command` makes, the command of the step of
    /// `pending`, which ran, for the observation report, as [`TaskSteps::keep`]
    /// does, with the changed inputs of its explanation.
    fn keep_ran(
        &self,
        pending: &Pending,
        command: impl FnOnce() -> CommandInput,
    ) {
        if self.engine.reports() {
            let command = command();
            let inputs = pending
                .explanation
                .reasons
                .iter()
                .flat_map(Reason::inputs)
                .cloned()
                .collect();
            cells::update(&self.commands, |commands| {
                commands.push((pending.key, command, inputs));
            });
        }
    }

    /// The command of `step`, whose key is `key`, which returns `result` again
    /// without running, for the observation report: cached, with the program and
    /// outcome of the latest command of the run under the same key, or else with
    /// the outcome of `result` and no program; a failure then reads as a start
    /// that failed, with its message.
    fn replayed_command(
        &self,
        key: StepKey,
        step: &StepSpec,
        result: &Result<StepOutcome, StepError>,
    ) -> CommandInput {
        let earlier = cells::update(&self.commands, |commands| {
            commands
                .iter()
                .rev()
                .find(|(kept, ..)| *kept == key)
                .map(|(_, command, _)| command.clone())
        });
        let (program, outcome) = match earlier {
            Some(CommandInput {
                program,
                execution: Execution::Cached { outcome } | Execution::Ran { outcome, .. },
                ..
            }) => (program, outcome),
            None => {
                let outcome = match result {
                    Ok(outcome) => CommandOutcome::from_termination(outcome.termination),
                    Err(error) => CommandOutcome::StartFailed(error.to_string()),
                };
                (None, outcome)
            },
        };
        CommandInput {
            argv: step_argv(step),
            program,
            cwd: step.cwd.clone(),
            execution: Execution::Cached { outcome },
        }
    }

    /// End the run of the task: count the cache hits whose record the hit did not
    /// write, each with a new stamp ([`StepRecord::record_hit`]), store the step
    /// positions of its cached steps, add the task to the owners of the record each
    /// of them names, remove the positions beyond its last step, and store its task
    /// record, all in one transaction, with `succeeded` saying whether the run
    /// succeeded. Without a task identity this stores only the hits.
    ///
    /// Every way a step is noted as cached makes its task an owner here: a hit on a
    /// stored record, and a result reused within the build, an `always` result or a
    /// result that was not cached, whose run stored the record under the key. A
    /// record that the task already owns and that had no hit is not written again.
    /// A step that ran stored its position and became its record's owner when it
    /// ran.
    ///
    /// The task record holds no fetch; [`TaskSteps::finish_with_fetches`] stores
    /// the fetches of the run.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] when the records cannot be written.
    pub fn finish(
        &self,
        succeeded: bool,
    ) -> Result<(), StoreError> {
        self.finish_with_fetches(succeeded, Vec::new())
    }

    /// End the run of the task as [`TaskSteps::finish`] does, and record `fetches`,
    /// the fetches of the run in the order its program made them, with the task.
    ///
    /// When the task record already holds a run of this build, an earlier pass, the
    /// fetches of the two runs are combined ([`combine_fetches`]): a later run that
    /// asked upstream replaces the earlier decision, one that made no upstream call
    /// and no download keeps it, and the counts add up the files of both runs, so
    /// the record says how the build decided each fetch, and what it wrote, removed
    /// and adopted in all its passes.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] when the records cannot be read or written.
    pub fn finish_with_fetches(
        &self,
        succeeded: bool,
        fetches: Vec<FetchExplanation>,
    ) -> Result<(), StoreError> {
        let mut hits = BTreeMap::<StepKey, u64>::new();
        for key in self.hits.take() {
            let count = hits.entry(key).or_default();
            *count = count.saturating_add(1);
        }
        if self.identity.is_none() && hits.is_empty() {
            return Ok(());
        }
        let steps = u32::try_from(cells::update(&self.keys, |keys| keys.len())).unwrap_or(u32::MAX);
        let mut txn = self.engine.store.write()?;
        if let Some(identity) = &self.identity {
            for (key, position) in self.cached_positions.take() {
                if let Some(mut record) = txn.get::<StepRecord>(&position.step)? {
                    let owned = record.owners.insert(identity.id.clone());
                    let count = hits.remove(&position.step).unwrap_or(0);
                    for _ in 0..count {
                        record.record_hit(Stamp::now()?);
                    }
                    if owned || count > 0 {
                        txn.put(&position.step, &record)?;
                    }
                }
                txn.put(&key, &position)?;
            }
        }
        for (key, count) in hits {
            if let Some(mut record) = txn.get::<StepRecord>(&key)? {
                for _ in 0..count {
                    record.record_hit(Stamp::now()?);
                }
                txn.put(&key, &record)?;
            }
        }
        let Some(identity) = &self.identity else {
            return txn.commit();
        };
        for (key, _) in txn.scan::<StepPosition>(&identity.id.key_prefix())? {
            if key.task == identity.id && key.position >= steps {
                txn.delete::<StepPosition>(&key)?;
            }
        }
        let fetches = match txn.get::<TaskRecord>(&identity.id)? {
            Some(earlier) if earlier.build == self.engine.build => {
                combine_fetches(&earlier.fetches, fetches)
            },
            _ => fetches,
        };
        txn.put(
            &identity.id,
            &identity.task_record(succeeded, self.engine.build, steps, fetches),
        )?;
        txn.commit()
    }

    /// The patterns `patterns` of a step, anchored at the task directory.
    fn patterns(
        &self,
        patterns: &[String],
    ) -> Result<PathPatterns, StepError> {
        PathPatterns::new(patterns, &self.task_dir, self.engine.home.as_ref())
            .map_err(StepError::new)
    }

    /// The record stored under `key`, if there is one.
    fn record(
        &self,
        key: &StepKey,
    ) -> Result<Option<StepRecord>, StepError> {
        self.engine
            .store
            .read()
            .and_then(|txn| txn.get::<StepRecord>(key))
            .map_err(|error| store_error(&error))
    }

    /// Store `record`, the record of a cache hit with refreshed observations, under
    /// `key`, with a new stamp of the hit ([`StepRecord::record_hit`]), which is
    /// also its envelope's stamp, keeping the owners of the record stored there; and
    /// forget any result of the build under `key` that was not cached.
    fn put(
        &self,
        key: &StepKey,
        record: &mut StepRecord,
    ) -> Result<(), StepError> {
        let write = |record: &mut StepRecord| -> Result<(), StoreError> {
            let mut txn = self.engine.store.write()?;
            if let Some(stored) = txn.get::<StepRecord>(key)? {
                record.owners.extend(stored.owners);
            }
            record.record_hit(Stamp::now()?);
            txn.put(key, record)?;
            txn.commit()
        };
        write(record).map_err(|error| store_error(&error))?;
        step_lock(
            &self.engine.not_cached,
            NOT_CACHED,
            self.engine.lock_patience,
        )?
        .remove(key);
        Ok(())
    }

    /// Store `record`, the record of a run of the step `pending`, and, with a task
    /// identity, a last-writer record for every path the step wrote except a device
    /// (see [`is_device_state`]), and the step's position with its explanation, all
    /// in one transaction; then forget any result of the build under its key that
    /// was not cached.
    ///
    /// The record keeps the owners of the record it replaces under the same key,
    /// whether the run is a run for changed inputs or one whose result is not
    /// cached, and with a task identity it adds the task to them, in the same
    /// transaction, so the task owns the record that its step position names. Its
    /// step metadata counts the run on top of the replaced record's
    /// ([`StepRecord::record_run`]), with a new stamp of when the run finished,
    /// which is also its envelope's stamp.
    fn put_run(
        &self,
        pending: &Pending,
        record: &mut StepRecord,
    ) -> Result<(), StepError> {
        let write = |record: &mut StepRecord| -> Result<(), StoreError> {
            let mut txn = self.engine.store.write()?;
            let stored = txn.get::<StepRecord>(&pending.key)?;
            record.record_run(stored.as_ref(), Stamp::now()?);
            if let Some(stored) = stored {
                record.owners.extend(stored.owners);
            }
            if let Some(identity) = &self.identity {
                record.owners.insert(identity.id.clone());
            }
            txn.put(&pending.key, record)?;
            if let Some(identity) = &self.identity {
                for observation in &record.observations {
                    if observation.access.contains(AccessBits::WRITE)
                        && !is_device_state(&observation.state)
                    {
                        txn.put(&PathKey(observation.path.clone()), &LastWriter {
                            task: identity.id.clone(),
                            by: WrittenBy::Step {
                                step: pending.key,
                                position: pending.position,
                            },
                            build: self.engine.build,
                            written_at_nanos: record.recorded_at_nanos,
                        })?;
                    }
                }
                txn.put(
                    &PositionKey {
                        task: identity.id.clone(),
                        position: pending.position,
                    },
                    &StepPosition {
                        step: pending.key,
                        build: self.engine.build,
                        verdict: Verdict::Ran(pending.explanation.clone()),
                        carried: pending.carried.clone(),
                    },
                )?;
            }
            txn.commit()
        };
        write(record).map_err(|error| store_error(&error))?;
        step_lock(
            &self.engine.not_cached,
            NOT_CACHED,
            self.engine.lock_patience,
        )?
        .remove(&pending.key);
        Ok(())
    }

    /// Whether the step `step` runs as if it were marked `always`: it is, it is
    /// untraced, its task is interactive or marked `cache=never`, or the engine runs
    /// every step (`kizz run --no-cache`).
    const fn runs_always(
        &self,
        step: &StepSpec,
    ) -> bool {
        step.untraced || step.always || self.interactive || self.cache_never || self.engine.no_cache
    }

    /// Decide whether the step `step`, whose key is `key`, runs; `marks` gains
    /// what the decision marked in the build's memories: the start of an `always`
    /// run, and the comparison of the record's machine state.
    fn decide(
        &self,
        key: StepKey,
        step: &StepSpec,
        ignore: &PathPatterns,
        marks: &mut Marks,
    ) -> Result<Decision, StepError> {
        if self.interactive {
            // Never a cache check and never a replay, also not of an earlier run of
            // the same command in this run: every command of an interactive task
            // runs every time it is reached.
            return Ok(Decision::Run(RunReason::Interactive, None, None));
        }
        let remembered = step_lock(
            &self.engine.not_cached,
            NOT_CACHED,
            self.engine.lock_patience,
        )?
        .get(&key)
        .cloned();
        if self.runs_always(step) {
            let known = remembered.is_some() || self.record(&key)?.is_some();
            if let Some(first) = self.engine.first_always_result(key)? {
                return Ok(Decision::Replay(first));
            }
            marks.always = true;
            let reason = if step.untraced {
                RunReason::Untraced
            } else if !known {
                RunReason::NeverRun
            } else if self.cache_never {
                RunReason::TaskCacheNever
            } else if step.always {
                RunReason::Always
            } else {
                RunReason::RunNoCache
            };
            return Ok(Decision::Run(reason, None, None));
        }
        if let Some(run) = remembered {
            return Ok(self.decide_remembered(run, step.timestamps, ignore));
        }
        let Some(record) = self.record(&key)? else {
            return Ok(Decision::Run(RunReason::NeverRun, None, None));
        };
        let checked_at_nanos = now_nanos();
        let mut checked = check_with_ignores(
            &record.observations,
            record.recorded_at_nanos,
            record.spec.timestamps,
            &self.engine.states,
            self.engine.tracer,
            ignore,
        );
        // A run that changed the content of what it read is no cache hit: the step
        // runs again, to read what it wrote.
        let rewritten = rewrite_differences(
            &record.rewritten,
            &record.observations,
            &mut checked.differences,
        );
        if let Some(why) = record.not_cached {
            // The record of a run of an earlier build whose result was not cached:
            // never a hit, so the step runs again, with that as the reason.
            return Ok(Decision::Run(
                RunReason::NotCached {
                    why,
                    differences: checked.differences,
                },
                Some(Baseline::new(
                    &record.observations,
                    record.recorded_at_nanos,
                )),
                Some(record.duration_nanos),
            ));
        }
        let machine = self.changed_machine(key, &record, marks)?;
        if checked.is_hit() && machine.is_empty() {
            return Ok(Decision::Hit {
                record: Box::new(record),
                checked,
                checked_at_nanos,
            });
        }
        if machine.is_empty()
            && let Some((observations, restored, restored_at_nanos)) =
                self.try_restore(&record, &checked)
        {
            return Ok(Decision::Restore {
                record: Box::new(record),
                observations,
                restored,
                restored_at_nanos,
            });
        }
        Ok(Decision::Run(
            RunReason::InputsChanged {
                differences: checked.differences,
                machine,
            },
            Some(
                Baseline::new(&record.observations, record.recorded_at_nanos)
                    .with_rewritten(rewritten),
            ),
            Some(record.duration_nanos),
        ))
    }

    /// Attempt to restore missing or modified pure outputs for `record` when every
    /// difference in `checked` is covered by `record.outputs`. A blob that is gone
    /// from `<cache>/outputs/`, which `kizz cache clean` may have removed, makes it
    /// `None`, so the step is a miss and runs, with no error.
    fn try_restore(
        &self,
        record: &StepRecord,
        checked: &Checked,
    ) -> Option<(Vec<Observation>, Vec<RestorableOutput>, u64)> {
        let outputs = record.outputs.as_deref()?;
        let store_outputs = self.engine.store.output_files();
        let to_restore = plan_restore(&checked.differences, outputs, &store_outputs)?;
        let restored_at_nanos = now_nanos();
        restore_outputs(&to_restore, &store_outputs, &self.engine.states).ok()?;
        let mut refreshed = checked.observations.clone();
        refresh_restored_observations(&mut refreshed, &to_restore, &self.engine.states);
        Some((refreshed, to_restore, restored_at_nanos))
    }

    /// Replay an uncached run from this build if its inputs still match.
    fn decide_remembered(
        &self,
        run: NotCachedRun,
        timestamps: bool,
        ignore: &PathPatterns,
    ) -> Decision {
        let checked = check_with_ignores(
            &run.observations,
            run.recorded_at_nanos,
            timestamps,
            &self.engine.states,
            self.engine.tracer,
            ignore,
        );
        if checked.is_hit() {
            Decision::Replay(run.result)
        } else {
            Decision::Run(
                RunReason::NotCached {
                    why: run.why,
                    differences: checked.differences,
                },
                Some(Baseline::new(&run.observations, run.recorded_at_nanos)),
                Some(run.duration_nanos),
            )
        }
    }

    /// The values of the machine state that the record `record`, stored under
    /// `key`, names and that changed since it was made, which the machine query of
    /// the tracer reads for the record's working directory.
    ///
    /// A record that names no part compares nothing and queries nothing. Nor does a
    /// record whose machine state the build already compared, or whose step already
    /// ran in the build: each step key is compared at most once per build. A
    /// comparison adds the key to the build's compared machine states, which
    /// `marks` notes.
    fn changed_machine(
        &self,
        key: StepKey,
        record: &StepRecord,
        marks: &mut Marks,
    ) -> Result<Vec<MachineChange>, StepError> {
        let parts = MachinePart::parts(&record.spec.machine);
        if parts.is_empty()
            || !step_lock(
                &self.engine.machine_compared,
                MACHINE_COMPARED,
                self.engine.lock_patience,
            )?
            .insert(key)
        {
            return Ok(Vec::new());
        }
        marks.compared = true;
        let current = machine_record(&self.engine.tracer.machine_state(&record.spec.cwd));
        Ok(machine_changes(&parts, &record.machine, &current))
    }

    /// The step-position record of the step at `position`, before this decision.
    fn stored_position(
        &self,
        txn: &Txn<'_>,
        position: u32,
    ) -> Result<Option<StepPosition>, StoreError> {
        match &self.identity {
            Some(identity) => {
                txn.get::<StepPosition>(&PositionKey {
                    task: identity.id.clone(),
                    position,
                })
            },
            None => Ok(None),
        }
    }

    /// Explain why the step at `position`, whose key is `key` and whose
    /// specification is `spec`, runs for `reason`, with `baseline`, the recorded
    /// state the cache check compared; and return the self-inflicted inputs its
    /// position carries from the task's previous build.
    fn explain(
        &self,
        position: u32,
        key: StepKey,
        spec: &StepSpecRecord,
        reason: &RunReason,
        baseline: Option<&Baseline>,
    ) -> Result<(Explanation, Vec<PathBuf>), StoreError> {
        let txn = self.engine.store.read()?;
        let previous = self.stored_position(&txn, position)?;
        let context = InputContext {
            identity: self.identity.as_ref(),
            position,
            key,
            build: self.engine.build,
            baseline,
        };
        let reasons = match reason {
            RunReason::NeverRun => self.never_run(&txn, previous.as_ref(), key, spec)?,
            RunReason::Always => vec![Reason::Always],
            RunReason::TaskCacheNever => vec![Reason::TaskCacheNever],
            RunReason::RunNoCache => vec![Reason::RunNoCache],
            RunReason::Untraced => vec![Reason::Untraced],
            RunReason::Interactive => vec![Reason::Interactive],
            RunReason::InputsChanged {
                differences,
                machine,
            } => {
                let mut reasons = Vec::new();
                if !differences.is_empty() || machine.is_empty() {
                    reasons.push(Reason::InputsChanged {
                        inputs: changed_inputs(&txn, &context, differences)?,
                    });
                }
                if !machine.is_empty() {
                    reasons.push(Reason::MachineChanged {
                        changes: machine.clone(),
                    });
                }
                reasons
            },
            RunReason::NotCached { why, differences } => {
                vec![Reason::NotCached {
                    why: why.clone(),
                    inputs: changed_inputs(&txn, &context, differences)?,
                }]
            },
        };
        let carried = carried_from(previous.as_ref(), self.engine.build);
        let mut explanation = Explanation {
            reasons,
            repeated: Vec::new(),
        };
        explanation.repeated = explanation
            .self_inflicted()
            .into_iter()
            .filter(|path| carried.binary_search(path).is_ok())
            .collect();
        Ok((explanation, carried))
    }

    /// The reasons of a step key with no record: what changed since the
    /// specification the task used at the same position last time, `previous`, or
    /// that the step never ran.
    fn never_run(
        &self,
        txn: &Txn<'_>,
        previous: Option<&StepPosition>,
        key: StepKey,
        spec: &StepSpecRecord,
    ) -> Result<Vec<Reason>, StoreError> {
        let Some(previous) = previous.filter(|previous| previous.step != key) else {
            return Ok(vec![Reason::NeverRun]);
        };
        let Some(old) = txn.get::<StepRecord>(&previous.step)? else {
            return Ok(vec![Reason::NeverRun]);
        };
        let old_task = match &self.identity {
            Some(identity) => txn.get::<TaskRecord>(&identity.id)?,
            None => None,
        };
        let reasons = spec_reasons(
            &old.spec,
            spec,
            old_task.as_ref(),
            self.identity.as_ref().map(|identity| &identity.parts),
        );
        Ok(if reasons.is_empty() {
            vec![Reason::NeverRun]
        } else {
            reasons
        })
    }

    /// Note that the step `step` at `position`, whose key is `key`, was cached and
    /// returns `result`, and tell the run's step events; `previous` is the duration
    /// of the record the cache check compared, when it compared one. Its position
    /// is stored, and its task becomes an owner of the record under `key`, when
    /// the run finishes, unless it already ran in this build with the same key,
    /// whose reasons it keeps and whose record its run made it an owner of.
    fn note_cached(
        &self,
        position: u32,
        key: StepKey,
        step: &StepSpec,
        result: &Result<StepOutcome, StepError>,
        previous: Option<u64>,
        restored: u64,
    ) -> Result<(), StepError> {
        let verdict = if restored > 0 {
            Verdict::Restored { count: restored }
        } else {
            Verdict::Cached
        };
        let decision = StepDecision {
            position,
            command: step.command(),
            verdict: verdict.clone(),
            duration_nanos: None,
            previous_duration_nanos: previous,
            rewritten: Vec::new(),
            interactive: step.interactive,
            denied: false,
            lookups: None,
            refusals: BTreeSet::new(),
            inline_shell_reason: step.inline_shell_reason.clone(),
        };
        self.events.step_cached(&decision, result);
        cells::update(&self.decisions, |decisions| decisions.push(decision));
        let Some(identity) = &self.identity else {
            return Ok(());
        };
        let previous = self
            .engine
            .store
            .read()
            .and_then(|txn| self.stored_position(&txn, position))
            .map_err(|error| store_error(&error))?;
        if let Some(previous) = &previous
            && previous.build == self.engine.build
            && previous.step == key
            && matches!(previous.verdict, Verdict::Ran(_) | Verdict::Restored { .. })
        {
            return Ok(());
        }
        let stored = StepPosition {
            step: key,
            build: self.engine.build,
            verdict,
            carried: carried_from(previous.as_ref(), self.engine.build),
        };
        let cached = (
            PositionKey {
                task: identity.id.clone(),
                position,
            },
            stored,
        );
        cells::update(&self.cached_positions, |positions| positions.push(cached));
        Ok(())
    }

    /// Note that the step `step` of `pending` ran, warn when it re-ran in
    /// consecutive builds for the same self-inflicted reason, and tell the run's
    /// step events that it starts, before its command starts. This comes only once
    /// kizz is about to record that the program is missing or not executable, or to
    /// ask the tracer to run the command; a step that fails before it has no
    /// decision.
    fn note_ran(
        &self,
        step: &StepSpec,
        pending: &Pending,
    ) -> Result<(), StepError> {
        let command = step.command();
        if !pending.explanation.repeated.is_empty() {
            self.engine.warn(RepeatedWarning {
                task: self.identity.as_ref().map(TaskIdentity::label),
                position: pending.position,
                command: command.clone(),
                paths: pending.explanation.repeated.clone(),
            })?;
        }
        let decision = StepDecision {
            position: pending.position,
            command,
            verdict: Verdict::Ran(pending.explanation.clone()),
            duration_nanos: None,
            previous_duration_nanos: pending.previous_duration_nanos,
            rewritten: Vec::new(),
            interactive: step.interactive,
            denied: false,
            lookups: None,
            refusals: BTreeSet::new(),
            inline_shell_reason: step.inline_shell_reason.clone(),
        };
        self.events.step_started(&decision);
        cells::update(&self.decisions, |decisions| decisions.push(decision));
        Ok(())
    }

    /// Note in the decision of the step at `position` the names that its command
    /// looked up, `lookups`, and the calls that the tracer refused softly,
    /// `refusals`, for the live output of its run.
    fn note_lookups(
        &self,
        position: u32,
        lookups: Option<LookupsRecord>,
        refusals: BTreeSet<SoftRefusal>,
    ) {
        if lookups.is_none() && refusals.is_empty() {
            return;
        }
        cells::update(&self.decisions, |decisions| {
            if let Some(decision) = decisions
                .iter_mut()
                .rev()
                .find(|decision| decision.position == position)
            {
                decision.lookups = lookups;
                decision.refusals = refusals;
            }
        });
    }

    /// Note in the decision of the step at `position` that its command ran for
    /// `duration`.
    fn note_duration(
        &self,
        position: u32,
        duration: Duration,
    ) {
        cells::update(&self.decisions, |decisions| {
            if let Some(decision) = decisions
                .iter_mut()
                .rev()
                .find(|decision| decision.position == position)
            {
                decision.duration_nanos = Some(nanos(duration));
            }
        });
    }

    /// Note in the decision of the step at `position` the files that its command
    /// rewrote itself after it first read them, `rewritten`.
    fn note_rewritten(
        &self,
        position: u32,
        rewritten: Vec<RewrittenInput>,
    ) {
        if rewritten.is_empty() {
            return;
        }
        cells::update(&self.decisions, |decisions| {
            if let Some(decision) = decisions
                .iter_mut()
                .rev()
                .find(|decision| decision.position == position)
            {
                decision.rewritten = rewritten;
            }
        });
    }

    /// Tell the run's step events that the step at `position`, which was noted as
    /// ran, ended with `result`.
    fn note_finished(
        &self,
        position: u32,
        result: &Result<StepOutcome, StepError>,
    ) {
        let decision = cells::update(&self.decisions, |decisions| {
            decisions
                .iter()
                .rev()
                .find(|decision| decision.position == position)
                .cloned()
        });
        if let Some(decision) = decision {
            self.events.step_finished(&decision, result);
        }
    }

    /// Return the result of the cache hit on `record`, stored under `key`, after
    /// storing the new metadata in `checked` when it has any, with the owners of the
    /// stored record and the stamp of the hit. Without new metadata the hit is
    /// counted when [`TaskSteps::finish`] ends the task's run, in its transaction.
    /// The task becomes an owner when [`TaskSteps::finish`] stores the step's
    /// position, and only if it is not one already.
    fn hit(
        &self,
        key: &StepKey,
        mut record: StepRecord,
        checked: Checked,
        checked_at_nanos: u64,
    ) -> Result<StepOutcome, StepError> {
        if checked.refresh {
            record.observations = checked.observations;
            record.recorded_at_nanos = checked_at_nanos;
            self.put(key, &mut record)?;
        } else {
            cells::update(&self.hits, |hits| hits.push(*key));
        }
        replay(record)
    }

    /// Persist refreshed observations, the stamp of the hit and last-writer records
    /// after restoring pure outputs from cache, then replay the stored step result.
    fn restore_hit(
        &self,
        position: u32,
        key: &StepKey,
        mut record: StepRecord,
        observations: Vec<Observation>,
        restored: &[RestorableOutput],
        restored_at_nanos: u64,
    ) -> Result<StepOutcome, StepError> {
        record.observations = observations;
        record.recorded_at_nanos = restored_at_nanos;
        let write = |record: &mut StepRecord| -> Result<(), StoreError> {
            let mut txn = self.engine.store.write()?;
            if let Some(stored) = txn.get::<StepRecord>(key)? {
                record.owners.extend(stored.owners);
            }
            record.record_hit(Stamp::now()?);
            txn.put(key, record)?;
            if let Some(identity) = &self.identity {
                for output in restored {
                    txn.put(&PathKey(output.path.clone()), &LastWriter {
                        task: identity.id.clone(),
                        by: WrittenBy::Step {
                            step: *key,
                            position,
                        },
                        build: self.engine.build,
                        written_at_nanos: restored_at_nanos,
                    })?;
                }
            }
            txn.commit()
        };
        write(&mut record).map_err(|error| store_error(&error))?;
        step_lock(
            &self.engine.not_cached,
            NOT_CACHED,
            self.engine.lock_patience,
        )?
        .remove(key);
        replay(record)
    }

    /// The accesses of the program lookup `checked` as the record of a run keeps
    /// them: none for a command of an interactive task, whose record is never
    /// reused and holds no observed access.
    fn recorded_lookup(
        &self,
        checked: Accesses,
    ) -> Accesses {
        if self.interactive {
            Accesses::new()
        } else {
            checked
        }
    }

    /// Select traced or explicit untraced execution and invalidate unknown writes.
    /// Every command of an interactive task runs untraced.
    fn run_command(
        &self,
        step: &StepSpec,
        request: &RunRequest,
    ) -> Result<RunResult, TraceError> {
        if step.untraced || self.interactive {
            let result =
                self.engine
                    .tracer
                    .run_untraced(request, self.engine.echo, &self.engine.cancel);
            // The command may have written any path, including on failure.
            self.engine.states.clear();
            result
        } else {
            self.engine
                .tracer
                .run(request, self.engine.echo, &self.engine.cancel)
        }
    }

    /// Run `step` with the found program `program`; `checked` holds the locations
    /// the lookup checked, `lookup` the same locations with their outcomes when the
    /// engine writes a report, `machine` the machine state the command starts
    /// with, and `network` the network access of its request. When the engine
    /// writes a report, the request asks for the process tree, and the step's
    /// command is kept with its outcome, tree and lookup. A traced command's
    /// request gets its DNS endpoint ([`Engine::with_dns_endpoints`]), which the
    /// request keeps until this returns, after the result is read. A tracer
    /// failure is kept for the rest of the build under the step key.
    #[allow(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "one arm for each way a run ends, each short and kept together; the \
                  arguments are what the lookup and the checks before the run found"
    )]
    fn run(
        &self,
        step: &StepSpec,
        pending: &Pending,
        program: AbsolutePath,
        checked: Accesses,
        lookup: Observations,
        machine: MachineStateRecord,
        network: NetworkAccess,
    ) -> Result<StepOutcome, StepError> {
        let tree = self.engine.reports();
        let mut redirect = None;
        let mut request = run_request(
            step,
            program.clone(),
            self.engine.live_output,
            tree,
            network,
        );
        if !(step.untraced || self.interactive) {
            redirect = self.engine.command_dns(step, &request.network);
            request.dns = redirect
                .clone()
                .map(|redirect| -> Arc<dyn DnsRedirect> { redirect });
            request.sockets = step.sockets.access();
        }
        let started = Instant::now();
        let result = self.run_command(step, &request);
        let duration = started.elapsed();
        let lookups = redirect
            .as_deref()
            .and_then(|redirect| stored_lookups(redirect.decider()));
        let refusals = result
            .as_ref()
            .map_or_default(|result| result.refusals.clone());
        let refused_sockets = stored_refused_sockets(&refusals);
        self.note_lookups(pending.position, lookups.clone(), refusals);
        self.note_duration(pending.position, duration);
        let lookup_checked = (!checked.is_empty()).then(|| checked_list(&checked));
        self.keep_run(
            step,
            pending,
            &request,
            &result,
            lookup_checked.as_deref(),
            lookup,
            lookups.clone(),
        );
        let mut accesses = self.recorded_lookup(checked);
        match result {
            Ok(RunResult {
                denial: Some(denial),
                accesses: touched,
                ..
            }) => {
                accesses.merge(touched);
                self.engine.states.forget_written(&accesses);
                Err(self.denied(step, pending, denial, lookups.as_ref()))
            },
            Ok(result) => {
                let why = self.not_cached_reason(&result);
                accesses.merge(result.accesses);
                self.engine.states.forget_written(&accesses);
                let output = kept_output(step, result.output);
                let outcome = StepOutcome {
                    termination: result.termination,
                    output: output.clone(),
                    cached: false,
                };
                let finished = Finished {
                    program: Some(program),
                    accesses,
                    exit: step_exit(result.termination),
                    output,
                    duration,
                    failure: None,
                    first_reads: result.first_reads,
                    unknown_system_calls: result.unknown_system_calls.into_iter().collect(),
                    connections: stored_connections(&result.connections),
                    lookups,
                    refused_sockets,
                    machine,
                };
                self.finish_run(step, pending, finished, why, Ok(outcome.clone()))?;
                Ok(outcome)
            },
            Err(error) if error.is_missing_program() => {
                if let Some(touched) = error.accesses() {
                    accesses.merge(touched.clone());
                }
                self.engine.states.forget_written(&accesses);
                let exit = if matches!(error, TraceError::ProgramNotFound { .. }) {
                    StepExit::ProgramNotFound
                } else {
                    StepExit::ProgramNotExecutable
                };
                let message = missing_message(&error, lookup_checked.as_deref());
                self.store(step, pending, Finished {
                    program: Some(program),
                    accesses,
                    exit,
                    output: CapturedOutput::empty(step.capture),
                    duration,
                    failure: Some(message.clone()),
                    first_reads: FirstReads::new(),
                    unknown_system_calls: Vec::new(),
                    connections: Vec::new(),
                    lookups: None,
                    refused_sockets: None,
                    machine,
                })?;
                Err(StepError::new(message))
            },
            Err(error) if !error.is_tracer_failure() => {
                if let Some(touched) = error.accesses() {
                    accesses.merge(touched.clone());
                }
                self.engine.states.forget_written(&accesses);
                let message = error.to_string();
                let failure = StepError::new(&message);
                let finished = Finished {
                    program: Some(program),
                    accesses,
                    exit: StepExit::NotStarted,
                    output: CapturedOutput::empty(step.capture),
                    duration,
                    failure: Some(message.clone()),
                    first_reads: FirstReads::new(),
                    unknown_system_calls: Vec::new(),
                    connections: Vec::new(),
                    lookups: None,
                    refused_sockets: None,
                    machine,
                };
                let why = NotCachedReason::StartFailed { message };
                self.finish_run(step, pending, finished, Some(why), Err(failure.clone()))?;
                Err(failure)
            },
            Err(error) => self.tracer_failed(pending.key, &error),
        }
    }

    /// The failure of the step `step` of `pending`, whose command's network call
    /// `denial` the tracer denied, after it looked up `lookups`. The run stores no
    /// record and leaves an older record of its key as it is; the step's decision
    /// is marked denied, and the engine keeps the denial, with the names looked
    /// up that answered its destination, and cancels the build.
    fn denied(
        &self,
        step: &StepSpec,
        pending: &Pending,
        denial: NetworkDenial,
        lookups: Option<&LookupsRecord>,
    ) -> StepError {
        let hosts = denial
            .destination
            .zip(lookups)
            .map_or_default(|(destination, lookups)| {
                looked_up_hosts(&lookups.names, destination.ip())
            });
        let kept = StepDenial {
            key: pending.key,
            task: self.identity.as_ref().map(TaskIdentity::label),
            position: pending.position,
            command: step.command(),
            rules: network_rules(step),
            denial,
            hosts,
        };
        let failure = StepError::new(&kept);
        cells::update(&self.decisions, |decisions| {
            if let Some(decision) = decisions
                .iter_mut()
                .rev()
                .find(|decision| decision.position == pending.position)
            {
                decision.denied = true;
            }
        });
        self.engine.deny(kept);
        failure
    }

    /// The result of the run of the step `key` that the tracer failed with
    /// `error`. A tracer failure leaves no record, and the engine cannot tell
    /// whether anything started, so the build keeps it under `key`: the step returns
    /// it again in a later pass, without a decision and without asking the tracer.
    fn tracer_failed(
        &self,
        key: StepKey,
        error: &TraceError,
    ) -> Result<StepOutcome, StepError> {
        let failure = StepError::new(error);
        self.engine.remember_tracer_failure(key, &failure)?;
        Err(failure)
    }

    /// Keep the command of `step`, which ran as `request` and gave `result`, for
    /// the observation report, when the engine writes one: with how it ended, its
    /// process tree, which [`run_tree`] completes with everything that the run
    /// reports, or the tree of the tracer's error, the lookup's observations
    /// `lookup`, and the names that it looked up, `lookups`. A missing or
    /// non-executable program's message names the locations `checked`, as the
    /// step's failure does.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parts of one run that the report keeps"
    )]
    fn keep_run(
        &self,
        step: &StepSpec,
        pending: &Pending,
        request: &RunRequest,
        result: &Result<RunResult, TraceError>,
        checked: Option<&str>,
        lookup: Observations,
        lookups: Option<LookupsRecord>,
    ) {
        self.keep_ran(pending, || {
            let (outcome, tree) = match result {
                Ok(result) => {
                    (
                        CommandOutcome::from_termination(result.termination),
                        Some(run_tree(request, result)),
                    )
                },
                Err(error) => {
                    let outcome = match error {
                        TraceError::ProgramNotFound { .. } => {
                            CommandOutcome::NotFound(missing_message(error, checked))
                        },
                        TraceError::ProgramNotExecutable { .. } => {
                            CommandOutcome::NotExecutable(missing_message(error, checked))
                        },
                        TraceError::StartFailed { .. } => {
                            CommandOutcome::StartFailed(error.to_string())
                        },
                        TraceError::Tracer { .. } => CommandOutcome::Failed(error.to_string()),
                    };
                    (outcome, error.tree().cloned())
                },
            };
            ran_command(
                step,
                Some(request.program.clone()),
                outcome,
                tree,
                lookup,
                lookups,
            )
        });
    }

    /// Why the result `result` of a run is not cached, or `None` when it is.
    ///
    /// Every run that returns once cancellation has been requested is interrupted,
    /// however it ended: by a signal, or with an exit code that the command chose
    /// after it handled the interrupt. A run that the tracer reports as incompletely
    /// traced is not cached for that reason; otherwise a run that made system calls
    /// that the tracer does not know is not cached for them, unless the build caches
    /// such results.
    fn not_cached_reason(
        &self,
        result: &RunResult,
    ) -> Option<NotCachedReason> {
        if self.engine.cancel.is_cancelled() {
            return Some(match result.termination {
                Termination::Signaled(signal) => NotCachedReason::Interrupted { signal },
                Termination::Exited(code) => NotCachedReason::InterruptedExited { code },
            });
        }
        if let Termination::Signaled(signal) = result.termination {
            return Some(NotCachedReason::Signaled { signal });
        }
        if let Some(reason) = &result.incomplete {
            return Some(NotCachedReason::Incomplete {
                detail: reason.to_string(),
            });
        }
        (!result.unknown_system_calls.is_empty() && !self.engine.cache_unknown_system_calls).then(
            || {
                NotCachedReason::UnknownSystemCalls {
                    numbers: result.unknown_system_calls.iter().copied().collect(),
                }
            },
        )
    }

    /// Record the state of every path `finished` touched, and store the record of
    /// `step`, whose result is `result`, with the owners of the record it replaces
    /// and its task.
    ///
    /// The result is not cached for the reason `why`, or, when there is none, when
    /// something else changed a file while the command ran, after the command first
    /// read it or ran it, as the comparison of the first reads with the recorded
    /// states finds ([`changed_after_read`]). Such a record is marked with the
    /// reason, listing every changed file, and replaces any older record of its key,
    /// so no older result is replayed, and the result is kept in memory for the rest
    /// of the build, with the states of the paths it touched. Files that the command
    /// rewrote itself, and nothing else changed, keep the result cached: the record
    /// lists them in [`StepRecord::rewritten`], and one whose content changed makes
    /// the record no cache hit at its next check ([`TaskSteps::decide`]). A run that
    /// made system calls that the tracer does not know is kept for the build's
    /// warnings, with whether its result was cached.
    fn finish_run(
        &self,
        step: &StepSpec,
        pending: &Pending,
        mut finished: Finished,
        why: Option<NotCachedReason>,
        result: Result<StepOutcome, StepError>,
    ) -> Result<(), StepError> {
        let first_reads = mem::take(&mut finished.first_reads);
        let mut record = self.record_of(step, pending, finished);
        let changed = changed_after_read(&record.observations, &first_reads);
        let raced = changed.iter().any(|file| !file.written);
        let why = why.or_else(|| {
            raced.then(|| {
                NotCachedReason::ChangedAfterRead {
                    files: changed.clone(),
                }
            })
        });
        if why.is_none() {
            record.rewritten = changed;
            self.note_rewritten(
                pending.position,
                rewritten_inputs(&record.rewritten, &record.observations),
            );
        }
        if !record.unknown_system_calls.is_empty() {
            step_lock(
                &self.engine.unknown_calls,
                UNKNOWN_CALLS,
                self.engine.lock_patience,
            )?
            .push(UnknownCalls {
                key: pending.key,
                numbers: record.unknown_system_calls.clone(),
                cached: why.is_none(),
            });
        }
        if matches!(step.network, NetworkPolicy::Deny)
            && let Some(lookups) = &record.lookups
        {
            step_lock(
                &self.engine.lookups_refused,
                LOOKUPS_REFUSED,
                self.engine.lock_patience,
            )?
            .push(StepLookupsRefused {
                key: pending.key,
                lookups: lookups.clone(),
                cached: why.is_none(),
            });
        }
        let Some(why) = why else {
            record.outputs = Some(capture_outputs(
                &record.observations,
                &self.engine.store.output_files(),
            ));
            return self.put_run(pending, &mut record);
        };
        record.not_cached = Some(why.clone());
        self.put_run(pending, &mut record)?;
        let result = result.map(|outcome| {
            StepOutcome {
                cached: true,
                ..outcome
            }
        });
        step_lock(
            &self.engine.not_cached,
            NOT_CACHED,
            self.engine.lock_patience,
        )?
        .insert(pending.key, NotCachedRun {
            why,
            untraced: step.untraced,
            observations: record.observations,
            recorded_at_nanos: record.recorded_at_nanos,
            duration_nanos: record.duration_nanos,
            result,
        });
        Ok(())
    }

    /// Record the state of every path `finished` touched and store the record of
    /// `step`, a command that did not run, with the owners of the record it
    /// replaces and its task.
    fn store(
        &self,
        step: &StepSpec,
        pending: &Pending,
        finished: Finished,
    ) -> Result<(), StepError> {
        let mut record = self.record_of(step, pending, finished);
        self.put_run(pending, &mut record)
    }

    /// The specification of `step`, whose occurrence number is `occurrence`, as its
    /// record holds it.
    fn spec_record(
        &self,
        step: &StepSpec,
        occurrence: u32,
    ) -> StepSpecRecord {
        StepSpecRecord {
            program_hash: ContentHash(*self.program.as_bytes()),
            cwd: step.cwd.as_path().to_path_buf(),
            argv: step.argv.clone(),
            env: step.env.clone(),
            stdin: match &step.stdin {
                StepStdin::Text(text) => Some(text.clone()),
                StepStdin::None | StepStdin::Bytes(_) | StepStdin::File(_) => None,
            },
            capture: capture(step.capture),
            stream: step.stream,
            always: step.always,
            untraced: step.untraced,
            interactive: step.interactive,
            ignore: step.ignore.clone(),
            track: step.track.clone(),
            timestamps: step.timestamps,
            expect: step.expect.clone(),
            occurrence,
            machine: step.machine.clone(),
            stdin_bytes: match &step.stdin {
                StepStdin::Bytes(bytes) => Some(bytes.clone()),
                StepStdin::None | StepStdin::Text(_) | StepStdin::File(_) => None,
            },
            stdin_file: match &step.stdin {
                StepStdin::File(path) => Some(path.as_path().to_path_buf()),
                StepStdin::None | StepStdin::Text(_) | StepStdin::Bytes(_) => None,
            },
            inline_shell_reason: step.inline_shell_reason.clone(),
        }
    }

    /// The record of `step`, which ended as `finished`, with the state of every path
    /// it touched, as a cached result until [`TaskSteps::finish_run`] marks it. Its
    /// owners are empty until [`TaskSteps::put_run`] stores it.
    fn record_of(
        &self,
        step: &StepSpec,
        pending: &Pending,
        finished: Finished,
    ) -> StepRecord {
        let recorded_at_nanos = now_nanos();
        let observed = observe(
            &finished.accesses,
            &pending.ignore,
            &pending.track,
            &self.engine.states,
            self.engine.tracer,
        );
        StepRecord {
            spec: self.spec_record(step, pending.occurrence),
            program: finished
                .program
                .map(|program| ProgramPath(program.into_path_buf())),
            observations: observed.observations,
            ignored: observed.ignored,
            exit: finished.exit,
            output: recorded_output(finished.output),
            duration_nanos: nanos(finished.duration),
            run_started: 0,
            reason: pending.reason.clone(),
            recorded_at_nanos,
            failure: finished.failure,
            not_cached: None,
            owners: BTreeSet::new(),
            unknown_system_calls: finished.unknown_system_calls,
            connections: finished.connections,
            machine: finished.machine,
            rewritten: Vec::new(),
            outputs: None,
            run_finished: Stamp::from_millis(0),
            last_hit: None,
            total_runs: 0,
            cumulative_run_time: 0,
            total_hits: 0,
            lookups: finished.lookups,
            refused_sockets: finished.refused_sockets,
        }
    }

    /// Keep the command of `step`, whose key is `key` and whose bare program name
    /// cannot be looked up without `PATH`, as `error` says, for the observation
    /// report: a command that started no process, whose program was not found.
    fn keep_no_path(
        &self,
        key: StepKey,
        step: &StepSpec,
        error: &NoPathError,
    ) {
        self.keep(key, || {
            ran_command(
                step,
                None,
                CommandOutcome::NotFound(error.to_string()),
                None,
                Observations::new(),
                None,
            )
        });
    }

    /// Look the program of `step`, whose first argument is `name`, up and run it,
    /// or record that it is missing or not executable.
    ///
    /// Right before it runs the command, or records that the program is missing,
    /// it queries the machine state that the command starts with, which the record
    /// keeps whether or not the step names any part of it; the build compares the
    /// state of this step key no more in this build, which `marks` notes. Only then
    /// is the step noted as ran ([`TaskSteps::note_ran`]); a failure before that
    /// point, of the lookup, of the host names of its network rules
    /// ([`TaskSteps::request_network`]) or of the lock of the compared machine
    /// states, is [`Attempt::NotStarted`]. The lookup cannot fail for a missing
    /// `PATH`, which [`TaskSteps::execute`] checked before the cache check.
    ///
    /// When the engine writes a report, each checked location's outcome is named
    /// through the tracer's error-name query, and a step whose program kizz does not
    /// find is kept as a command that started no process, with every checked
    /// location.
    fn look_up_and_run(
        &self,
        step: &StepSpec,
        name: &str,
        pending: &Pending,
        marks: &mut Marks,
    ) -> Attempt {
        let report = self.engine.reports();
        let tracer = self.engine.tracer;
        let searched = search_step_program(name, &step.env, &step.cwd, |errno| {
            if report {
                tracer.error_name(errno)
            } else {
                kizz_trace::unnamed_error(errno)
            }
        });
        let search = match searched {
            Ok(search) => search,
            Err(error) => {
                self.keep_no_path(pending.key, step, &error);
                return Attempt::NotStarted(StepError::new(error));
            },
        };
        let observed = if report {
            search.checked().clone()
        } else {
            Observations::new()
        };
        let lookup = search.into_lookup();
        let network = if matches!(lookup, ProgramLookup::Found { .. }) {
            match self.request_network(step) {
                Ok(network) => network,
                Err(error) => return Attempt::NotStarted(error),
            }
        } else {
            NetworkAccess::Deny
        };
        match step_lock(
            &self.engine.machine_compared,
            MACHINE_COMPARED,
            self.engine.lock_patience,
        ) {
            Ok(mut compared) => {
                if compared.insert(pending.key) {
                    marks.compared = true;
                }
            },
            Err(error) => return Attempt::NotStarted(error),
        }
        let machine = machine_record(&self.engine.tracer.machine_state(step.cwd.as_path()));
        if let Err(error) = self.note_ran(step, pending) {
            return Attempt::NotStarted(error);
        }
        let exit = match lookup {
            ProgramLookup::Found { program, checked } => {
                return Attempt::Ran(
                    self.run(step, pending, program, checked, observed, machine, network),
                );
            },
            ProgramLookup::NotFound { .. } => StepExit::ProgramNotFound,
            ProgramLookup::NotExecutable { .. } => StepExit::ProgramNotExecutable,
        };
        let message = missing_program_message(name, &lookup);
        self.keep_ran(pending, || {
            let (program, outcome) = match &lookup {
                ProgramLookup::NotExecutable { candidate, .. } => {
                    (
                        Some(candidate.clone()),
                        CommandOutcome::NotExecutable(message.clone()),
                    )
                },
                ProgramLookup::NotFound { .. } | ProgramLookup::Found { .. } => {
                    (None, CommandOutcome::NotFound(message.clone()))
                },
            };
            ran_command(step, program, outcome, None, observed, None)
        });
        self.note_duration(pending.position, Duration::ZERO);
        let stored = self.store(step, pending, Finished {
            program: None,
            accesses: lookup.checked().clone(),
            exit,
            output: CapturedOutput::empty(step.capture),
            duration: Duration::ZERO,
            failure: Some(message.clone()),
            first_reads: FirstReads::new(),
            unknown_system_calls: Vec::new(),
            connections: Vec::new(),
            lookups: None,
            refused_sockets: None,
            machine,
        });
        Attempt::Ran(stored.and(Err(StepError::new(message))))
    }

    /// The network access of the request of `step`, whose program was found. A
    /// command run untraced is never checked, so its names are not looked up. A
    /// traced one gets [`Engine::network_access`], which fails the step when a name
    /// of its rules is unresolved, before its command starts.
    fn request_network(
        &self,
        step: &StepSpec,
    ) -> Result<NetworkAccess, StepError> {
        if step.untraced || self.interactive {
            return Ok(match step.network {
                NetworkPolicy::AllowAll => NetworkAccess::AllowAll,
                NetworkPolicy::Deny | NetworkPolicy::Rules(_) => NetworkAccess::Deny,
            });
        }
        self.engine.network_access(step)
    }
}

impl StepExecutor for TaskSteps<'_> {
    /// Run `step`, as the module documentation lists: a step that fails before it
    /// is noted as ran has no decision, and takes back what it marked in the
    /// build's memories: the start of an `always` run and a compared machine state.
    fn execute(
        &self,
        step: &StepSpec,
    ) -> Result<StepOutcome, StepError> {
        let Some(name) = step.argv.first() else {
            return Err(StepError::new("the step has no program"));
        };
        if step.interactive && !self.interactive {
            return Err(StepError::new(INTERACTIVE_REFUSED));
        }
        let position =
            u32::try_from(cells::update(&self.keys, |keys| keys.len())).unwrap_or(u32::MAX);
        let (key, occurrence) = cells::update(&self.occurrences, |occurrences| {
            occurrences.next_key(self.program, step)
        })
        .map_err(StepError::new)?;
        cells::update(&self.keys, |keys| keys.push(key));
        let ignore = self.patterns(&step.ignore)?;
        let track = self.patterns(&step.track)?;
        if let Err(error) = check_path(name, &step.env) {
            self.keep_no_path(key, step, &error);
            return Err(StepError::new(error));
        }
        check_stdin_file(step)?;
        if let Some(failure) = self.engine.tracer_failure(key)? {
            return Err(failure);
        }
        let mut marks = Marks::default();
        let decided = self.decide(key, step, &ignore, &mut marks);
        let (reason, baseline, previous_duration_nanos) = match decided {
            Ok(Decision::Run(reason, baseline, previous)) => (reason, baseline, previous),
            Ok(Decision::Hit {
                record,
                checked,
                checked_at_nanos,
            }) => {
                self.keep(key, || cached_command(step, &record));
                let previous = Some(record.duration_nanos);
                let result = self.hit(&key, *record, checked, checked_at_nanos);
                self.note_cached(position, key, step, &result, previous, 0)?;
                return result;
            },
            Ok(Decision::Restore {
                record,
                observations,
                restored,
                restored_at_nanos,
            }) => {
                self.keep(key, || cached_command(step, &record));
                let previous = Some(record.duration_nanos);
                let count = u64::try_from(restored.len()).unwrap_or(u64::MAX);
                let result = self.restore_hit(
                    position,
                    &key,
                    *record,
                    observations,
                    &restored,
                    restored_at_nanos,
                );
                self.note_cached(position, key, step, &result, previous, count)?;
                return result;
            },
            Ok(Decision::Replay(result)) => {
                self.keep(key, || self.replayed_command(key, step, &result));
                self.note_cached(position, key, step, &result, None, 0)?;
                return result;
            },
            Err(error) => return Err(self.not_started(key, marks, error)),
        };
        let spec = self.spec_record(step, occurrence);
        let attempt = match self.explain(position, key, &spec, &reason, baseline.as_ref()) {
            Ok((explanation, carried)) => {
                let pending = Pending {
                    key,
                    occurrence,
                    reason,
                    ignore,
                    track,
                    position,
                    explanation,
                    carried,
                    previous_duration_nanos,
                };
                self.look_up_and_run(step, name, &pending, &mut marks)
            },
            Err(error) => Attempt::NotStarted(store_error(&error)),
        };
        let result = match attempt {
            Attempt::NotStarted(error) => return Err(self.not_started(key, marks, error)),
            Attempt::Ran(result) => result,
        };
        self.note_finished(position, &result);
        if self.runs_always(step) && !self.interactive {
            self.engine.finish_always(key, &result)?;
        }
        result
    }
}

impl TaskSteps<'_> {
    /// The error of the step `key`, which failed with `error` before it was noted
    /// as ran, after taking back what it marked in the build's memories, as `marks`
    /// says; when that fails too, the error names both failures.
    fn not_started(
        &self,
        key: StepKey,
        marks: Marks,
        error: StepError,
    ) -> StepError {
        match self.engine.forget_marks(key, marks) {
            Ok(()) => error,
            Err(forgotten) => StepError::new(format_args!("{error}; {forgotten}")),
        }
    }
}

/// Unit tests of the locks of the engine's shared state.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    use kizz_threads::LOCK_PATIENCE;

    use super::{WARNINGS, lock, step_lock, stored_connections};

    /// The short patience of the tests, in place of the engine's default,
    /// [`LOCK_PATIENCE`], so a lock that stays held fails at once.
    const TEST_PATIENCE: Duration = Duration::from_millis(50);

    /// State that stays locked, here by the calling thread itself, where
    /// `Mutex::lock` may panic, is an error that names the state, for a reader and
    /// for a step, once the patience has passed; free state locks. The patience is
    /// the short one of the tests, which the engine's lock path takes as a
    /// parameter, so the two waits take a fraction of a second, not twice
    /// [`LOCK_PATIENCE`].
    #[test]
    fn state_that_stays_locked_is_an_error_of_the_reader_and_the_step() {
        let started = Instant::now();
        let state = Mutex::new(vec![1]);
        let held = lock(&state, WARNINGS, TEST_PATIENCE).unwrap();
        let read = lock(&state, WARNINGS, TEST_PATIENCE).unwrap_err();
        assert_eq!(read.what(), WARNINGS);
        assert!(read.waited() >= TEST_PATIENCE, "{read:?}");
        let step = step_lock(&state, WARNINGS, TEST_PATIENCE).unwrap_err();
        assert!(
            step.message
                .starts_with("could not lock the build's warnings for repeated reasons"),
            "{step}"
        );
        drop(held);
        assert_eq!(*step_lock(&state, WARNINGS, TEST_PATIENCE).unwrap(), [1]);
        assert!(
            started.elapsed() < LOCK_PATIENCE,
            "the test waited {:?}",
            started.elapsed()
        );
    }

    /// The protocol of a live connection is not stored: two connections that
    /// differ only in their protocol, or in whether it is known, store as one
    /// record of the address and port.
    #[test]
    fn stored_connections_drop_the_protocol() {
        let address = "127.0.0.1:80".parse().unwrap();
        let live = std::collections::BTreeSet::from([
            kizz_trace::Connection::Ip(address, None),
            kizz_trace::Connection::Ip(address, Some(kizz_trace::Protocol::Tcp)),
            kizz_trace::Connection::Ip(address, Some(kizz_trace::Protocol::Udp)),
        ]);
        assert_eq!(stored_connections(&live), [kizz_store::Connection::Ipv4 {
            address: [127, 0, 0, 1],
            port: 80,
        }]);
    }
}
