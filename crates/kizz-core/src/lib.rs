// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz build engine.
//!
//! This crate holds discovery, Markdown parsing, the Starlark runtime, step keys,
//! cache checks, explanations, ordering, observation reports, and running
//! `kizz execute`. It contains no Linux-specific code: it runs commands only through
//! the tracer interface of `kizz_trace`, reads extended attributes only through that
//! interface's attribute query, and keeps its records in `kizz_store`, so its tests
//! use a fake tracer.
//!
//! * [`discovery`]: every `kizz.md` under the current directory, in the default order.
//! * [`tasks`]: the task blocks of a `kizz.md`.
//! * [`targets`]: target names, target expressions joined with `+`, and task selection.
//! * [`project`]: discovery and parsing together, with their configuration errors.
//! * [`runtime`]: the Starlark runtime of task programs, with module loading, the program
//!   hash, and the `env` and `fs` functions.
//! * [`dotenv`]: the dotenv files that `env.load_file` and `env.read` read.
//! * [`files`]: the file operations behind the `fs` functions, which record every access
//!   and every file a write changed.
//! * [`step`]: the step specification that `run()` builds, and the step executor the
//!   runtime hands it to.
//! * [`warning`]: the warnings of discovery and parsing.
//! * [`key`]: step keys, derived with BLAKE3 from a deterministic CBOR encoding.
//! * [`lookup`]: program lookup through the `PATH` of a task environment or of the caller
//!   of `kizz execute`.
//! * [`patterns`]: the path patterns of `ignore` and `track`.
//! * [`network`]: the network policy of a step, `run()`'s `network` argument, with the
//!   rule type and its parser.
//! * [`sockets`]: the Unix socket policy of a step, `run()`'s `sockets` argument, with
//!   the pattern type and its parser.
//! * [`shell`]: the detection of a shell that `run()` gives an inline script, a
//!   best-effort check of the `run()` call alone.
//! * [`names`]: the shared name cache of one invocation, which looks up the host names of
//!   the steps' `network` lists once each, through every resolver, with one lookup in
//!   flight for each name.
//! * [`dns`]: the answering policy of one traced command's intercepted DNS, which
//!   answers, forwards or refuses each question, grants the addresses of allowed names to
//!   the command's live allow-list, and records the names looked up.
//! * [`observe`](mod@observe): the recorded state of every path a step touched.
//! * [`outputs`]: capturing and restoring pure step outputs from the output cache.
//! * [`states`]: the in-memory concurrent cache of file states and hashes of one build,
//!   so a file is hashed once per build.
//! * [`check`](mod@check): the cache check, which compares a step's recorded observations
//!   with the file system.
//! * [`engine`]: the engine side of the step executor, which checks the cache for each
//!   step, replays a hit, and otherwise runs the step through the tracer and stores its
//!   record, unless the result is not cached.
//! * [`explain`](mod@explain): why each step ran, from the cache check, the step-position
//!   records, and the last-writer records, with the warning for steps that re-run for a
//!   self-inflicted reason.
//! * [`render`]: the one-line and full reasons as output shows them, and the status of a
//!   progress line.
//! * [`progress`]: the progress lines of a build, their times, and the counts and text of
//!   its final line.
//! * [`records`]: the machine format of a build, `kizz build --json` and `--output`: JSON
//!   Lines records built from the same model as the progress lines.
//! * [`why`](mod@why): the report of `kizz why`, read from the cache.
//! * [`report`]: observation reports, built from the tracer's process trees and the
//!   commands' outcomes, and written as text or JSON, hierarchical or compact.
//! * [`execute`](mod@execute): running one command for `kizz execute`, with the caller's
//!   environment and working directory, the kept terminal and the process tree, and its
//!   exit status and observation report, without the cache.
//! * [`build`](mod@build): building the selected tasks in passes, in the default or
//!   learned order, until a pass does no work, with failure handling and the pass limit.
//! * [`run`](mod@run): running one task by its name for `kizz run`, once, with its
//!   arguments, the nearest task of the name winning, and the observation report of `kizz
//!   run --output`.
//! * [`fetch`](mod@fetch): the fetch cache of a build, which decides when a fetched
//!   source is checked upstream, through the fetchers of `kizz_fetch`, and what a failed
//!   check does, and keeps what it fetched in the fetch store.
//! * [`mirror`]: mirroring a fetched tree into a destination directory, the plan of every
//!   call checked in full before anything is written.
//! * [`vendor`]: the `.kizz.vendor` file of a vendored mirror, which is its record.
//! * [`cleanup`]: the entries `kizz cache clean` removes because their files are gone,
//!   and the entries `kizz cache reset` wipes for the tasks under a path.
//! * [`pool`]: the worker pool that runs a command's parallel work, whose threads start
//!   through `kizz_threads`, so `rayon`'s global pool never starts.
//! * [`preload`]: `.kizz.json`, the file that preloads a build with the order it learned:
//!   its format, its warnings, the identities of tasks in it, and the text that a
//!   successful build writes.
//!
//! State that one thread changes through shared references lives in a `Cell`, which
//! the private `cells` module takes out, changes and puts back, where a `RefCell`
//! borrow would panic while the cell is borrowed; state that threads share is locked
//! with `kizz_threads::lock`, where `Mutex::lock` may panic ("Kizz never panics").

pub mod build;
mod cells;
pub mod check;
pub mod cleanup;
pub mod discovery;
pub mod dns;
pub mod dotenv;
pub mod engine;
pub mod execute;
pub mod explain;
pub mod fetch;
pub mod files;
pub mod key;
pub mod lookup;
pub mod mirror;
pub mod names;
pub mod network;
pub mod observe;
pub mod outputs;
pub mod patterns;
pub mod pool;
pub mod preload;
pub mod progress;
pub mod project;
pub mod records;
pub mod render;
pub mod report;
pub mod run;
pub mod runtime;
pub mod shell;
pub mod sockets;
pub mod states;
pub mod step;
pub mod targets;
pub mod tasks;
pub mod vendor;
pub mod warning;
pub mod why;

pub use build::{
    BuildEvents, BuildOutcome, BuildReport, ChangingInput, FailedTask, INTERRUPTED,
    LEARNED_PASS_LIMIT, NoEvents, Pass, ProgramWrite, TaskResult, UncheckedStep, Unsettled, build,
    build_scoped, learned_order, pass_limit, task_id, task_label,
};
pub use check::{Checked, RACY_WINDOW_NANOS, check};
pub use cleanup::{
    Cleaned, MirrorFiles, MirrorRemovalError, RemovedMirrorFiles, ResetPlan, all_mirrors, clean,
    plan_reset,
};
pub use discovery::{Discovery, KIZZ_FILE_NAME, KizzFile, default_order, discover};
pub use dns::{
    CommandDecider, CommandRedirect, DECIDE_PATIENCE, DnsServers, LookedUp, LookupOutcome,
    MAX_LOOKED_UP_NAMES, RESOLVER_SOCKETS, command_decider_redirect, command_redirect,
    resolver_sockets,
};
pub use dotenv::DotenvError;
pub use engine::{
    Engine, NoStepEvents, NoTerminal, StandardInput, StepDenial, StepEvents, StepLookupsRefused,
    TaskSteps, TerminalCheck, UnknownCalls,
};
pub use execute::{
    ExecuteRequest, Executed, STATUS_FAILED, STATUS_NOT_EXECUTABLE, STATUS_NOT_FOUND, execute,
    exit_status, not_executed,
};
pub use explain::{
    Baseline, InputContext, RepeatedWarning, RewrittenInput, StepDecision, TaskIdentity,
    carried_from, changed_inputs, combine_fetches, rewrite_differences, rewritten_inputs,
    spec_reasons,
};
pub use fetch::{
    AtCommit, Decision, FetchCache, FetchCacheError, FetchOptions, FetchWarning, Fetched,
    FileCounts, LoadNotice, SystemClock, UpdateOutcome, WallClock,
};
pub use files::{
    AccessOutcomes, COPY_BUFFER, ChangedFile, FileChanges, FileError, Files, StoredFile,
    stable_json,
};
pub use key::{KeyError, Occurrences, STEP_KEY_CONTEXT, step_key};
pub use lookup::{
    NoPathError, PATH_VARIABLE, ProgramLookup, ProgramSearch, check_path, find_program,
    search_program, search_step_program,
};
pub use names::{ClockedLookups, NameCache, NameCacheError, NameLookups, TTL_FLOOR, WARM_TIMEOUT};
pub use network::{
    DEFAULT_PORT, DNS_PORT, NetworkPolicy, NetworkRule, RuleError, RuleHost, RuleProblem,
    RuleProtocol, SystemNameservers,
};
pub use observe::{
    HashCounter, Observed, access_bits, changed_after_read, is_kernel_path, kernel_links, observe,
    path_state, reaches_kernel, record_attributes,
};
pub use patterns::{PathPatterns, PatternError, REGEX_PREFIX};
pub use pool::{MAX_WORKERS, PoolError, WorkerPool};
pub use preload::{
    Edge, FileReason, Found, ORDER_FORMAT, ORDER_SECTION, OrderSection, PRELOAD_COMMENT,
    PRELOAD_FILE_NAME, PRELOAD_FORMAT, PRELOAD_SCHEMA, Preload, SectionReason, build_edges,
    cache_knowledge, identities, order_to_write, rewrite, task_identity, usable_edges,
};
pub use project::{ConfigError, LoadError, Project, load};
pub use render::{
    CACHED, ChangedField, Detail, Entry, InputFacts, InputKind, REWRITTEN_CHANGED, REWRITTEN_SAME,
    RUNS_AGAIN, Render, VERBOSE_ENTRIES, access_kinds, change_text, change_word, changed_fields,
    changed_names, detail_lines, input_kinds, is_own_rewrite, kind_counts, kinds_label,
    summary_kind,
};
pub use report::{
    CommandInput, CommandOutcome, Execution, JSON_FIELDS, JsonField, Report, ReportFormat,
    ReportMode, TaskProgramInput,
};
pub use run::{NameError, RunObservations, RunReport, run, select_by_name, task_level};
pub use runtime::{
    PrintSink, ProgramHash, ProgramLoad, ProgramParts, RemoteLoads, TaskFailure, TaskInfo,
    TaskProgram, TaskRun, UncheckedExit, UnexpectedExit,
};
pub use sockets::{SocketPattern, SocketPatternError, SocketPatternProblem, SocketsPolicy};
pub use states::FileStates;
pub use step::{StepError, StepExecutor, StepOutcome, StepSpec, StepStdin};
pub use targets::{
    Selected, TARGET_NAME_RULE, TargetExpr, TargetExprError, canonical_name, is_valid_target,
    names_equal,
};
pub use tasks::{
    OptionProblem, ParsedFile, TASK_LANGUAGE, TASK_NAME_RULE, TASK_OPTION_KEYS, TagDoc, Task,
    TaskOptions, doc_summary, parse_tasks,
};
pub use warning::Warning;
pub use why::{
    StepMetadata, WhyNameLookup, WhyReport, WhyStep, WhyTask, task_lines, why, why_at, why_by_name,
};
