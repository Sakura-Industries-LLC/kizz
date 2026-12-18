// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The Starlark runtime of task programs.
//!
//! A task program is a task block plus every module it loads, directly or
//! indirectly. [`TaskProgram::load`] reads and evaluates the modules, records each
//! module read as an access of the task, and computes the [`ProgramHash`] that
//! covers the block and every module. [`TaskProgram::run`] then evaluates the block,
//! handing each `run()` call to a [`StepExecutor`].
//!
//! Programs use the extended Starlark dialect, so top-level `if` and `for` work.
//! The globals are the standard ones with `json.encode` and `json.decode`, plus
//! `run`, `fetch`, `gethostname`, `env`, `fs`, `print`, and `fail`; `load` is a
//! statement, and `task` describes the running task. Functions from modules act
//! on the task that calls them, and calling `run()` while a module is being
//! loaded, outside any task, is an error.
//!
//! `fetch()` writes one file of a remote source to a destination, in a task and
//! while a module loads, through the build's fetch cache: the source is checked as
//! the cache's rules say, and the destination is written from the fetch store, as
//! `fs.write` writes, only when its content differs. It returns a `fetch_result`.
//!
//! A `load` target that starts with a scheme and `://` names a remote module, which
//! a build fetches through its fetch cache ([`RemoteLoads`]), with the `ttl` and
//! `on_failure` of the URL's fragment, whose `${VAR}` takes its value from the
//! caller environment. A remote module's identity is its canonical URL; the Starlark
//! parser names it by that URL and its revision, so errors and tracebacks name both,
//! and a module that it loads by a relative path resolves against its location and
//! is read at its commit. Every other target is a local path, as before.
//!
//! Each positional argument of `run()` is a string, or a list or tuple of strings,
//! lists or tuples, which expands in place, in order and at any depth, into the
//! step's command. The expansion walks the values with its own stack, fails on a
//! list or tuple that contains itself, and stops past a million values, so it never
//! recurses without bound and always ends.
//!
//! The task environment starts empty, and only the `env` functions change it;
//! `env.caller` and `env.inherit` read the caller environment that
//! [`TaskProgram::run`] is given, never the process environment. The task
//! environment and the caller environment exist only while the task runs, so while
//! a module is being loaded, the `env` functions other than `env.read` are errors,
//! like `run()`. The `fs` functions and `env.read` work there too, and every file
//! access they make, like each module read, is recorded against the task, as is
//! every file that `fs.write` or `fs.write_json` changes.
//!
//! `run()` returns a value of the runtime's own Starlark type, `run_result`, with
//! the attributes `rc`, `signal`, `stdout` and `stderr` or `output`, and `cached`.
//! The value notes when the program reads `rc` or `signal`, or encodes the value
//! with `json.encode` or `fs.write_json`, which encode it as an object of its
//! attributes, as they encoded the struct that `run()` returned before. So when the
//! program ends, [`TaskRun::unchecked`] lists every step that exited with a
//! non-zero code or was killed by a signal, whose `run()` had no `expect`, and
//! whose result the program never checked ("Exit codes and failure").
//!
//! The runtime never panics ("Kizz never panics"): the state of the running task
//! and of a module being loaded lives in `Cell`s, which the private `cells` module
//! takes out, changes and puts back, where `RefCell` borrows would panic while the
//! cell is borrowed; and the blank lines that put the block at its line of the
//! `kizz.md` are pushed into space reserved with `String::try_reserve_exact`, where
//! `str::repeat` would panic on a length that overflows.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    fmt, fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use allocative::Allocative;
use kizz_fetch::{
    OnFailure, Scheme, Source, SourceError, SourceKind, ValidatorKind, is_remote, parse_fragment,
};
use kizz_store::{
    ContentHash, FetchDecision, FetchExplanation, FetchKind, MachinePart, ModuleHash, ModuleName,
    Sha256Hash, SourceContent,
};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, CaptureMode, CapturedOutput, NotAbsoluteError, Termination,
};
use starlark::{
    PrintHandler,
    any::ProvidesStaticType,
    collections::{SmallMap, StarlarkHasher},
    docs::{DocFunction, DocItem, DocMember},
    environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module},
    eval::{Evaluator, FileLoader},
    pagable::{
        StarlarkDeserialize, StarlarkDeserializeContext, StarlarkSerialize,
        StarlarkSerializeContext,
    },
    starlark_module,
    syntax::{AstModule, Dialect},
    values::{
        AllocValue, Heap, StarlarkValue, UnpackValue, Value, ValueIdentity, ValueLike,
        bytes::StarlarkBytes,
        dict::{Dict, DictRef, UnpackDictEntries},
        list::ListRef,
        list_or_tuple::UnpackListOrTuple,
        none::{NoneOr, NoneType},
        starlark_value,
        string::StarlarkStr,
        structs::AllocStruct,
        tuple::{TupleRef, UnpackTuple},
    },
};

use crate::{
    cells,
    dotenv::{self, DotenvError},
    fetch::{
        AtCommit, FetchCache, FetchOptions, Fetched, FileCounts, LoadNotice, UpdateOutcome, lexical,
    },
    files::{AccessOutcomes, FileChanges, FileError, Files, StoredFile},
    mirror::{self, TreeMatch},
    network::{NetworkPolicy, NetworkRule, RuleError},
    shell::{self, InlineShell},
    sockets::{SocketPattern, SocketPatternError, SocketsPolicy},
    step::{StepError, StepExecutor, StepOutcome, StepSpec, StepStdin},
    tasks::Task,
};

/// The context string from which the program hash key is derived. A change to how
/// the hash is computed changes the version at its end.
const PROGRAM_HASH_CONTEXT: &str = "kizz task program hash, version 1";

/// The running task, as task programs see it through `task` and as messages name
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    /// The absolute directory of the task's `kizz.md`, the task directory.
    pub dir: AbsolutePath,
    /// The absolute path of the task's `kizz.md`.
    pub file: AbsolutePath,
    /// The path of the task's `kizz.md`, relative to the directory discovery started
    /// in, as messages show it.
    pub relative_file: PathBuf,
    /// The line of the block's opening fence, counting from 1.
    pub line: usize,
    /// The index of the task block in its `kizz.md`, counting from zero.
    pub index: u32,
    /// The name of the task, as written on its opening fence.
    pub name: String,
    /// The nearest heading above the block, the task's heading, if there is one.
    pub heading: Option<String>,
    /// The targets on the block, in the order written.
    pub targets: Vec<String>,
    /// The requested targets that selected the task.
    pub selected: Vec<String>,
    /// The task's arguments, which programs read as `task.args`: empty under
    /// `kizz build`. They are not part of the task program hash.
    pub args: Vec<String>,
    /// Whether the block's `cache=never` option marks the task, so every command of
    /// the task runs as if it were marked `always`.
    pub cache_never: bool,
    /// Whether the block's `interactive=true` option marks the task interactive.
    pub interactive: bool,
    /// The block's Starlark source.
    pub source: String,
}

impl TaskInfo {
    /// The information of `task`, selected by the requested targets `selected`, with
    /// no arguments, as `kizz build` runs it.
    ///
    /// # Errors
    ///
    /// Returns [`NotAbsoluteError`] when the task's `kizz.md` path is not absolute.
    pub fn new(
        task: &Task,
        selected: &[String],
    ) -> Result<Self, NotAbsoluteError> {
        let file = AbsolutePath::new(&task.id.file)?;
        let dir = parent_dir(&file);
        Ok(Self {
            dir,
            file,
            relative_file: task.relative_file.clone(),
            line: task.line,
            index: task.id.index,
            name: task.name.clone(),
            heading: task.heading.clone(),
            targets: task.targets.clone(),
            selected: selected.to_vec(),
            args: Vec::new(),
            cache_never: task.options.cache_never,
            interactive: task.options.interactive,
            source: task.source.clone(),
        })
    }

    /// The information of `task` as `kizz run` runs it: with the arguments `args`,
    /// which its program reads as `task.args`, and an empty `task.selected`,
    /// because no target selected the task.
    ///
    /// # Errors
    ///
    /// Returns [`NotAbsoluteError`] when the task's `kizz.md` path is not absolute.
    pub fn for_run(
        task: &Task,
        args: Vec<String>,
    ) -> Result<Self, NotAbsoluteError> {
        Ok(Self {
            args,
            ..Self::new(task, &[])?
        })
    }

    /// The name that prefixes the task's `print` output: the task's name.
    #[must_use]
    pub fn display_name(&self) -> String {
        self.name.clone()
    }
}

/// Where the lines that task programs `print` go.
pub trait PrintSink {
    /// Take one line of plain `print` output, already prefixed with the task's
    /// [`TaskInfo::display_name`]: its name, else its heading, else its location. A
    /// build holds it with the task's run; `kizz run` shows it at once.
    fn print_line(
        &self,
        line: &str,
    );

    /// Show one line `text` of `print(..., debug=True)` at once: it is never held.
    /// `task` is the task's [`TaskInfo::display_name`], and `file` and `line` are
    /// where the `print()` call is: the absolute path of the task's `kizz.md` for a
    /// call in its block, else the module's path or canonical URL, and the line,
    /// counting from 1. The sink adds the pass. Without its own way, it takes the
    /// line as [`PrintSink::print_line`] does, as `<task>  <file>:<line>: <text>`.
    fn debug_line(
        &self,
        task: &str,
        file: &Path,
        line: usize,
        text: &str,
    ) {
        self.print_line(&format!("{task}  {}:{line}: {text}", file.display()));
    }
}

/// The BLAKE3 hash of a task program: the block and every module the task loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProgramHash([u8; 32]);

impl ProgramHash {
    /// The hash with these bytes, as a stored task record holds it.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The hash's bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ProgramHash {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A step whose exit status was not one its `expect` list accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnexpectedExit {
    /// The step's argument vector.
    pub argv: Vec<String>,
    /// The step's working directory: the task directory, or its `run()`'s `cwd=`
    /// resolved against it.
    pub cwd: AbsolutePath,
    /// How the command ended.
    pub termination: Termination,
    /// The acceptable exit codes.
    pub expect: Vec<i32>,
    /// The command's raw captured output.
    pub output: CapturedOutput,
}

impl fmt::Display for UnexpectedExit {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let expected: Vec<String> = self.expect.iter().map(ToString::to_string).collect();
        writeln!(
            f,
            "command `{}`: {}, but `expect` accepts exit code {}",
            self.argv.join(" "),
            self.termination,
            if expected.is_empty() {
                "none".to_owned()
            } else {
                expected.join(" or ")
            },
        )?;
        write_captured(f, &self.output)
    }
}

/// Write the captured output `output` under a header for each stream.
fn write_captured(
    f: &mut fmt::Formatter<'_>,
    output: &CapturedOutput,
) -> fmt::Result {
    match output {
        CapturedOutput::Split { stdout, stderr } => {
            write_output(f, "stdout", stdout)?;
            write_output(f, "stderr", stderr)
        },
        CapturedOutput::Merged { output } => write_output(f, "output", output),
    }
}

/// A step whose command exited with a non-zero code or was killed by a signal,
/// whose `run()` had no `expect`, and whose result the task program never checked:
/// it never read the result's `rc` or `signal` and never encoded the result
/// ("Exit codes and failure"). A result from the cache counts like any other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncheckedExit {
    /// The position of the step in the task's run, counting from zero: the number
    /// of `run()` calls that reached the executor before it.
    pub position: u32,
    /// The step's argument vector.
    pub argv: Vec<String>,
    /// The step's working directory: the task directory, or its `run()`'s `cwd=`
    /// resolved against it.
    pub cwd: AbsolutePath,
    /// How the command ended: never with exit code 0.
    pub termination: Termination,
    /// The command's raw captured output.
    pub output: CapturedOutput,
    /// Whether the result came from the cache.
    pub cached: bool,
}

impl UncheckedExit {
    /// The command as messages name it: its arguments joined with spaces.
    #[must_use]
    pub fn command(&self) -> String {
        self.argv.join(" ")
    }
}

impl fmt::Display for UncheckedExit {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        writeln!(
            f,
            "command `{}`: {}, which the task program never checked: its `run()` has no \
             `expect`, and the program never read the result's `rc` or `signal`",
            self.command(),
            self.termination,
        )?;
        write_captured(f, &self.output)
    }
}

/// The message of a task that `--fail-unchecked` fails because its program left
/// the steps `exits` unchecked, under the command `invoked`, such as `kizz build`
/// or `kizz run`: a line that says so and names the command with the option, then
/// each command with its exit status and its captured output.
fn unchecked_message(
    exits: &[UncheckedExit],
    invoked: &str,
) -> String {
    let mut message = unchecked_headline(exits.len(), invoked);
    message.push('\n');
    for exit in exits {
        message.push_str(&exit.to_string());
    }
    message
}

/// The line that says that the task program left `count` non-zero exits
/// unchecked, and that `invoked --fail-unchecked` makes that fail the task.
pub(crate) fn unchecked_headline(
    count: usize,
    invoked: &str,
) -> String {
    format!(
        "the task program left {} unchecked, and `{invoked} --fail-unchecked` makes that fail \
         the task",
        if count == 1 {
            "a non-zero exit".to_owned()
        } else {
            format!("{count} non-zero exits")
        }
    )
}

/// Write one captured stream under a header, decoded as UTF-8 with invalid bytes
/// replaced.
fn write_output(
    f: &mut fmt::Formatter<'_>,
    name: &str,
    bytes: &[u8],
) -> fmt::Result {
    writeln!(f, "--- {name} ---")?;
    let text = String::from_utf8_lossy(bytes);
    if text.ends_with('\n') || text.is_empty() {
        write!(f, "{text}")
    } else {
        writeln!(f, "{text}")
    }
}

/// Why a task failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskFailure {
    /// The program failed: `fail()`, a Starlark error, a module that cannot be
    /// loaded, a step the executor could not run, or `run()` called while a module
    /// loads. The message includes the Starlark stack when there is one.
    #[error("{message}")]
    Program {
        /// The error message.
        message: String,
    },
    /// A step's exit status was not in its `expect` list.
    #[error("{exit}{message}")]
    UnexpectedExit {
        /// The command, its exit status, and its captured output.
        exit: Box<UnexpectedExit>,
        /// The Starlark error message with the stack of the `run()` call.
        message: String,
    },
    /// The program ended, and left steps unchecked, which fails the task with
    /// `kizz build --fail-unchecked` or `kizz run --fail-unchecked` ("Exit codes and
    /// failure").
    #[error("{}", unchecked_message(.exits, .invoked))]
    Unchecked {
        /// Each unchecked step, in the order the program ran them, with its command,
        /// its exit status, and its captured output.
        exits: Vec<UncheckedExit>,
        /// The command that was given `--fail-unchecked`, as the message names it:
        /// `kizz build` or `kizz run` (see [`Engine::command_name`]).
        ///
        /// [`Engine::command_name`]: crate::Engine::command_name
        invoked: &'static str,
    },
}

impl TaskFailure {
    /// A program failure with `message`.
    fn program(message: impl fmt::Display) -> Self {
        Self::Program {
            message: message.to_string(),
        }
    }
}

/// The most values that the expansion of `run()`'s positional arguments visits:
/// the positional arguments, and every string, list and tuple inside them, alike.
/// The bound keeps the expansion of lists that share lists, which can double at each
/// level, under a million steps, and it refuses no command that Linux could start.
const MAX_ARGUMENT_VALUES: usize = 1_000_000;

/// Where a value among `run()`'s positional arguments is: the positional argument,
/// counted from 1, and the index path within it, as Starlark indexing writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArgumentPlace {
    /// The positional argument, counted from 1.
    argument: usize,
    /// The index into each list or tuple on the way to the value, outermost first;
    /// empty for the positional argument itself.
    path: Vec<usize>,
}

impl fmt::Display for ArgumentPlace {
    /// `3` for a positional argument itself, and `2 at [1][0]` for `x[1][0]` where
    /// `x` is the second positional argument.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{}", self.argument)?;
        if !self.path.is_empty() {
            f.write_str(" at ")?;
            for index in &self.path {
                write!(f, "[{index}]")?;
            }
        }
        Ok(())
    }
}

/// A list or tuple that the expansion of `run()`'s positional arguments is inside.
struct ArgumentFrame<'v> {
    /// The elements of the list or tuple.
    items: &'v [Value<'v>],
    /// The index of the next element to visit.
    next: usize,
    /// The identity of the list or tuple, which the cycle check holds while the
    /// expansion is inside it.
    identity: ValueIdentity<'v>,
}

/// The elements of `value` and its type, `list` or `tuple`, when it is a list or a
/// tuple, frozen or not.
fn list_or_tuple_items(value: Value<'_>) -> Option<(&[Value<'_>], &'static str)> {
    if let Some(list) = ListRef::from_value(value) {
        return Some((list.content(), value.get_type()));
    }
    TupleRef::from_value(value).map(|tuple| (tuple.content(), value.get_type()))
}

/// The command that `run()`'s positional arguments `arguments` give: each string as
/// one argument, unchanged, and each list or tuple expanded in place, in order and at
/// any depth.
///
/// The walk uses an explicit stack of frames, never recursion, so no depth of nesting
/// can overflow the thread's stack. The identities of the lists and tuples on the
/// current path are held in a set, so a list or tuple met again inside itself is an
/// error, while the same list used twice side by side is not. Every visited value
/// counts towards [`MAX_ARGUMENT_VALUES`], so lists that share lists end promptly.
/// Errors come in the order of the walk.
///
/// # Errors
///
/// Returns [`RunError::ArgumentType`] for a value that is neither a string nor a list
/// or tuple, [`RunError::SelfContaining`] for a list or tuple met again inside
/// itself, and [`RunError::TooManyValues`] past the bound.
fn expand_arguments(arguments: &[Value<'_>]) -> Result<Vec<String>, RunError> {
    let mut argv = Vec::new();
    let mut visited: usize = 0;
    for (position, &argument) in arguments.iter().enumerate() {
        let number = position.saturating_add(1);
        let mut stack: Vec<ArgumentFrame<'_>> = Vec::new();
        let mut on_path: HashSet<ValueIdentity<'_>> = HashSet::new();
        let mut pending = Some(argument);
        loop {
            if let Some(value) = pending.take() {
                if visited >= MAX_ARGUMENT_VALUES {
                    return Err(RunError::TooManyValues);
                }
                visited = visited.saturating_add(1);
                let place = || {
                    ArgumentPlace {
                        argument: number,
                        path: stack
                            .iter()
                            .map(|frame| frame.next.saturating_sub(1))
                            .collect(),
                    }
                };
                if let Some(text) = value.unpack_str() {
                    argv.push(text.to_owned());
                } else if let Some((items, kind)) = list_or_tuple_items(value) {
                    let identity = value.identity();
                    if !on_path.insert(identity) {
                        return Err(RunError::SelfContaining {
                            place: place(),
                            kind,
                        });
                    }
                    stack.push(ArgumentFrame {
                        items,
                        next: 0,
                        identity,
                    });
                } else {
                    return Err(RunError::ArgumentType {
                        place: place(),
                        kind: value.get_type(),
                    });
                }
            }
            let Some(frame) = stack.last_mut() else {
                break;
            };
            if let Some(&item) = frame.items.get(frame.next) {
                frame.next = frame.next.saturating_add(1);
                pending = Some(item);
            } else {
                on_path.remove(&frame.identity);
                stack.pop();
            }
        }
    }
    Ok(argv)
}

/// The network policy that `run()`'s `network` argument gives: `False` or no
/// argument denies, `True` allows all, and a list or tuple of strings is a list of
/// rules, each parsed by [`NetworkRule::parse`]; an empty list is valid.
///
/// # Errors
///
/// Returns [`RunError::NetworkType`] for a value of another type,
/// [`RunError::NetworkElement`] for an element that is not a string, and
/// [`RunError::NetworkRule`] for an invalid rule.
fn network_policy(value: Option<Value<'_>>) -> Result<NetworkPolicy, RunError> {
    let Some(value) = value else {
        return Ok(NetworkPolicy::Deny);
    };
    if let Some(allow) = value.unpack_bool() {
        return Ok(if allow {
            NetworkPolicy::AllowAll
        } else {
            NetworkPolicy::Deny
        });
    }
    let Some((items, _)) = list_or_tuple_items(value) else {
        return Err(RunError::NetworkType(value.get_type()));
    };
    let mut rules = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(text) = item.unpack_str() else {
            return Err(RunError::NetworkElement {
                position: index.saturating_add(1),
                kind: item.get_type(),
            });
        };
        rules.push(NetworkRule::parse(text)?);
    }
    Ok(NetworkPolicy::Rules(rules))
}

/// The Unix socket policy that `run()`'s `sockets` argument gives: `False` or no
/// argument denies, `True` allows all, and a list or tuple of strings is a list of
/// patterns, each parsed by [`SocketPattern::parse`]; an empty list is valid.
///
/// # Errors
///
/// Returns [`RunError::SocketsType`] for a value of another type,
/// [`RunError::SocketsElement`] for an element that is not a string, and
/// [`RunError::SocketsPattern`] for an invalid pattern.
fn sockets_policy(value: Option<Value<'_>>) -> Result<SocketsPolicy, RunError> {
    let Some(value) = value else {
        return Ok(SocketsPolicy::Deny);
    };
    if let Some(allow) = value.unpack_bool() {
        return Ok(if allow {
            SocketsPolicy::AllowAll
        } else {
            SocketsPolicy::Deny
        });
    }
    let Some((items, _)) = list_or_tuple_items(value) else {
        return Err(RunError::SocketsType(value.get_type()));
    };
    let mut patterns = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(text) = item.unpack_str() else {
            return Err(RunError::SocketsElement {
                position: index.saturating_add(1),
                kind: item.get_type(),
            });
        };
        patterns.push(SocketPattern::parse(text)?);
    }
    Ok(SocketsPolicy::Patterns(patterns))
}

/// The fewest characters, Unicode scalar values after trimming white space, that
/// `run(inline_shell_reason=...)` accepts.
const MIN_INLINE_SHELL_REASON: usize = 20;

/// The reason that `run()`'s `inline_shell_reason` argument gives, trimmed.
///
/// # Errors
///
/// Returns [`RunError::InlineShellReasonTooShort`] for a reason shorter than
/// [`MIN_INLINE_SHELL_REASON`] characters after trimming.
fn inline_shell_reason_text(reason: &str) -> Result<String, RunError> {
    let trimmed = reason.trim();
    let length = trimmed.chars().count();
    if length < MIN_INLINE_SHELL_REASON {
        return Err(RunError::InlineShellReasonTooShort(length));
    }
    Ok(trimmed.to_owned())
}

/// Errors that `run()`, the `env` and `fs` functions, and module loading raise
/// inside Starlark.
#[derive(Debug, thiserror::Error)]
enum RunError {
    /// A function that needs the running task was called while a module was being
    /// loaded, outside any task.
    #[error("{call} cannot be called while {module} is being loaded, outside any task")]
    WhileLoading {
        /// The function, such as `run()`.
        call: &'static str,
        /// The module being loaded, as messages show it.
        module: String,
    },
    /// `run()` was called with no program.
    #[error("run() needs a program: run(\"program\", \"argument\", ...)")]
    NoProgram,
    /// A positional argument of `run()`, or a value inside one, is neither a string
    /// nor a list or tuple.
    #[error("run(): argument {place} is of type {kind}, not a string, list or tuple")]
    ArgumentType {
        /// Where the value is.
        place: ArgumentPlace,
        /// The value's type, as Starlark's `type()` names it.
        kind: &'static str,
    },
    /// A list or tuple among the positional arguments of `run()` contains itself,
    /// directly or through other lists or tuples.
    #[error("run(): argument {place} is a {kind} that contains itself")]
    SelfContaining {
        /// Where the list or tuple is met again inside itself.
        place: ArgumentPlace,
        /// `list` or `tuple`.
        kind: &'static str,
    },
    /// The positional arguments of `run()` would expand to more values than
    /// [`MAX_ARGUMENT_VALUES`].
    #[error(
        "run(): the arguments expand to more than {max} strings, lists and tuples",
        max = MAX_ARGUMENT_VALUES
    )]
    TooManyValues,
    /// `capture` was neither `"split"` nor `"merged"`.
    #[error("run(): capture must be \"split\" or \"merged\", not \"{0}\"")]
    Capture(String),
    /// `machine` named a part that the machine state does not have.
    #[error(
        "run(): machine has no part \"{0}\"; the parts are {parts}",
        parts = MachinePart::names_text()
    )]
    MachinePart(String),
    /// `network` was neither a boolean nor a list or tuple.
    #[error("run(): network must be True, False, or a list or tuple of rules, not {0}")]
    NetworkType(&'static str),
    /// An element of a `network` list or tuple was not a string.
    #[error("run(): network rule {position} is of type {kind}, not a string")]
    NetworkElement {
        /// The element's position, from 1.
        position: usize,
        /// The element's type, as Starlark's `type()` names it.
        kind: &'static str,
    },
    /// A `network` rule is invalid.
    #[error("run(): {0}")]
    NetworkRule(#[from] RuleError),
    /// `sockets` was neither a boolean nor a list or tuple.
    #[error("run(): sockets must be True, False, or a list or tuple of patterns, not {0}")]
    SocketsType(&'static str),
    /// An element of a `sockets` list or tuple was not a string.
    #[error("run(): sockets pattern {position} is of type {kind}, not a string")]
    SocketsElement {
        /// The element's position, from 1.
        position: usize,
        /// The element's type, as Starlark's `type()` names it.
        kind: &'static str,
    },
    /// A `sockets` pattern is invalid.
    #[error("run(): {0}")]
    SocketsPattern(#[from] SocketPatternError),
    /// `interactive=True` in a task that is not marked `interactive=true`.
    #[error(
        "run(): interactive=True is allowed only in a task marked `interactive=true`, and the \
         task `{0}` is not marked `interactive=true`"
    )]
    NotInteractiveTask(String),
    /// `interactive=True` together with `stdin`, which it excludes.
    #[error(
        "run(): interactive=True and stdin cannot be used together: an interactive command reads \
         the terminal"
    )]
    InteractiveStdin,
    /// `inline_shell_reason` was shorter than [`MIN_INLINE_SHELL_REASON`]
    /// characters after trimming.
    #[error(
        "run(): inline_shell_reason must be at least {min} characters long after trimming white \
         space, and it has {0}",
        min = MIN_INLINE_SHELL_REASON
    )]
    InlineShellReasonTooShort(usize),
    /// A shell runs an inline script, and the call gave no `inline_shell_reason`.
    #[error(
        "run(): this call runs {0} and gives no inline_shell_reason. {advice} {url}. {reason}",
        advice = shell::INLINE_SHELL_ADVICE,
        url = shell::INLINE_SHELL_URL,
        reason = shell::INLINE_SHELL_REASON_ADVICE
    )]
    InlineShell(InlineShell),
    /// The executor could not run the step.
    #[error("run(): {0}")]
    Step(#[from] StepError),
    /// The exit status was not in the `expect` list.
    #[error("run(): command `{command}`: {termination}, which `expect` does not accept")]
    Unexpected {
        /// The command.
        command: String,
        /// How it ended.
        termination: Termination,
    },
    /// A loader was asked for a module it was not given.
    #[error("module `{0}` was not loaded")]
    NotLoaded(String),
    /// A file operation of an `env` or `fs` function failed.
    #[error("{call}: {error}")]
    File {
        /// The function, such as `fs.read()`.
        call: &'static str,
        /// What went wrong.
        error: FileError,
    },
    /// A dotenv file has a syntax error.
    #[error("{call}: {path}:{}: {}", .error.line, .error.message)]
    Dotenv {
        /// The function, `env.load_file()` or `env.read()`.
        call: &'static str,
        /// The dotenv file.
        path: AbsolutePath,
        /// The line and what is wrong with it.
        error: DotenvError,
    },
    /// A variable name or value cannot be part of an environment.
    #[error("{call}: invalid variable {name:?}: {reason}")]
    Variable {
        /// The function, such as `env.set()`.
        call: &'static str,
        /// The variable's name.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A value cannot be written as JSON.
    #[error("fs.write_json(): {0}")]
    NotJson(String),
    /// `indent` was negative.
    #[error("fs.write_json(): indent must be 0 or more, not {0}")]
    Indent(i32),
    /// A JSON number has no Starlark value.
    #[error("fs.read_json(): the number {0} is out of range")]
    NumberRange(String),
    /// A JSON key has no Starlark dict key.
    #[error("fs.read_json(): the key {0:?} cannot be a dict key")]
    JsonKey(String),
    /// A `run()` result was to be stored as a frozen value, which never happens,
    /// because a result exists only while its task runs.
    #[error("a run() result exists only while its task runs, so it cannot be stored")]
    NotStored,
    /// A `fetch()` call failed.
    #[error("fetch(): {0}")]
    Fetch(String),
    /// A `fetch()` result was to be stored as a frozen value, which never happens,
    /// because a result exists only while its program runs.
    #[error("a fetch() result exists only while its program runs, so it cannot be stored")]
    FetchResultNotStored,
    /// `fs.file()` was not given exactly one argument.
    #[error("fs.file() takes one path, not {0} arguments")]
    FileArguments(usize),
    /// A path-taking parameter was given neither a string nor a `file`.
    #[error("{call}: {parameter} must be a string or a file, not {kind}")]
    PathType {
        /// The function, such as `fs.read()`.
        call: &'static str,
        /// The parameter, such as `path`.
        parameter: &'static str,
        /// The Starlark type of the value given.
        kind: String,
    },
    /// A `file` value was to be stored as a frozen value, which never happens,
    /// because a `file` exists only while its program runs.
    #[error("a file value exists only while its program runs, so it cannot be stored")]
    FileNotStored,
    /// `stdin` was given a value that is no string, bytes or `file`.
    #[error("run(): stdin must be a string, bytes or a file, not {0}")]
    StdinType(String),
}

/// The state of the task whose program is being evaluated, reached by `run()`
/// and the `env` and `fs` functions through the evaluator's `extra`.
#[derive(ProvidesStaticType)]
struct TaskState<'a> {
    /// The task.
    task: &'a TaskInfo,
    /// Runs the task's steps.
    executor: &'a dyn StepExecutor,
    /// Where the program's `print()` lines go.
    printer: &'a TaskPrinter<'a>,
    /// The caller environment, which `env.caller` and `env.inherit` read.
    caller: &'a BTreeMap<String, String>,
    /// The task environment, which starts empty.
    env: Cell<BTreeMap<String, String>>,
    /// Every file access the program makes.
    accesses: Cell<Accesses>,
    /// Every file the program changes.
    changes: Cell<FileChanges>,
    /// How each file access of the program ended, when the run notes it for the
    /// report of `kizz run --output`, and otherwise `None`.
    outcomes: Cell<Option<AccessOutcomes>>,
    /// The step whose exit status `expect` did not accept, if any.
    unexpected: Cell<Option<UnexpectedExit>>,
    /// The number of `run()` calls that reached the executor so far, which is the
    /// position of the next step in the task's run.
    started: Cell<u32>,
    /// The position of the step whose `run()` failed the program, by an exit
    /// status that `expect` did not accept or by a failure of the executor.
    failed_step: Cell<Option<u32>>,
    /// The steps that exited with a non-zero code or were killed by a signal and
    /// had no `expect`, in the order they ran, each with whether the program
    /// checked its result.
    watched: Cell<Vec<Watched>>,
    /// The fetch cache of the build, through which `fetch()` reaches upstream, or
    /// `None` when the program runs outside a build.
    fetch: Option<&'a FetchCache<'a>>,
    /// The fetches of the program, in the order it made them.
    fetches: Cell<Vec<FetchExplanation>>,
    /// How long each fetch of `fetches` took, in nanoseconds, in the same order.
    fetch_nanos: Cell<Vec<u64>>,
    /// The preload file of the directory where kizz runs, which kizz owns and the
    /// program may not write, when the build named it.
    owned: Option<&'a AbsolutePath>,
}

/// A step that is unchecked unless the program checks its result before it ends:
/// reads its `rc` or `signal`, or encodes it.
struct Watched {
    /// The step, as it is reported when it stays unchecked.
    exit: UncheckedExit,
    /// Set when the program reads the result's `rc` or `signal`, or encodes the
    /// result; shared with the [`RunResult`] that `run()` returned for the step.
    checked: Arc<AtomicBool>,
}

/// Marks an evaluator that loads a module, outside any task.
#[derive(ProvidesStaticType)]
struct LoadingModule<'a> {
    /// The module being loaded, as messages name it: its path, or its canonical URL
    /// and revision.
    module: String,
    /// The directory of the task that loads it, against which `fs` paths resolve.
    dir: AbsolutePath,
    /// Where the `print()` lines of the module's top-level code go.
    printer: &'a TaskPrinter<'a>,
    /// Every file access the module's top-level code makes.
    accesses: Cell<Accesses>,
    /// Every file the module's top-level code changes.
    changes: Cell<FileChanges>,
    /// How each file access of the module's top-level code ended, when the run
    /// notes it, and otherwise `None`.
    outcomes: Cell<Option<AccessOutcomes>>,
    /// The fetch cache of the build, through which `fetch()` reaches upstream, or
    /// `None` when the program is loaded outside a build.
    fetch: Option<&'a FetchCache<'a>>,
    /// The fetches of the module's top-level code, in the order it made them.
    fetches: Cell<Vec<FetchExplanation>>,
    /// How long each fetch of `fetches` took, in nanoseconds, in the same order.
    fetch_nanos: Cell<Vec<u64>>,
    /// The preload file of the directory where kizz runs, which kizz owns and the
    /// module's top-level code may not write, when the build named it.
    owned: Option<&'a AbsolutePath>,
}

/// The error for `call`, a function that needs the running task, when `eval`
/// evaluates no task.
fn outside_task(
    eval: &Evaluator<'_, '_, '_>,
    call: &'static str,
) -> starlark::Error {
    let module = eval
        .extra
        .and_then(|extra| extra.downcast_ref::<LoadingModule>())
        .map_or_else(
            || "a module".to_owned(),
            |loading| format!("the module {}", loading.module),
        );
    starlark::Error::new_other(RunError::WhileLoading { call, module })
}

/// Call `f` with the state of the task that `eval` evaluates.
///
/// # Errors
///
/// Fails when `eval` loads a module, outside any task, or when `f` fails.
fn with_task<R>(
    eval: &Evaluator<'_, '_, '_>,
    call: &'static str,
    f: impl FnOnce(&TaskState<'_>) -> Result<R, RunError>,
) -> starlark::Result<R> {
    let state = eval
        .extra
        .and_then(|extra| extra.downcast_ref::<TaskState>())
        .ok_or_else(|| outside_task(eval, call))?;
    f(state).map_err(starlark::Error::new_other)
}

/// Call `f` with the file operations of the task that `eval` evaluates or loads a
/// module for, so every access and every change is recorded against that task, and
/// the outcome of every access is noted when the run notes outcomes.
///
/// The accesses, the changes and the outcomes are taken out of their cells for the
/// length of `f`, which only does file operations and reaches none of the cells,
/// and put back after it.
///
/// # Errors
///
/// Fails when `f` fails.
fn with_files<R>(
    eval: &Evaluator<'_, '_, '_>,
    call: &'static str,
    f: impl FnOnce(&mut Files<'_>) -> Result<R, RunError>,
) -> starlark::Result<R> {
    let extra = eval.extra;
    let (dir, accesses, changes, outcomes, owned) = if let Some(state) =
        extra.and_then(|extra| extra.downcast_ref::<TaskState>())
    {
        (
            &state.task.dir,
            &state.accesses,
            &state.changes,
            &state.outcomes,
            state.owned,
        )
    } else if let Some(loading) = extra.and_then(|extra| extra.downcast_ref::<LoadingModule>()) {
        (
            &loading.dir,
            &loading.accesses,
            &loading.changes,
            &loading.outcomes,
            loading.owned,
        )
    } else {
        return Err(outside_task(eval, call));
    };
    let result = cells::update(accesses, |accesses| {
        cells::update(changes, |changes| {
            let start = changes.len();
            let result = cells::update(outcomes, |outcomes| {
                f(&mut Files::new(dir, accesses, changes)
                    .noting(outcomes.as_mut())
                    .owning(owned))
            });
            if call == "fetch()" {
                changes.fetched_after(start);
            }
            result
        })
    });
    result.map_err(starlark::Error::new_other)
}

/// The names of the attributes of a `fetch()` result, `fetch_result`, in the order
/// that the value shows them.
pub const FETCH_RESULT_ATTRIBUTES: &[&str] =
    &["path", "files", "changed", "revision", "checked", "stale"];

/// The directory that `fetch()` destinations of the program that `eval` evaluates
/// resolve against, the task directory, and the build's fetch cache, when the
/// program runs in a build; `None` when `eval` evaluates neither a task nor a
/// module that loads.
fn fetch_context<'e>(
    eval: &'e Evaluator<'_, '_, '_>
) -> Option<(&'e AbsolutePath, Option<&'e FetchCache<'e>>)> {
    let extra = eval.extra?;
    if let Some(state) = extra.downcast_ref::<TaskState>() {
        return Some((&state.task.dir, state.fetch));
    }
    extra
        .downcast_ref::<LoadingModule>()
        .map(|loading| (&loading.dir, loading.fetch))
}

/// The `fetch()` call that `eval` is making, as messages name it: the file that
/// holds it and its line.
fn fetch_site(eval: &Evaluator<'_, '_, '_>) -> String {
    eval.call_stack_top_location().map_or_else(
        || "fetch()".to_owned(),
        |span| {
            format!(
                "{}:{}",
                span.filename(),
                span.resolve_span().begin.line.saturating_add(1)
            )
        },
    )
}

/// Note `explanation`, a fetch that the program that `eval` evaluates made, with
/// the running task or the module being loaded; outside both it goes nowhere.
fn note_fetch(
    eval: &Evaluator<'_, '_, '_>,
    explanation: FetchExplanation,
) {
    let Some(extra) = eval.extra else {
        return;
    };
    let cell = if let Some(state) = extra.downcast_ref::<TaskState>() {
        &state.fetches
    } else if let Some(loading) = extra.downcast_ref::<LoadingModule>() {
        &loading.fetches
    } else {
        return;
    };
    cells::update(cell, |fetches| fetches.push(explanation));
}

/// Give each fetch that the program that `eval` evaluates noted since the
/// `fetch()` call that began at `started`, and that has no time yet, the time
/// since then, so the times stay in step with the fetches.
fn time_fetches(
    eval: &Evaluator<'_, '_, '_>,
    started: Instant,
) {
    let Some(extra) = eval.extra else {
        return;
    };
    let (fetches, times) = if let Some(state) = extra.downcast_ref::<TaskState>() {
        (&state.fetches, &state.fetch_nanos)
    } else if let Some(loading) = extra.downcast_ref::<LoadingModule>() {
        (&loading.fetches, &loading.fetch_nanos)
    } else {
        return;
    };
    let count = cells::update(fetches, |fetches| fetches.len());
    let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    cells::update(times, |times| times.resize(count.max(times.len()), nanos));
}

/// The explanation of a fetch of `kind` from `source` that used what it found
/// without a check and without the store, offline: an existing destination used
/// as it is, which is `stale` when it could not be verified.
fn offline_explanation(
    source: &Source,
    kind: FetchKind,
    stale: bool,
) -> FetchExplanation {
    FetchExplanation {
        url: source.canonical().to_owned(),
        kind,
        decision: FetchDecision::Offline,
        old_revision: None,
        new_revision: None,
        stale,
        written: 0,
        removed: 0,
        adopted: 0,
    }
}

/// The value of the hexadecimal digit `digit`, in either case, if it is one.
fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => digit.checked_sub(b'0'),
        b'a'..=b'f' => {
            digit
                .checked_sub(b'a')
                .and_then(|value| value.checked_add(10))
        },
        b'A'..=b'F' => {
            digit
                .checked_sub(b'A')
                .and_then(|value| value.checked_add(10))
        },
        _ => None,
    }
}

/// The SHA-256 hash whose 64 hexadecimal digits are `text`, if they are.
fn parse_sha256(text: &str) -> Option<Sha256Hash> {
    if text.len() != 64 {
        return None;
    }
    let mut digits = text.bytes().map(hex_value);
    let mut hash = [0_u8; 32];
    for byte in &mut hash {
        let high = digits.next()??;
        let low = digits.next()??;
        *byte = high.wrapping_shl(4) | low;
    }
    Some(Sha256Hash(hash))
}

/// The options of a `fetch()` call from its keyword arguments, each checked: `ttl`
/// an integer of 0 or more, `on_failure` one of the policies, `sha256` 64
/// hexadecimal digits, and `headers` a dict of strings. No message holds a header
/// value.
fn fetch_options(
    ttl: Option<Value<'_>>,
    on_failure: &str,
    sha256: Option<&str>,
    headers: Option<Value<'_>>,
) -> Result<FetchOptions, RunError> {
    let ttl = match ttl {
        None => 0,
        Some(value) => {
            // `unpack_value` errs on an integer outside `u64`, and gives `None` for
            // a value that is not an integer; both get the one message.
            u64::unpack_value(value).ok().flatten().ok_or_else(|| {
                RunError::Fetch(format!(
                    "`ttl` accepts an integer of 0 or more seconds, not {}",
                    value.to_repr()
                ))
            })?
        },
    };
    let on_failure = OnFailure::from_name(on_failure).ok_or_else(|| {
        RunError::Fetch(format!(
            "`on_failure` accepts \"fail\", \"warn\" or \"reuse\", not {on_failure:?}"
        ))
    })?;
    let sha256 = sha256
        .map(|text| {
            parse_sha256(text).ok_or_else(|| {
                RunError::Fetch(format!(
                    "`sha256` accepts 64 hexadecimal digits, not {text:?}"
                ))
            })
        })
        .transpose()?;
    let mut pairs = Vec::new();
    if let Some(value) = headers.filter(|value| !value.is_none()) {
        let dict = DictRef::from_value(value).ok_or_else(|| {
            RunError::Fetch(format!(
                "`headers` accepts a dict of strings, such as {{\"Authorization\": token}}, not a \
                 value of type {}",
                value.get_type()
            ))
        })?;
        for (name, header) in dict.iter() {
            let (Some(name_text), Some(header_text)) = (name.unpack_str(), header.unpack_str())
            else {
                return Err(RunError::Fetch(format!(
                    "`headers` accepts a dict of strings, but it maps a value of type {} to a \
                     value of type {}",
                    name.get_type(),
                    header.get_type()
                )));
            };
            pairs.push((name_text.to_owned(), header_text.to_owned()));
        }
    }
    Ok(FetchOptions {
        ttl,
        on_failure,
        sha256,
        headers: pairs,
        at_commit: None,
    })
}

/// The patterns of a `fetch()` call's `match`: `None` when it is omitted or `None`,
/// and otherwise its strings, which must be a list.
fn fetch_match(value: Option<Value<'_>>) -> Result<Option<Vec<String>>, RunError> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    let not_a_list = || {
        RunError::Fetch(format!(
            "`match` accepts a list of patterns, strings such as \"**/*.md\", not {}",
            value.to_repr()
        ))
    };
    let list = ListRef::from_value(value).ok_or_else(not_a_list)?;
    list.content()
        .iter()
        .map(|item| item.unpack_str().map(str::to_owned).ok_or_else(not_a_list))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// The source of a `fetch()` call's `url`, which must parse and have no fragment,
/// and take `headers` only on `https` and `http`.
fn fetch_source(
    url: &str,
    options: &FetchOptions,
) -> Result<Source, RunError> {
    let source = Source::parse(url).map_err(|error| RunError::Fetch(error.to_string()))?;
    let shown = source.display();
    if source.fragment().is_some() {
        return Err(RunError::Fetch(format!(
            "`{shown}` has a fragment after `#`, which only a `load` URL takes; give `fetch()` \
             its options as the keyword arguments `ttl` and `on_failure`, such as \
             fetch(url, to, ttl=3600, on_failure=\"warn\")"
        )));
    }
    if !options.headers.is_empty() && !matches!(source.scheme(), Scheme::Https | Scheme::Http) {
        return Err(RunError::Fetch(format!(
            "`headers` is for `https` and `http` URLs only, and `{shown}` is a `{}` URL",
            source.scheme()
        )));
    }
    Ok(source)
}

/// The destination file of a `fetch()` of `source` to `to`, relative to `dir`
/// unless absolute, and its name: a `to` that ends in `/` is a directory, in which
/// the file takes the last segment of the URL's path, and any other `to` names the
/// file, which must not be an existing directory.
fn fetch_destination(
    dir: &AbsolutePath,
    to: &str,
    source: &Source,
) -> Result<(AbsolutePath, String), RunError> {
    if to.is_empty() {
        return Err(RunError::Fetch(
            "`to` is empty: name the file, or a directory that ends in `/`".to_owned(),
        ));
    }
    let path = if to.ends_with('/') {
        let name = source
            .file_name()
            .map_err(|error| RunError::Fetch(error.to_string()))?;
        dir.join(to).join(name)
    } else {
        dir.join(to)
    };
    if fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(RunError::Fetch(if to.ends_with('/') {
            format!(
                "{path} is a directory, and it is in the way of the file that `to` names; remove \
                 it, or give `to` another directory or a file name"
            )
        } else {
            format!(
                "`to` names {path}, which is a directory; end `to` with `/` to fetch the file \
                 into it under the URL's file name, or name the file"
            )
        }));
    }
    let name = path
        .as_path()
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    Ok((path, name))
}

/// The result of a `fetch()` of `shown` to `path`, offline and never stored: an
/// existing destination is used as it is. Given `sha256`, its hash is checked: a
/// match uses it silently, and anything else fails naming both hashes. Without
/// `sha256` it cannot be verified, which a notice says, and the result is stale. A
/// missing destination fails. Nothing is recorded in the store.
fn fetch_offline_never_stored(
    eval: &Evaluator<'_, '_, '_>,
    fetch: &FetchCache<'_>,
    path: &AbsolutePath,
    name: String,
    site: String,
    shown: String,
    sha256: Option<Sha256Hash>,
) -> starlark::Result<FetchResult> {
    let fail = |message: String| starlark::Error::new_other(RunError::Fetch(message));
    let missing = || {
        fail(format!(
            "the build is offline, and `{shown}` was never fetched on this machine, so {path} \
             cannot be written"
        ))
    };
    let target = path.to_string();
    let stale = if let Some(expected) = sha256 {
        let found = with_files(eval, "fetch()", |files| {
            files.sha256_if_present(path).map_err(|error| {
                RunError::File {
                    call: "fetch()",
                    error,
                }
            })
        })?;
        let actual = Sha256Hash(found.ok_or_else(missing)?);
        if actual != expected {
            return Err(fail(format!(
                "the build is offline, and `{shown}` was never fetched on this machine; {path} \
                 has the SHA-256 hash {actual}, but `sha256` asks for {expected}"
            )));
        }
        false
    } else {
        if !with_files(eval, "fetch()", |files| Ok(files.exists(&target)))? {
            return Err(missing());
        }
        fetch
            .notify(LoadNotice::Unverified {
                site,
                url: shown,
                path: target.clone(),
            })
            .map_err(starlark::Error::new_other)?;
        true
    };
    Ok(FetchResult {
        path: target,
        files: vec![name],
        changed: false,
        revision: None,
        checked: false,
        stale,
    })
}

/// The keyword arguments of a `fetch()` call, as the call gave them.
#[derive(Clone, Copy)]
struct FetchArguments<'v, 'a> {
    /// `ttl`.
    ttl: Option<Value<'v>>,
    /// `on_failure`.
    on_failure: &'a str,
    /// `sha256`.
    sha256: Option<&'a str>,
    /// `headers`.
    headers: Option<Value<'v>>,
    /// `match`.
    matching: Option<Value<'v>>,
    /// `vendor`.
    vendor: bool,
}

/// The `match` of a `fetch()` of `source` with `arguments`, for a tree; `None` for a
/// file, which takes neither `match` nor `vendor`.
fn tree_match(
    source: &Source,
    arguments: FetchArguments<'_, '_>,
) -> Result<Option<TreeMatch>, RunError> {
    let patterns = fetch_match(arguments.matching)?;
    if source.kind() == SourceKind::Tree {
        return TreeMatch::new(patterns.as_deref())
            .map(Some)
            .map_err(RunError::Fetch);
    }
    let shown = source.display();
    let given = if patterns.is_some() {
        "match"
    } else if arguments.vendor {
        "vendor"
    } else {
        return Ok(None);
    };
    Err(RunError::Fetch(format!(
        "`{given}` is for trees only, and `{shown}` names one file; a `git+` or `s3` URL whose \
         path ends in `/` names a tree"
    )))
}

/// Fetch `url` to `to` for the program that `eval` evaluates, with the keyword
/// arguments of `fetch()`, and return its result.
///
/// The arguments are checked before anything is asked. The source is brought up to
/// date through the build's fetch cache, with the rules of "When a source is
/// checked" and "Failure policy", and the destination is written from the content
/// store with [`Files::write_stored`], as `fs.write` writes, so the write is
/// recorded against the task, the task becomes the file's last writer when it
/// changed, and a destination that holds the content is not touched. Two calls of
/// one build that write one file from different sources fail the later one.
/// Offline, with no stored copy, an existing destination is used as it is (with
/// a notice, or checked against `sha256` when given), and nothing is recorded in
/// the store.
///
/// A tree source is mirrored into `to` by [`fetch_tree`]; `match` and `vendor` on a
/// file source fail.
fn fetch_file(
    eval: &Evaluator<'_, '_, '_>,
    url: &str,
    to: &str,
    arguments: FetchArguments<'_, '_>,
) -> starlark::Result<FetchResult> {
    let fail = |message: String| starlark::Error::new_other(RunError::Fetch(message));
    let Some((dir, fetch)) = fetch_context(eval) else {
        return Err(outside_task(eval, "fetch()"));
    };
    let options = fetch_options(
        arguments.ttl,
        arguments.on_failure,
        arguments.sha256,
        arguments.headers,
    )
    .map_err(starlark::Error::new_other)?;
    let source = fetch_source(url, &options).map_err(starlark::Error::new_other)?;
    let matcher = tree_match(&source, arguments).map_err(starlark::Error::new_other)?;
    let shown = source.display().to_owned();
    let Some(fetch) = fetch else {
        return Err(fail(format!(
            "`{shown}` cannot be fetched here: files are fetched only in a build, through its \
             fetch cache"
        )));
    };
    if let Some(matcher) = matcher {
        return fetch_tree(
            eval,
            fetch,
            dir,
            to,
            &source,
            &options,
            &matcher,
            arguments.vendor,
        );
    }
    let (path, name) = fetch_destination(dir, to, &source).map_err(starlark::Error::new_other)?;
    with_files(eval, "fetch()", |files| {
        files.refuse_owned_destination(&path).map_err(|error| {
            RunError::File {
                call: "fetch()",
                error,
            }
        })
    })?;
    let site = fetch_site(eval);
    fetch
        .claim_destination(path.as_path(), &source, &site)
        .map_err(|error| fail(error.to_string()))?;
    let fetched = match fetch.update(&source, &options) {
        Ok(UpdateOutcome::Current(fetched)) => {
            mirror::remove_temporaries_beside(&path).map_err(fail)?;
            *fetched
        },
        Ok(UpdateOutcome::NotStoredOffline) => {
            let result =
                fetch_offline_never_stored(eval, fetch, &path, name, site, shown, options.sha256)?;
            note_fetch(
                eval,
                offline_explanation(&source, FetchKind::File, result.stale),
            );
            return Ok(result);
        },
        Err(error) => return Err(fail(error.to_string())),
    };
    let SourceContent::File { file } = &fetched.record.content else {
        return Err(fail(format!(
            "`{shown}`: upstream has a tree here, not a file: add a trailing `/` to the URL to \
             fetch the tree"
        )));
    };
    let stored = StoredFile {
        size: file.size,
        blake3: file.hashes.blake3.0,
        executable: file.executable,
    };
    let changed = with_files(eval, "fetch()", |files| {
        files
            .write_stored(&path, &stored, || {
                fetch.open_file(file).map_err(io::Error::other)
            })
            .map_err(|error| {
                RunError::File {
                    call: "fetch()",
                    error,
                }
            })
    })?;
    note_fetch(
        eval,
        fetched.explanation(source.canonical(), FetchKind::File, FileCounts {
            written: u64::from(changed),
            ..FileCounts::default()
        }),
    );
    Ok(FetchResult {
        path: path.to_string(),
        files: vec![name],
        changed,
        revision: fetched.record.revision,
        checked: fetched.decision.checked(),
        stale: fetched.decision.stale(),
    })
}

/// Mirror the tree `source` into the directory `to`, relative to `dir` unless
/// absolute, for the `fetch()` call that `eval` makes, with the entries that pass
/// `matcher`, and return the call's result; a `vendor` mirror keeps its record in
/// its `.kizz.vendor`.
///
/// The directory is compared and recorded by its lexical form, with `.` and `..`
/// collapsed. It must not be a file, and it must not lie inside another mirror or
/// hold one. The source is brought up to date through the build's fetch cache, and
/// the whole mirror plan is computed and checked before anything is written
/// ([`mirror::plan`]). Offline, a vendored mirror that has its `.kizz.vendor` is
/// verified against it and nothing is written ([`fetch_vendored_offline`]); with
/// no stored copy, an existing directory is used as it is, with a notice, and
/// nothing is recorded; a missing one fails.
#[expect(
    clippy::too_many_arguments,
    reason = "the call's context, its source and destination, and the keyword arguments \
              that a tree takes"
)]
fn fetch_tree(
    eval: &Evaluator<'_, '_, '_>,
    fetch: &FetchCache<'_>,
    dir: &AbsolutePath,
    to: &str,
    source: &Source,
    options: &FetchOptions,
    matcher: &TreeMatch,
    vendor: bool,
) -> starlark::Result<FetchResult> {
    let fail = |message: String| starlark::Error::new_other(RunError::Fetch(message));
    let shown = source.display().to_owned();
    if to.is_empty() {
        return Err(fail(
            "`to` is empty: name the directory to mirror the tree into".to_owned(),
        ));
    }
    let path = AbsolutePath::new(lexical(dir.join(to).as_path()))
        .map_err(|error| fail(error.to_string()))?;
    if fs::metadata(&path).is_ok_and(|metadata| !metadata.is_dir()) {
        return Err(fail(format!(
            "`to` names {path}, which is a file; `{shown}` is a tree, which is mirrored into a \
             directory"
        )));
    }
    let site = fetch_site(eval);
    fetch
        .claim_mirror(path.as_path(), source, &site)
        .map_err(|error| fail(error.to_string()))?;
    if vendor
        && fetch.is_offline()
        && let Some(result) = fetch_vendored_offline(fetch, &path, &site, &shown)?
    {
        note_fetch(
            eval,
            offline_explanation(source, FetchKind::Tree, result.stale),
        );
        return Ok(result);
    }
    let fetched = match fetch.update(source, options) {
        Ok(UpdateOutcome::Current(fetched)) => *fetched,
        Ok(UpdateOutcome::NotStoredOffline) => {
            if !with_files(eval, "fetch()", |files| Ok(files.exists(&path.to_string())))? {
                return Err(fail(format!(
                    "the build is offline, and `{shown}` was never fetched on this machine, so \
                     {path} cannot be written"
                )));
            }
            fetch
                .notify(LoadNotice::Unverified {
                    site,
                    url: shown,
                    path: path.to_string(),
                })
                .map_err(starlark::Error::new_other)?;
            note_fetch(eval, offline_explanation(source, FetchKind::Tree, true));
            return Ok(FetchResult {
                files: mirror::local_files(&path, matcher).map_err(fail)?,
                path: path.to_string(),
                changed: false,
                revision: None,
                checked: false,
                stale: true,
            });
        },
        Err(error) => return Err(fail(error.to_string())),
    };
    let plan =
        mirror::plan(fetch, source, &path, &fetched.record, matcher, vendor).map_err(fail)?;
    let files = plan.files();
    let applied = with_files(eval, "fetch()", |operations| {
        plan.apply(operations, fetch, source, &site)
            .map_err(RunError::Fetch)
    })?;
    note_fetch(
        eval,
        fetched.explanation(source.canonical(), FetchKind::Tree, applied.counts),
    );
    Ok(FetchResult {
        path: path.to_string(),
        files,
        changed: applied.changed,
        revision: fetched.record.revision,
        checked: fetched.decision.checked(),
        stale: fetched.decision.stale(),
    })
}

/// The result of an offline `fetch()` of `shown` with `vendor=True`, at `site`,
/// into `path`, when it has a `.kizz.vendor`: the directory is verified against
/// the file, each mismatch is a notice, and nothing is written; `None` without the
/// file. The result lists the files of `.kizz.vendor`, and it is stale when a file
/// does not match.
fn fetch_vendored_offline(
    fetch: &FetchCache<'_>,
    path: &AbsolutePath,
    site: &str,
    shown: &str,
) -> starlark::Result<Option<FetchResult>> {
    let fail = |message: String| starlark::Error::new_other(RunError::Fetch(message));
    let Some(verified) = mirror::verify_vendored(path).map_err(fail)? else {
        return Ok(None);
    };
    for (file, problem) in &verified.mismatches {
        fetch
            .notify(LoadNotice::VendorMismatch {
                site: site.to_owned(),
                url: shown.to_owned(),
                path: file.clone(),
                problem: (*problem).to_owned(),
            })
            .map_err(starlark::Error::new_other)?;
    }
    Ok(Some(FetchResult {
        path: path.to_string(),
        stale: !verified.mismatches.is_empty(),
        files: verified.files,
        changed: false,
        revision: None,
        checked: false,
    }))
}

/// The value `fetch()` returns, of the Starlark type `fetch_result`, with the
/// attributes of [`FETCH_RESULT_ATTRIBUTES`].
#[derive(Debug, Clone, PartialEq, Eq, ProvidesStaticType, Allocative)]
struct FetchResult {
    /// The destination file.
    path: String,
    /// The names of the files written, sorted: one for a single file.
    files: Vec<String>,
    /// Whether the call created or changed the destination.
    changed: bool,
    /// The revision of the content: a commit ID, an `ETag`, or `None`.
    revision: Option<String>,
    /// Whether upstream was checked in this build.
    checked: bool,
    /// Whether a stored or existing copy was used without a successful check.
    stale: bool,
}

impl fmt::Display for FetchResult {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        /// A bool as Starlark shows it.
        const fn shown(value: bool) -> &'static str {
            if value { "True" } else { "False" }
        }
        let files: Vec<String> = self.files.iter().map(|file| format!("{file:?}")).collect();
        write!(
            f,
            "fetch_result(path={:?}, files=[{}], changed={}, revision={}, checked={}, stale={})",
            self.path,
            files.join(", "),
            shown(self.changed),
            self.revision
                .as_ref()
                .map_or_else(|| "None".to_owned(), |revision| format!("{revision:?}")),
            shown(self.checked),
            shown(self.stale)
        )
    }
}

impl<'v> AllocValue<'v> for FetchResult {
    fn alloc_value(
        self,
        heap: Heap<'v>,
    ) -> Value<'v> {
        heap.alloc_simple(self)
    }
}

/// The JSON encoding of `json.encode` and `fs.write_json`: an object of the
/// attributes, in their order.
impl serde::Serialize for FetchResult {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;

        let mut map = serializer.serialize_map(Some(FETCH_RESULT_ATTRIBUTES.len()))?;
        map.serialize_entry("path", &self.path)?;
        map.serialize_entry("files", &self.files)?;
        map.serialize_entry("changed", &self.changed)?;
        map.serialize_entry("revision", &self.revision)?;
        map.serialize_entry("checked", &self.checked)?;
        map.serialize_entry("stale", &self.stale)?;
        map.end()
    }
}

/// A `fetch()` result exists only while its program runs and is never stored as a
/// frozen value, so this storage, which is not JSON, refuses it.
impl StarlarkSerialize for FetchResult {
    fn starlark_serialize(
        &self,
        _ctx: &mut dyn StarlarkSerializeContext,
    ) -> starlark::Result<()> {
        Err(starlark::Error::new_other(RunError::FetchResultNotStored))
    }
}

/// A `fetch()` result is never stored, so it is never read back from storage
/// either.
impl StarlarkDeserialize for FetchResult {
    fn starlark_deserialize(
        _ctx: &mut dyn StarlarkDeserializeContext<'_>
    ) -> starlark::Result<Self> {
        Err(starlark::Error::new_other(RunError::FetchResultNotStored))
    }
}

#[starlark_value(type = "fetch_result")]
impl<'v> StarlarkValue<'v> for FetchResult {
    fn get_attr(
        &self,
        attribute: &str,
        heap: Heap<'v>,
    ) -> Option<Value<'v>> {
        Some(match attribute {
            "path" => heap.alloc(self.path.as_str()),
            "files" => heap.alloc(self.files.clone()),
            "changed" => Value::new_bool(self.changed),
            "revision" => {
                self.revision
                    .as_deref()
                    .map_or_else(Value::new_none, |revision| heap.alloc(revision))
            },
            "checked" => Value::new_bool(self.checked),
            "stale" => Value::new_bool(self.stale),
            _ => return None,
        })
    }

    fn has_attr(
        &self,
        attribute: &str,
        _heap: Heap<'v>,
    ) -> bool {
        FETCH_RESULT_ATTRIBUTES.contains(&attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        FETCH_RESULT_ATTRIBUTES
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    }

    fn equals(
        &self,
        other: Value<'v>,
    ) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other))
    }
}

/// The value `fs.file()` returns, of the Starlark type `file`: a path relative to
/// the task directory, as written. Creating one records no access, and the path
/// need not exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash, ProvidesStaticType, Allocative)]
struct FileValue {
    /// The path, as the program wrote it.
    path: String,
}

/// `str()` gives the path.
impl fmt::Display for FileValue {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.path)
    }
}

impl<'v> AllocValue<'v> for FileValue {
    fn alloc_value(
        self,
        heap: Heap<'v>,
    ) -> Value<'v> {
        heap.alloc_simple(self)
    }
}

/// The JSON encoding of `json.encode` and `fs.write_json`: the path, a string.
impl serde::Serialize for FileValue {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.path)
    }
}

/// A `file` exists only while its program runs and is never stored as a frozen
/// value, so this storage, which is not JSON, refuses it.
impl StarlarkSerialize for FileValue {
    fn starlark_serialize(
        &self,
        _ctx: &mut dyn StarlarkSerializeContext,
    ) -> starlark::Result<()> {
        Err(starlark::Error::new_other(RunError::FileNotStored))
    }
}

/// A `file` is never stored, so it is never read back from storage either.
impl StarlarkDeserialize for FileValue {
    fn starlark_deserialize(
        _ctx: &mut dyn StarlarkDeserializeContext<'_>
    ) -> starlark::Result<Self> {
        Err(starlark::Error::new_other(RunError::FileNotStored))
    }
}

#[starlark_value(type = "file")]
impl<'v> StarlarkValue<'v> for FileValue {
    fn collect_repr(
        &self,
        collector: &mut String,
    ) {
        collector.push_str("fs.file(");
        collector.push_str(&StarlarkStr::repr(&self.path));
        collector.push(')');
    }

    fn collect_str(
        &self,
        collector: &mut String,
    ) {
        collector.push_str(&self.path);
    }

    fn get_attr(
        &self,
        attribute: &str,
        heap: Heap<'v>,
    ) -> Option<Value<'v>> {
        (attribute == "path").then(|| heap.alloc(self.path.as_str()))
    }

    fn has_attr(
        &self,
        attribute: &str,
        _heap: Heap<'v>,
    ) -> bool {
        attribute == "path"
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["path".to_owned()]
    }

    fn equals(
        &self,
        other: Value<'v>,
    ) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other))
    }

    fn write_hash(
        &self,
        hasher: &mut StarlarkHasher,
    ) -> starlark::Result<()> {
        std::hash::Hash::hash(&self.path, hasher);
        Ok(())
    }
}

/// The path that `value` gives to the parameter `parameter` of `call`: a string as
/// it is, or the path of a `file`, so that a `file` behaves exactly as its path
/// string does. Any other value is an error that names `call`.
fn path_value<'v>(
    call: &'static str,
    parameter: &'static str,
    value: Value<'v>,
) -> starlark::Result<&'v str> {
    if let Some(path) = value.unpack_str() {
        return Ok(path);
    }
    if let Some(file) = value.downcast_ref::<FileValue>() {
        return Ok(file.path.as_str());
    }
    Err(starlark::Error::new_other(RunError::PathType {
        call,
        parameter,
        kind: value.get_type().to_owned(),
    }))
}

/// The `stdin` that `value` gives to `run()`: a string as text, bytes unchanged,
/// or a `file` resolved against the task directory `dir`. Any other value is an
/// error that names the accepted kinds.
fn step_stdin(
    value: Value<'_>,
    dir: &AbsolutePath,
) -> starlark::Result<StepStdin> {
    if let Some(text) = value.unpack_str() {
        return Ok(StepStdin::Text(text.to_owned()));
    }
    if let Some(bytes) = value.downcast_ref::<StarlarkBytes>() {
        return Ok(StepStdin::Bytes(bytes.as_bytes().to_vec()));
    }
    if let Some(file) = value.downcast_ref::<FileValue>() {
        return Ok(StepStdin::File(dir.join(&file.path)));
    }
    Err(starlark::Error::new_other(RunError::StdinType(
        value.get_type().to_owned(),
    )))
}

/// Check that `name` and `value` can be a variable of an environment: a name that
/// is not empty and holds no `=`, and neither holding a NUL character.
fn check_variable(
    call: &'static str,
    name: &str,
    value: &str,
) -> Result<(), RunError> {
    let reason = if name.is_empty() {
        "the name is empty"
    } else if name.contains('=') {
        "the name contains ="
    } else if name.contains('\0') || value.contains('\0') {
        "it contains a NUL character"
    } else {
        return Ok(());
    };
    Err(RunError::Variable {
        call,
        name: name.to_owned(),
        reason,
    })
}

/// Read the dotenv file at `path` for `call`: its variables, or `None` when it is
/// missing. The file is recorded as read, or probed when missing.
fn read_dotenv(
    files: &mut Files<'_>,
    call: &'static str,
    path: &str,
) -> Result<Option<BTreeMap<String, String>>, RunError> {
    let path = files.resolve(path);
    let Some(bytes) = files
        .read_bytes_if_present(&path)
        .map_err(|error| RunError::File { call, error })?
    else {
        return Ok(None);
    };
    dotenv::parse(&String::from_utf8_lossy(&bytes))
        .map(Some)
        .map_err(|error| RunError::Dotenv { call, path, error })
}

/// The variables of the dotenv file at `path`, which must exist, for `call`.
fn require_dotenv(
    files: &mut Files<'_>,
    call: &'static str,
    path: &str,
) -> Result<BTreeMap<String, String>, RunError> {
    read_dotenv(files, call, path)?.ok_or_else(|| {
        RunError::File {
            call,
            error: FileError::Io {
                action: "cannot read",
                path: files.resolve(path),
                source: std::io::Error::from(ErrorKind::NotFound),
            },
        }
    })
}

/// The modules one file loads, by the path its `load` statements give.
#[derive(Default)]
struct ModuleMap {
    /// The frozen modules.
    modules: HashMap<String, FrozenModule>,
}

impl FileLoader for ModuleMap {
    fn load(
        &self,
        path: &str,
    ) -> starlark::Result<FrozenModule> {
        self.modules
            .get(path)
            .cloned()
            .ok_or_else(|| starlark::Error::new_other(RunError::NotLoaded(path.to_owned())))
    }
}

/// Prefixes each line a program prints with the task's
/// [`TaskInfo::display_name`]: its name, else its heading, else its location.
struct TaskPrinter<'a> {
    /// The prefix: the task's name, else its heading, else `path/kizz.md:LINE`.
    name: String,
    /// The name under which the task's block is parsed, which a call location in
    /// the block names.
    block: String,
    /// The absolute path of the task's `kizz.md`, which a debug line names for a
    /// call in the block.
    file: PathBuf,
    /// Where the lines go.
    sink: &'a dyn PrintSink,
}

impl<'a> TaskPrinter<'a> {
    /// The printer of the task `task`, whose lines go to `sink`.
    fn new(
        task: &TaskInfo,
        sink: &'a dyn PrintSink,
    ) -> Self {
        Self {
            name: task.display_name(),
            block: task.relative_file.display().to_string(),
            file: task.file.as_path().to_path_buf(),
            sink,
        }
    }

    /// Show `text`, which `print(..., debug=True)` printed in the file `file`, as
    /// the call location names it, at line `line`: one debug line for each of its
    /// lines, at once.
    fn debug(
        &self,
        file: &str,
        line: usize,
        text: &str,
    ) {
        let path = if file == self.block {
            self.file.clone()
        } else {
            PathBuf::from(file)
        };
        for part in text.split('\n') {
            self.sink.debug_line(&self.name, &path, line, part);
        }
    }
}

impl PrintHandler for TaskPrinter<'_> {
    fn println(
        &self,
        text: &str,
    ) -> starlark::Result<()> {
        for line in text.split('\n') {
            self.sink.print_line(&format!("{}: {line}", self.name));
        }
        Ok(())
    }
}

/// The printer of the task program or module that `eval` evaluates, or `None`
/// outside both.
fn printer_of<'e>(eval: &'e Evaluator<'_, '_, '_>) -> Option<&'e TaskPrinter<'e>> {
    let extra = eval.extra?;
    if let Some(state) = extra.downcast_ref::<TaskState>() {
        return Some(state.printer);
    }
    extra
        .downcast_ref::<LoadingModule>()
        .map(|loading| loading.printer)
}

/// The globals of task programs and modules.
#[starlark_module]
fn kizz_globals(builder: &mut GlobalsBuilder) {
    /// Return the local machine's hostname from `/proc/sys/kernel/hostname`,
    /// with trailing whitespace trimmed.
    ///
    /// Tracks no files and has no side effects. Useful for explicitly allowing
    /// the local host in a `run(..., network=[...])` allow-list.
    fn gethostname() -> starlark::Result<String> {
        let host = fs::read_to_string("/proc/sys/kernel/hostname").map_err(|error| {
            starlark::Error::new_other(io::Error::new(
                error.kind(),
                format!("gethostname(): could not read /proc/sys/kernel/hostname: {error}"),
            ))
        })?;
        Ok(host.trim().to_owned())
    }

    /// Print the values, each as `str()` shows it, separated by spaces.
    ///
    /// A plain `print()` line is held with the task's run: `kizz build` shows it
    /// under `--verbose` and in the block of a failing task, and `kizz run` shows it
    /// at once. With `debug = True`, a keyword-only bool, the line goes to standard
    /// error at once, never held, in every pass, as `<task>  <file>:<line>  pass N:
    /// <text>`, where `file:line` is the call; it is for finding out why a script
    /// does not do what is expected. `debug` is in no step key or record.
    fn print<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(require = named, default = false)] debug: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let texts: Vec<String> = args.items.iter().map(|value| value.to_str()).collect();
        let text = texts.join(" ");
        let location = eval.call_stack_top_location();
        if let Some(printer) = printer_of(eval) {
            if debug {
                let (file, line) = location.map_or_else(
                    || (String::new(), 0),
                    |span| {
                        (
                            span.filename().to_owned(),
                            span.resolve_span().begin.line.saturating_add(1),
                        )
                    },
                );
                printer.debug(&file, line, &text);
            } else {
                printer.println(&text)?;
            }
        }
        Ok(NoneType)
    }

    /// Run a command and return its result.
    ///
    /// The positional arguments are the program, then its arguments. Each is a
    /// string, or a list or tuple of strings, lists or tuples, which expands in
    /// place, in order and at any depth, so `[]` adds nothing. With
    /// `expect = None`, `run()` always returns; with a list of exit codes, the task
    /// fails when the exit code is not in it or a signal killed the command. A
    /// non-zero exit or a signal without `expect` is unchecked unless the program
    /// reads the result's `rc` or `signal`, or encodes the result, before it ends.
    /// With `interactive = True`, allowed only in a task marked `interactive=true`,
    /// the command gets the terminal, and nothing of its output is captured. Every
    /// command of a task marked `interactive=true` is untraced and never cached.
    /// `stdin` is text, bytes, or a `file` that kizz opens as the command's
    /// standard input and records as an input that the command read.
    /// `inline_shell_reason` says why a shell runs an inline script; it is at
    /// least 20 characters after trimming, stored with the step, and not part of
    /// the step key. A shell given an inline script without it fails the task
    /// before anything runs; on any other call it is accepted and not stored.
    #[expect(
        clippy::too_many_arguments,
        reason = "run() takes every parameter that \"Running commands\" lists, as Starlark \
                  keywords"
    )]
    fn run<'v>(
        #[starlark(args)] argv: UnpackTuple<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] stdin: NoneOr<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] env: NoneOr<
            UnpackDictEntries<&str, NoneOr<&str>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] cwd: NoneOr<Value<'v>>,
        #[starlark(require = named, default = "split")] capture: &str,
        #[starlark(require = named, default = false)] stream: bool,
        #[starlark(require = named, default = false)] interactive: bool,
        #[starlark(require = named, default = false)] always: bool,
        #[starlark(require = named, default = false)] untraced: bool,
        #[starlark(require = named)] network: Option<Value<'v>>,
        #[starlark(require = named)] sockets: Option<Value<'v>>,
        #[starlark(require = named, default = UnpackListOrTuple::default())]
        ignore: UnpackListOrTuple<String>,
        #[starlark(require = named, default = UnpackListOrTuple::default())]
        track: UnpackListOrTuple<String>,
        #[starlark(require = named, default = false)] timestamps: bool,
        #[starlark(require = named, default = UnpackListOrTuple::default())]
        machine: UnpackListOrTuple<String>,
        #[starlark(require = named, default = NoneOr::None)] expect: NoneOr<UnpackListOrTuple<i32>>,
        #[starlark(require = named, default = NoneOr::None)] inline_shell_reason: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let Some(state) = eval
            .extra
            .and_then(|extra| extra.downcast_ref::<TaskState>())
        else {
            return Err(outside_task(eval, "run()"));
        };
        if interactive {
            if !state.task.interactive {
                return Err(starlark::Error::new_other(RunError::NotInteractiveTask(
                    state.task.display_name(),
                )));
            }
            if matches!(stdin, NoneOr::Other(_)) {
                return Err(starlark::Error::new_other(RunError::InteractiveStdin));
            }
        }
        let argv = expand_arguments(&argv.items).map_err(starlark::Error::new_other)?;
        let cwd = match cwd {
            NoneOr::None => None,
            NoneOr::Other(cwd) => Some(path_value("run()", "cwd", cwd)?),
        };
        let stdin = match stdin {
            NoneOr::None => StepStdin::None,
            NoneOr::Other(value) => step_stdin(value, &state.task.dir)?,
        };
        if argv.is_empty() {
            return Err(starlark::Error::new_other(RunError::NoProgram));
        }
        let capture = match capture {
            "split" => CaptureMode::Split,
            "merged" => CaptureMode::Merged,
            other => {
                return Err(starlark::Error::new_other(RunError::Capture(
                    other.to_owned(),
                )));
            },
        };
        let mut machine = machine.items;
        if let Some(unknown) = machine
            .iter()
            .find(|name| MachinePart::from_name(name).is_none())
        {
            return Err(starlark::Error::new_other(RunError::MachinePart(
                unknown.clone(),
            )));
        }
        machine.sort();
        machine.dedup();
        let network = network_policy(network).map_err(starlark::Error::new_other)?;
        let sockets = sockets_policy(sockets).map_err(starlark::Error::new_other)?;
        let inline_shell_reason = inline_shell_reason
            .into_option()
            .map(inline_shell_reason_text)
            .transpose()
            .map_err(starlark::Error::new_other)?;
        // The inline-shell check (Q18, Q19): a shell given an inline script needs a
        // reason; a reason on any other call is accepted and not kept.
        let inline_shell_reason = match shell::inline_shell(&argv, &stdin) {
            Some(found) if inline_shell_reason.is_none() => {
                return Err(starlark::Error::new_other(RunError::InlineShell(found)));
            },
            Some(_) => inline_shell_reason,
            None => None,
        };
        let mut step_env = cells::cloned(&state.env);
        if let NoneOr::Other(entries) = env {
            for (name, value) in entries.entries {
                match value {
                    NoneOr::Other(value) => {
                        step_env.insert(name.to_owned(), value.to_owned());
                    },
                    NoneOr::None => {
                        step_env.remove(name);
                    },
                }
            }
        }
        let step = StepSpec {
            argv,
            stdin,
            env: step_env,
            cwd: cwd.map_or_else(|| state.task.dir.clone(), |cwd| state.task.dir.join(cwd)),
            capture,
            stream,
            always,
            // Every command of an interactive task is untraced, whatever the call
            // gave ("Interactive commands").
            untraced: untraced || state.task.interactive,
            interactive,
            network,
            sockets,
            ignore: ignore.items,
            track: track.items,
            timestamps,
            machine,
            expect: expect.into_option().map(|codes| codes.items),
            inline_shell_reason,
        };
        let position = state.started.get();
        state.started.set(position.saturating_add(1));
        let outcome = state.executor.execute(&step).map_err(|error| {
            state.failed_step.set(Some(position));
            starlark::Error::new_other(RunError::from(error))
        })?;
        if let Some(expect) = &step.expect
            && !matches!(outcome.termination, Termination::Exited(code) if expect.contains(&code))
        {
            let error = RunError::Unexpected {
                command: step.command(),
                termination: outcome.termination,
            };
            state.failed_step.set(Some(position));
            state.unexpected.set(Some(UnexpectedExit {
                argv: step.argv,
                cwd: step.cwd,
                termination: outcome.termination,
                expect: expect.clone(),
                output: outcome.output,
            }));
            return Err(starlark::Error::new_other(error));
        }
        let result = RunResult::new(&outcome);
        if step.expect.is_none() && outcome.termination != Termination::Exited(0) {
            let watched = Watched {
                exit: UncheckedExit {
                    position,
                    argv: step.argv,
                    cwd: step.cwd,
                    termination: outcome.termination,
                    output: outcome.output,
                    cached: outcome.cached,
                },
                checked: Arc::clone(&result.checked),
            };
            cells::update(&state.watched, |steps| steps.push(watched));
        }
        Ok(eval.heap().alloc(result))
    }

    /// Fetch the file or tree `url` to `to` and return its `fetch_result`.
    ///
    /// `to` is relative to the task directory unless absolute; a `to` that ends in
    /// `/` is a directory, and the file takes the last segment of the URL's path.
    /// The source is checked upstream as `ttl` and `on_failure` say, and the file is
    /// written from the fetch store only when its content differs. `sha256` makes the
    /// content's hash required and the source immutable, and `headers` adds request
    /// headers to an `https` or `http` request, which are never stored or printed. A
    /// tree is mirrored into the directory `to`, with the files whose paths in the
    /// tree pass the patterns of `match`; with `vendor`, the mirror's record is its
    /// `.kizz.vendor`, for a mirror that the project commits.
    #[expect(
        clippy::too_many_arguments,
        reason = "fetch() takes every parameter that \"Fetching a file\", \"Mirroring a \
                  tree\" and \"Vendoring\" list, as Starlark keywords"
    )]
    fn fetch<'v>(
        url: &str,
        to: Value<'v>,
        #[starlark(require = named)] ttl: Option<Value<'v>>,
        #[starlark(require = named, default = "fail")] on_failure: &str,
        #[starlark(require = named, default = NoneOr::None)] sha256: NoneOr<&str>,
        #[starlark(require = named)] headers: Option<Value<'v>>,
        #[starlark(require = named)] r#match: Option<Value<'v>>,
        #[starlark(require = named, default = false)] vendor: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let to = path_value("fetch()", "to", to)?;
        let started = Instant::now();
        let fetched = fetch_file(eval, url, to, FetchArguments {
            ttl,
            on_failure,
            sha256: sha256.into_option(),
            headers,
            matching: r#match,
            vendor,
        });
        time_fetches(eval, started);
        let result = fetched?;
        Ok(eval.heap().alloc(result))
    }
}

/// The output of a `run()` result in the shape of its capture mode, decoded as
/// UTF-8 with invalid bytes replaced.
#[derive(Debug, Clone, PartialEq, Eq, Allocative)]
enum ResultOutput {
    /// With `capture = "split"`: standard output and standard error apart.
    Split {
        /// Standard output.
        stdout: String,
        /// Standard error.
        stderr: String,
    },
    /// With `capture = "merged"`: both streams in the order they were written.
    Merged {
        /// Both streams.
        output: String,
    },
}

/// The captured output of a `run()` result as the raw bytes, in the shape of its
/// capture mode, for the attributes `stdout_bytes` and `stderr_bytes` or
/// `output_bytes`.
#[derive(Debug, Clone, PartialEq, Eq, Allocative)]
enum ResultBytes {
    /// With `capture = "split"`: standard output and standard error apart.
    Split {
        /// Standard output.
        stdout: Vec<u8>,
        /// Standard error.
        stderr: Vec<u8>,
    },
    /// With `capture = "merged"`: both streams in the order they were written.
    Merged {
        /// Both streams.
        output: Vec<u8>,
    },
}

/// The value `run()` returns, of the Starlark type `run_result`: the attributes
/// `rc`, `signal`, `stdout` and `stderr` or `output` for the capture mode, and
/// `cached`, with the values a struct of them had, so `dir()`, `hasattr` and
/// `getattr` work as for that struct, and besides them the raw captured bytes as
/// `stdout_bytes` and `stderr_bytes` or `output_bytes`, which `str()`, equality
/// and the JSON encoding leave out.
///
/// The value notes when the program checks it: reads `rc` or `signal`, as an
/// attribute or with `getattr`, or encodes the value with `json.encode` or
/// `fs.write_json`, also inside an encoded list or dict ("Exit codes and
/// failure"); `hasattr`, `dir()`, printing the value, and reading the output,
/// as text or as bytes, or `cached` do not.
#[derive(Debug, ProvidesStaticType, Allocative)]
struct RunResult {
    /// The exit code, or `None` when a signal killed the command.
    rc: Option<i32>,
    /// The signal that killed the command, or `None` when it exited.
    signal: Option<i32>,
    /// The captured output.
    output: ResultOutput,
    /// The captured output as the raw bytes.
    bytes: ResultBytes,
    /// Whether the result came from the cache.
    cached: bool,
    /// Set once the program reads `rc` or `signal` or encodes the value; shared with
    /// the runtime's [`Watched`] entry of the step, when it has one.
    checked: Arc<AtomicBool>,
}

impl RunResult {
    /// The result of a step that ended as `outcome`, not checked yet.
    fn new(outcome: &StepOutcome) -> Self {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Self {
            rc: outcome.termination.code(),
            signal: outcome.termination.signal(),
            output: match &outcome.output {
                CapturedOutput::Split { stdout, stderr } => {
                    ResultOutput::Split {
                        stdout: text(stdout),
                        stderr: text(stderr),
                    }
                },
                CapturedOutput::Merged { output } => {
                    ResultOutput::Merged {
                        output: text(output),
                    }
                },
            },
            bytes: match &outcome.output {
                CapturedOutput::Split { stdout, stderr } => {
                    ResultBytes::Split {
                        stdout: stdout.clone(),
                        stderr: stderr.clone(),
                    }
                },
                CapturedOutput::Merged { output } => {
                    ResultBytes::Merged {
                        output: output.clone(),
                    }
                },
            },
            cached: outcome.cached,
            checked: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The names of the attributes, in the order the struct had them:
    /// [`SPLIT_RESULT_ATTRIBUTES`] or [`MERGED_RESULT_ATTRIBUTES`], for the capture
    /// mode.
    const fn attributes(&self) -> &'static [&'static str] {
        match self.output {
            ResultOutput::Split { .. } => SPLIT_RESULT_ATTRIBUTES,
            ResultOutput::Merged { .. } => MERGED_RESULT_ATTRIBUTES,
        }
    }

    /// The names of the attributes of the raw output for the capture mode:
    /// [`SPLIT_RESULT_BYTES_ATTRIBUTES`] or [`MERGED_RESULT_BYTES_ATTRIBUTES`].
    /// They follow [`Self::attributes`] in `dir()` and are not in the JSON encoding.
    const fn bytes_attributes(&self) -> &'static [&'static str] {
        match self.output {
            ResultOutput::Split { .. } => SPLIT_RESULT_BYTES_ATTRIBUTES,
            ResultOutput::Merged { .. } => MERGED_RESULT_BYTES_ATTRIBUTES,
        }
    }

    /// Whether the result has the attribute `name` in its capture mode.
    fn has(
        &self,
        name: &str,
    ) -> bool {
        self.attributes().contains(&name) || self.bytes_attributes().contains(&name)
    }

    /// The value of the attribute `name`, or `None` for a name that
    /// [`Self::attributes`] and [`Self::bytes_attributes`] lack: the constants
    /// decide which attributes a result has, for `get_attr` and for the JSON
    /// encoding alike. Reading `rc` or `signal` checks the result.
    fn attribute(
        &self,
        name: &str,
    ) -> Option<AttributeValue<'_>> {
        if !self.has(name) {
            return None;
        }
        match (name, &self.output, &self.bytes) {
            ("rc", ..) => {
                self.checked.store(true, Ordering::Relaxed);
                Some(AttributeValue::Int(self.rc))
            },
            ("signal", ..) => {
                self.checked.store(true, Ordering::Relaxed);
                Some(AttributeValue::Int(self.signal))
            },
            ("stdout", ResultOutput::Split { stdout, .. }, _) => Some(AttributeValue::Text(stdout)),
            ("stderr", ResultOutput::Split { stderr, .. }, _) => Some(AttributeValue::Text(stderr)),
            ("output", ResultOutput::Merged { output }, _) => Some(AttributeValue::Text(output)),
            ("stdout_bytes", _, ResultBytes::Split { stdout, .. }) => {
                Some(AttributeValue::Bytes(stdout))
            },
            ("stderr_bytes", _, ResultBytes::Split { stderr, .. }) => {
                Some(AttributeValue::Bytes(stderr))
            },
            ("output_bytes", _, ResultBytes::Merged { output }) => {
                Some(AttributeValue::Bytes(output))
            },
            ("cached", ..) => Some(AttributeValue::Bool(self.cached)),
            _ => None,
        }
    }

    /// Whether `other` has the same exit status, output and `cached`, whether or
    /// not either was checked. The text of the output decides; the raw bytes are
    /// not compared.
    fn same_values(
        &self,
        other: &Self,
    ) -> bool {
        self.rc == other.rc
            && self.signal == other.signal
            && self.output == other.output
            && self.cached == other.cached
    }
}

impl fmt::Display for RunResult {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        /// An optional integer as Starlark shows it.
        fn int(value: Option<i32>) -> String {
            value.map_or_else(|| "None".to_owned(), |value| value.to_string())
        }
        write!(
            f,
            "run_result(rc={}, signal={}, ",
            int(self.rc),
            int(self.signal)
        )?;
        match &self.output {
            ResultOutput::Split { stdout, stderr } => {
                write!(f, "stdout={stdout:?}, stderr={stderr:?}, ")?;
            },
            ResultOutput::Merged { output } => write!(f, "output={output:?}, ")?,
        }
        write!(f, "cached={})", if self.cached { "True" } else { "False" })
    }
}

impl<'v> AllocValue<'v> for RunResult {
    fn alloc_value(
        self,
        heap: Heap<'v>,
    ) -> Value<'v> {
        heap.alloc_simple(self)
    }
}

/// The value of one attribute of a `run()` result, which `get_attr` turns into a
/// Starlark value and the JSON encoding writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttributeValue<'a> {
    /// An integer or `None`, such as `rc` and `signal`.
    Int(Option<i32>),
    /// A string, such as `stdout`.
    Text(&'a str),
    /// Bytes, such as `stdout_bytes`.
    Bytes(&'a [u8]),
    /// A boolean, such as `cached`.
    Bool(bool),
}

/// The JSON encoding of `json.encode` and `fs.write_json`: an object of the
/// attributes of [`RunResult::attributes`], in their order, `rc`, `signal`,
/// `stdout` and `stderr` or `output`, and `cached`, with the same values, as the
/// struct that `run()` returned before encoded. Encoding the value checks it,
/// because its exit status then leaves the program on purpose ("Exit codes and
/// failure"). A listed name without a value is an error, never a panic.
impl serde::Serialize for RunResult {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeMap as _};

        self.checked.store(true, Ordering::Relaxed);
        let mut map = serializer.serialize_map(Some(self.attributes().len()))?;
        for &name in self.attributes() {
            match self.attribute(name) {
                Some(AttributeValue::Int(value)) => map.serialize_entry(name, &value)?,
                Some(AttributeValue::Text(value)) => map.serialize_entry(name, value)?,
                Some(AttributeValue::Bool(value)) => map.serialize_entry(name, &value)?,
                Some(AttributeValue::Bytes(_)) | None => {
                    return Err(S::Error::custom(format!(
                        "the run() result has no value for its attribute {name}"
                    )));
                },
            }
        }
        map.end()
    }
}

/// A `run()` result exists only while its task runs and is never stored as a
/// frozen value, so this storage, which is not JSON, refuses it.
impl StarlarkSerialize for RunResult {
    fn starlark_serialize(
        &self,
        _ctx: &mut dyn StarlarkSerializeContext,
    ) -> starlark::Result<()> {
        Err(starlark::Error::new_other(RunError::NotStored))
    }
}

/// A `run()` result is never stored, so it is never read back from storage either.
impl StarlarkDeserialize for RunResult {
    fn starlark_deserialize(
        _ctx: &mut dyn StarlarkDeserializeContext<'_>
    ) -> starlark::Result<Self> {
        Err(starlark::Error::new_other(RunError::NotStored))
    }
}

#[starlark_value(type = "run_result")]
impl<'v> StarlarkValue<'v> for RunResult {
    fn get_attr(
        &self,
        attribute: &str,
        heap: Heap<'v>,
    ) -> Option<Value<'v>> {
        self.attribute(attribute).map(|value| {
            match value {
                AttributeValue::Int(value) => {
                    value.map_or_else(Value::new_none, |value| heap.alloc(value))
                },
                AttributeValue::Text(value) => heap.alloc(value),
                AttributeValue::Bytes(value) => heap.alloc(value),
                AttributeValue::Bool(value) => Value::new_bool(value),
            }
        })
    }

    fn has_attr(
        &self,
        attribute: &str,
        _heap: Heap<'v>,
    ) -> bool {
        self.has(attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        self.attributes()
            .iter()
            .chain(self.bytes_attributes())
            .map(|&name| name.to_owned())
            .collect()
    }

    fn equals(
        &self,
        other: Value<'v>,
    ) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<Self>()
            .is_some_and(|other| self.same_values(other)))
    }
}

/// The `env` functions, which read the caller environment and dotenv files and
/// change the task environment.
#[starlark_module]
fn env_functions(builder: &mut GlobalsBuilder) {
    /// Read the variable `name` from the caller environment, or `default` when it
    /// is unset, without changing the task environment.
    fn caller<'v>(
        #[starlark(require = pos)] name: &str,
        default: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let value = with_task(eval, "env.caller()", |state| {
            Ok(state.caller.get(name).cloned())
        })?;
        Ok(value.map_or_else(
            || default.unwrap_or_else(Value::new_none),
            |value| eval.heap().alloc(value),
        ))
    }

    /// Copy the named variables from the caller environment into the task
    /// environment, skipping the unset ones.
    fn inherit(
        #[starlark(args)] names: UnpackTuple<&str>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<NoneType> {
        with_task(eval, "env.inherit()", |state| {
            cells::update(&state.env, |env| {
                for name in names.items {
                    if let Some(value) = state.caller.get(name) {
                        env.insert(name.to_owned(), value.clone());
                    }
                }
            });
            Ok(NoneType)
        })
    }

    /// Read the dotenv file at `path`, fill in `defaults` for the variables it does
    /// not set, add the result to the task environment, and return it. The file is
    /// recorded as a dependency of the task; with `required = False`, a missing
    /// file means only the defaults apply.
    fn load_file<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        #[starlark(default = UnpackDictEntries::default())] defaults: UnpackDictEntries<&str, &str>,
        #[starlark(default = true)] required: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let call = "env.load_file()";
        let path = path_value(call, "path", path)?;
        let vars = with_task(eval, call, |state| {
            let mut vars = BTreeMap::new();
            for (name, value) in defaults.entries {
                check_variable(call, name, value)?;
                vars.insert(name.to_owned(), value.to_owned());
            }
            let file = cells::update(&state.accesses, |accesses| {
                cells::update(&state.changes, |changes| {
                    cells::update(&state.outcomes, |outcomes| {
                        let mut files = Files::new(&state.task.dir, accesses, changes)
                            .noting(outcomes.as_mut())
                            .owning(state.owned);
                        if required {
                            require_dotenv(&mut files, call, path).map(Some)
                        } else {
                            read_dotenv(&mut files, call, path)
                        }
                    })
                })
            })?;
            vars.extend(file.unwrap_or_default());
            cells::update(&state.env, |env| env.extend(vars.clone()));
            Ok(vars)
        })?;
        Ok(eval.heap().alloc(vars))
    }

    /// Read the dotenv file at `path` into a dict, without changing the task
    /// environment.
    fn read<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let path = path_value("env.read()", "path", path)?;
        let vars = with_files(eval, "env.read()", |files| {
            require_dotenv(files, "env.read()", path)
        })?;
        Ok(eval.heap().alloc(vars))
    }

    /// Set the variable `name` of the task environment to `value`.
    fn set(
        #[starlark(require = pos)] name: &str,
        #[starlark(require = pos)] value: &str,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<NoneType> {
        with_task(eval, "env.set()", |state| {
            check_variable("env.set()", name, value)?;
            cells::update(&state.env, |env| {
                env.insert(name.to_owned(), value.to_owned());
            });
            Ok(NoneType)
        })
    }

    /// Set every variable of the dict `values` in the task environment.
    fn update(
        #[starlark(require = pos)] values: UnpackDictEntries<&str, &str>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<NoneType> {
        with_task(eval, "env.update()", |state| {
            for (name, value) in &values.entries {
                check_variable("env.update()", name, value)?;
            }
            cells::update(&state.env, |env| {
                env.extend(
                    values
                        .entries
                        .iter()
                        .map(|&(name, value)| (name.to_owned(), value.to_owned())),
                );
            });
            Ok(NoneType)
        })
    }

    /// Remove the variable `name` from the task environment, if it is set.
    fn unset(
        #[starlark(require = pos)] name: &str,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<NoneType> {
        with_task(eval, "env.unset()", |state| {
            cells::update(&state.env, |env| {
                env.remove(name);
            });
            Ok(NoneType)
        })
    }

    /// Read the variable `name` from the task environment, or `default` when it
    /// is unset.
    fn get<'v>(
        #[starlark(require = pos)] name: &str,
        default: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let value = with_task(eval, "env.get()", |state| {
            Ok(cells::update(&state.env, |env| env.get(name).cloned()))
        })?;
        Ok(value.map_or_else(
            || default.unwrap_or_else(Value::new_none),
            |value| eval.heap().alloc(value),
        ))
    }

    /// The task environment as a new dict.
    fn dict<'v>(eval: &mut Evaluator<'v, '_, '_>) -> starlark::Result<Value<'v>> {
        let env = with_task(eval, "env.dict()", |state| Ok(cells::cloned(&state.env)))?;
        Ok(eval.heap().alloc(env))
    }

    /// Empty the task environment.
    fn clear(eval: &mut Evaluator<'_, '_, '_>) -> starlark::Result<NoneType> {
        with_task(eval, "env.clear()", |state| {
            cells::update(&state.env, BTreeMap::clear);
            Ok(NoneType)
        })
    }
}

/// The `fs` functions, which read and write files and inspect the file system.
/// Paths are relative to the task directory, and every access is recorded.
#[starlark_module]
fn fs_functions(builder: &mut GlobalsBuilder) {
    /// The text of the file at `path`, with bytes that are not valid UTF-8
    /// replaced.
    fn read<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<String> {
        let path = path_value("fs.read()", "path", path)?;
        with_files(eval, "fs.read()", |files| {
            files.read_text(path).map_err(|error| {
                RunError::File {
                    call: "fs.read()",
                    error,
                }
            })
        })
    }

    /// Write `text` to the file at `path`, creating parent directories, unless the
    /// file already holds exactly `text`.
    fn write<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        #[starlark(require = pos)] text: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let path = path_value("fs.write()", "path", path)?;
        with_files(eval, "fs.write()", |files| {
            files
                .write_bytes(path, text.as_bytes())
                .map(|_| NoneType)
                .map_err(|error| {
                    RunError::File {
                        call: "fs.write()",
                        error,
                    }
                })
        })
    }

    /// The JSON value in the file at `path`, as a Starlark value.
    fn read_json<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let path = path_value("fs.read_json()", "path", path)?;
        let value = with_files(eval, "fs.read_json()", |files| {
            files.read_json(path).map_err(|error| {
                RunError::File {
                    call: "fs.read_json()",
                    error,
                }
            })
        })?;
        json_value(eval.heap(), &value).map_err(starlark::Error::new_other)
    }

    /// Write `value` to the file at `path` as stable JSON, with sorted keys,
    /// `indent` spaces per level, and a trailing newline, unless the file already
    /// holds exactly that text.
    fn write_json<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        #[starlark(require = pos)] value: Value<'v>,
        #[starlark(default = 2)] indent: i32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let path = path_value("fs.write_json()", "path", path)?;
        let indent = usize::try_from(indent)
            .map_err(|_| starlark::Error::new_other(RunError::Indent(indent)))?;
        let json = value
            .to_json_value()
            .map_err(|error| starlark::Error::new_other(RunError::NotJson(error.to_string())))?;
        with_files(eval, "fs.write_json()", |files| {
            files
                .write_json(path, &json, indent)
                .map(|_| NoneType)
                .map_err(|error| {
                    RunError::File {
                        call: "fs.write_json()",
                        error,
                    }
                })
        })
    }

    /// Whether `path` exists, following symbolic links.
    fn exists<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<bool> {
        let path = path_value("fs.exists()", "path", path)?;
        with_files(eval, "fs.exists()", |files| Ok(files.exists(path)))
    }

    /// Whether `path`, following symbolic links, is a regular file that may be
    /// executed.
    fn executable<'v>(
        #[starlark(require = pos)] path: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<bool> {
        let path = path_value("fs.executable()", "path", path)?;
        with_files(eval, "fs.executable()", |files| Ok(files.executable(path)))
    }

    /// The names of the entries of the directory at `path`, sorted.
    fn list<'v>(
        #[starlark(require = pos)] path: Option<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Vec<String>> {
        let path = path.map_or(Ok("."), |path| path_value("fs.list()", "path", path))?;
        with_files(eval, "fs.list()", |files| {
            files.list(path).map_err(|error| {
                RunError::File {
                    call: "fs.list()",
                    error,
                }
            })
        })
    }

    /// The paths that match the glob `pattern`, sorted.
    fn glob(
        #[starlark(require = pos)] pattern: &str,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<Vec<String>> {
        with_files(eval, "fs.glob()", |files| {
            files.glob(pattern).map_err(|error| {
                RunError::File {
                    call: "fs.glob()",
                    error,
                }
            })
        })
    }

    /// A `file` value for `path`, a string or a `file`, relative to the task
    /// directory. It records no access, and the path need not exist.
    fn file<'v>(
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let [path] = args.items.as_slice() else {
            return Err(starlark::Error::new_other(RunError::FileArguments(
                args.items.len(),
            )));
        };
        let path = path_value("fs.file()", "path", *path)?;
        Ok(eval.heap().alloc(FileValue {
            path: path.to_owned(),
        }))
    }
}

/// The Starlark value of the JSON `value`: `None`, a bool, an int for integers
/// that fit in 64 bits, a float for other numbers, a string, a list, or a dict.
fn json_value<'v>(
    heap: Heap<'v>,
    value: &serde_json::Value,
) -> Result<Value<'v>, RunError> {
    Ok(match value {
        serde_json::Value::Null => Value::new_none(),
        serde_json::Value::Bool(value) => Value::new_bool(*value),
        serde_json::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                heap.alloc(int)
            } else if let Some(int) = number.as_u64() {
                heap.alloc(int)
            } else if let Some(float) = number.as_f64().filter(|float| float.is_finite()) {
                heap.alloc(float)
            } else {
                return Err(RunError::NumberRange(number.to_string()));
            }
        },
        serde_json::Value::String(text) => heap.alloc(text.as_str()),
        serde_json::Value::Array(items) => {
            let items = items
                .iter()
                .map(|item| json_value(heap, item))
                .collect::<Result<Vec<_>, _>>()?;
            heap.alloc(items)
        },
        serde_json::Value::Object(members) => {
            // Each key is hashed with `get_hashed`, whose error is returned, where
            // `AllocDict` "panics if a key is not hashable" (its documentation).
            let mut map = SmallMap::new();
            for (key, member) in members {
                let hashed = heap
                    .alloc(key.as_str())
                    .get_hashed()
                    .map_err(|_not_hashed| RunError::JsonKey(key.clone()))?;
                map.insert_hashed(hashed, json_value(heap, member)?);
            }
            heap.alloc(Dict::new(map))
        },
    })
}

/// The globals of task programs and modules.
fn globals() -> Globals {
    GlobalsBuilder::extended_by(&[LibraryExtension::Json])
        .with(kizz_globals)
        .with_namespace("env", env_functions)
        .with_namespace("fs", fs_functions)
        .build()
}

/// The name of the value that describes the running task, which every task
/// program's module holds besides the globals.
pub const TASK_VALUE: &str = "task";

/// The members of [`TASK_VALUE`], in the order the value holds them, under which
/// the runtime sets the values that describe the running task.
pub const TASK_MEMBERS: [&str; 8] = [
    "dir", "file", "line", "name", "heading", "tags", "selected", "args",
];

/// The attributes of a `run()` result with `capture = "split"`, in the order the
/// struct that `run()` returned before had them.
pub const SPLIT_RESULT_ATTRIBUTES: &[&str] = &["rc", "signal", "stdout", "stderr", "cached"];

/// The attributes of a `run()` result with `capture = "merged"`, in the order the
/// struct that `run()` returned before had them.
pub const MERGED_RESULT_ATTRIBUTES: &[&str] = &["rc", "signal", "output", "cached"];

/// The attributes of a `run()` result with `capture = "split"` that hold the raw
/// captured bytes; they follow [`SPLIT_RESULT_ATTRIBUTES`] in `dir()` and are not
/// in the JSON encoding.
pub const SPLIT_RESULT_BYTES_ATTRIBUTES: &[&str] = &["stdout_bytes", "stderr_bytes"];

/// The attributes of a `run()` result with `capture = "merged"` that hold the raw
/// captured bytes; they follow [`MERGED_RESULT_ATTRIBUTES`] in `dir()` and are not
/// in the JSON encoding.
pub const MERGED_RESULT_BYTES_ATTRIBUTES: &[&str] = &["output_bytes"];

/// What a name that task programs use is, which decides how documentation writes
/// it: a function with `()`, such as `run()`, and a module or a value without, such
/// as `env` or `task.args`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameKind {
    /// A function, such as `run` or `env.inherit`.
    Function,
    /// A module of members, such as `env` or `task`.
    Module,
    /// A value, such as `task.args`.
    Value,
}

/// A name that task programs use beyond Starlark's standard globals.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgramName {
    /// The name, after its module and a `.` for a member, such as `run`, `env` or
    /// `env.inherit`.
    pub name: String,
    /// What the name is.
    pub kind: NameKind,
}

impl ProgramName {
    /// The name as documentation writes it: `run()` or `env.inherit()` for a
    /// function, and `env` or `task.args` for a module or a value.
    #[must_use]
    pub fn written(&self) -> String {
        match self.kind {
            NameKind::Function => format!("{}()", self.name),
            NameKind::Module | NameKind::Value => self.name.clone(),
        }
    }
}

/// Everything that task programs use beyond Starlark's standard globals, read from
/// the runtime itself, so that the documentation can be checked against it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProgramNames {
    /// The globals that kizz adds to Starlark's standard ones, [`TASK_VALUE`]
    /// included, sorted.
    pub globals: Vec<ProgramName>,
    /// The members of the modules among the globals, `task`'s included, sorted.
    pub members: Vec<ProgramName>,
    /// The parameters of `run()`, in the order of its signature, the positional
    /// arguments first.
    pub run_parameters: Vec<String>,
    /// The attributes of a `run()` result in either capture mode, each once.
    pub result_attributes: Vec<String>,
    /// The parameters of `fetch()`, in the order of its signature.
    pub fetch_parameters: Vec<String>,
    /// The attributes of a `fetch()` result, [`FETCH_RESULT_ATTRIBUTES`].
    pub fetch_result_attributes: Vec<String>,
}

/// What `item`, the documentation of a global or a member, says the name is.
const fn name_kind(item: &DocItem) -> NameKind {
    match item {
        DocItem::Module(_) => NameKind::Module,
        DocItem::Member(DocMember::Function(_)) => NameKind::Function,
        DocItem::Type(_) | DocItem::Member(DocMember::Property(_)) => NameKind::Value,
    }
}

/// The names of the parameters of `function`, in the order of its signature.
fn parameter_names(function: &DocFunction) -> Vec<String> {
    let params = &function.params;
    params
        .pos_only
        .iter()
        .chain(&params.pos_or_named)
        .chain(&params.args)
        .chain(&params.named_only)
        .chain(&params.kwargs)
        .map(|param| param.name.clone())
        .collect()
}

/// Everything that task programs use beyond Starlark's standard globals: the
/// globals of task programs that the standard ones lack, with the members of each
/// module, `run()`'s and `fetch()`'s parameters from their signatures, `task` with
/// [`TASK_MEMBERS`], the attributes of a `run()` result from
/// [`SPLIT_RESULT_ATTRIBUTES`] and [`MERGED_RESULT_ATTRIBUTES`], and those of a
/// `fetch()` result from [`FETCH_RESULT_ATTRIBUTES`].
#[must_use]
pub fn program_names() -> ProgramNames {
    let standard = GlobalsBuilder::standard().build();
    let standard: Vec<&str> = standard.iter().map(|(name, _value)| name).collect();
    let mut names = ProgramNames::default();
    for (name, item) in globals().documentation().members {
        if standard.contains(&name.as_str()) {
            continue;
        }
        if let DocItem::Module(module) = &item {
            for (member, member_item) in &module.members {
                names.members.push(ProgramName {
                    name: format!("{name}.{member}"),
                    kind: name_kind(member_item),
                });
            }
        }
        if let DocItem::Member(DocMember::Function(function)) = &item {
            match name.as_str() {
                "run" => names.run_parameters = parameter_names(function),
                "fetch" => names.fetch_parameters = parameter_names(function),
                _ => {},
            }
        }
        names.globals.push(ProgramName {
            kind: name_kind(&item),
            name,
        });
    }
    names.globals.push(ProgramName {
        name: TASK_VALUE.to_owned(),
        kind: NameKind::Module,
    });
    names.members.extend(TASK_MEMBERS.iter().map(|member| {
        ProgramName {
            name: format!("{TASK_VALUE}.{member}"),
            kind: NameKind::Value,
        }
    }));
    names.globals.sort();
    names.members.sort();
    for attribute in SPLIT_RESULT_ATTRIBUTES
        .iter()
        .chain(MERGED_RESULT_ATTRIBUTES)
        .chain(SPLIT_RESULT_BYTES_ATTRIBUTES)
        .chain(MERGED_RESULT_BYTES_ATTRIBUTES)
    {
        if !names
            .result_attributes
            .iter()
            .any(|known| known == attribute)
        {
            names.result_attributes.push((*attribute).to_owned());
        }
    }
    names.fetch_result_attributes = FETCH_RESULT_ATTRIBUTES
        .iter()
        .map(|&attribute| attribute.to_owned())
        .collect();
    names
}

/// Set [`TASK_VALUE`] in `module` to the values that describe `task`, under the
/// names of [`TASK_MEMBERS`]: `task.name` is the name that its `name=` option
/// gives, or `None`, `task.heading` its heading, or `None`, and `task.args` its
/// arguments.
fn set_task_value(
    module: &Module<'_>,
    task: &TaskInfo,
) {
    let heap = module.heap();
    let optional = |text: Option<&str>| text.map_or_else(Value::new_none, |text| heap.alloc(text));
    let values = [
        heap.alloc(task.dir.to_string()),
        heap.alloc(task.file.to_string()),
        heap.alloc(task.line),
        heap.alloc(task.name.as_str()),
        optional(task.heading.as_deref()),
        heap.alloc(task.targets.clone()),
        heap.alloc(task.selected.clone()),
        heap.alloc(task.args.clone()),
    ];
    let value = heap.alloc(AllocStruct(TASK_MEMBERS.into_iter().zip(values)));
    module.set(TASK_VALUE, value);
}

/// The directory that holds `path`, or `path` itself for the root.
fn parent_dir(path: &AbsolutePath) -> AbsolutePath {
    path.as_path()
        .parent()
        .and_then(|parent| AbsolutePath::new(parent).ok())
        .unwrap_or_else(|| path.clone())
}

/// What remote `load()`s need: the fetch cache of the build, through which remote
/// modules are fetched and stored, and the caller environment, the only place that
/// the `${VAR}` of a `load` URL's fragment takes its value from.
#[derive(Clone, Copy)]
pub struct RemoteLoads<'a> {
    /// The fetch cache of the build.
    pub fetch: &'a FetchCache<'a>,
    /// The caller environment.
    pub caller: &'a BTreeMap<String, String>,
}

impl fmt::Debug for RemoteLoads<'_> {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("RemoteLoads")
            .field("fetch", self.fetch)
            .finish_non_exhaustive()
    }
}

/// The identity of a loaded module: the absolute path of a local module, or the
/// canonical URL of a remote one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ModuleId {
    /// A local module.
    Local(AbsolutePath),
    /// A remote module, by its canonical URL.
    Remote(String),
}

/// A module whose loading finished: its identity, the revision of a remote module,
/// and its source, which the program hash covers.
struct LoadedSource {
    /// The module.
    id: ModuleId,
    /// The revision of a remote module, when upstream gives one.
    revision: Option<String>,
    /// The module's source.
    source: String,
}

/// A remote module being loaded, against which its own `load` statements resolve.
struct RemoteModule {
    /// The module's source URL.
    source: Source,
    /// The options it was fetched with, which a module that it loads by a relative
    /// path inherits.
    options: FetchOptions,
    /// The commit it was read at, for a `github` or `git+` module, at which a
    /// module that it loads by a relative path is read too, with the time of the
    /// check of a `ref` that gave that commit: the module's own check, or, for a
    /// module read at its parent's commit, the time its parent passed on.
    at_commit: Option<AtCommit>,
}

/// The file whose `load` statements are being resolved.
#[derive(Clone, Copy)]
enum LoadingFrom<'p> {
    /// The task block or a local module, whose relative paths resolve against
    /// this directory.
    Local(&'p AbsolutePath),
    /// A remote module.
    Remote(&'p RemoteModule),
}

/// The name that the Starlark parser, and so every error and traceback, gives the
/// remote module with the canonical URL `url` at `revision`: the URL, which holds
/// no fragment and no password, and the revision when upstream gives one.
fn remote_name(
    url: &str,
    revision: Option<&str>,
) -> String {
    match revision {
        Some(revision) => format!("{url} (revision {revision})"),
        None => url.to_owned(),
    }
}

/// The built-in default of the fragment option `option`, `ttl` or `on_failure`,
/// as a fragment writes it.
fn built_in_default(option: &str) -> &'static str {
    if option == "ttl" { "0" } else { "fail" }
}

/// The failure of the `load` statement at `site`, a file and its line, with
/// `message`.
fn load_failure(
    site: &str,
    message: impl fmt::Display,
) -> TaskFailure {
    TaskFailure::program(format!("{site}: load: {message}"))
}

/// The options with which the `load` statement at `site` fetches `source`, which
/// it names as `id`, from a remote module `parent` or from a local file.
///
/// A module loaded by a relative path from a remote module takes that module's
/// options and is read at its commit. Such a target never has a fragment of its
/// own: [`Source::resolve_module`] percent-encodes a `#` in a relative path, so the
/// `#` is part of the file name, as in a local module's path, and nothing of the
/// path is read as options. Only a full URL has a fragment of its own, which is
/// read against the caller environment; each option that falls back to its
/// built-in default because a variable is unset or empty becomes a notice of the
/// build.
///
/// # Errors
///
/// A [`TaskFailure`] for a fragment that kizz cannot read, or notices that stay
/// locked.
fn remote_options(
    remote: RemoteLoads<'_>,
    source: &Source,
    id: &str,
    parent: Option<&RemoteModule>,
    site: &str,
) -> Result<FetchOptions, TaskFailure> {
    if let Some(parent) = parent.filter(|_| !is_remote(id)) {
        return Ok(FetchOptions {
            at_commit: parent.at_commit.clone(),
            ..parent.options.clone()
        });
    }
    let url = source.display();
    let fragment = parse_fragment(source.fragment(), remote.caller)
        .map_err(|error| load_failure(site, format_args!("`{url}`: {error}")))?;
    for (option, variable) in fragment.fallbacks() {
        remote
            .fetch
            .notify(LoadNotice::UnsetVariable {
                site: site.to_owned(),
                url: url.to_owned(),
                option,
                variable: variable.to_owned(),
                default: built_in_default(option),
            })
            .map_err(TaskFailure::program)?;
    }
    Ok(FetchOptions {
        ttl: fragment.ttl.value,
        on_failure: fragment.on_failure.value,
        ..FetchOptions::default()
    })
}

/// Fetch the remote module `source` with `options` through the fetch cache, for
/// the `load` statement at `site`, and read its source from the content store.
///
/// When the content that the store holds for the module's URL differs from what it
/// held before this use, because a check found new content or a read at a commit
/// moved the module's record to a newer commit, the build gets a notice that names
/// the module and both revisions. A use that changes nothing gets none.
///
/// # Errors
///
/// A [`TaskFailure`] when the fetch fails, when the build is offline and the
/// store holds no copy, when the content cannot be read or is not UTF-8 text, or
/// when the notices stay locked.
fn fetch_module(
    remote: RemoteLoads<'_>,
    source: &Source,
    options: &FetchOptions,
    site: &str,
) -> Result<(Fetched, String), TaskFailure> {
    let url = source.display();
    let fetched = match remote.fetch.update(source, options) {
        Ok(UpdateOutcome::Current(fetched)) => *fetched,
        Ok(UpdateOutcome::NotStoredOffline) => {
            return Err(load_failure(
                site,
                format_args!(
                    "the module `{url}` was never fetched on this machine, and the build is \
                     offline, so it cannot be loaded"
                ),
            ));
        },
        Err(error) => {
            return Err(load_failure(
                site,
                format_args!("cannot fetch the module `{url}`: {error}"),
            ));
        },
    };
    let SourceContent::File { file } = &fetched.record.content else {
        return Err(load_failure(
            site,
            format_args!("`{url}` names a tree, but a module is one file: remove the trailing `/`"),
        ));
    };
    let bytes = remote.fetch.read_file(file).map_err(|error| {
        load_failure(
            site,
            format_args!("cannot read the module `{url}`: {error}"),
        )
    })?;
    let text = String::from_utf8(bytes).map_err(|_| {
        load_failure(
            site,
            format_args!("the module `{url}` is not UTF-8 text, so it is not a Starlark module"),
        )
    })?;
    if fetched
        .previous_content
        .as_ref()
        .is_some_and(|previous| *previous != fetched.record.content)
    {
        remote
            .fetch
            .notify(LoadNotice::ModuleChanged {
                url: source.canonical().to_owned(),
                old_revision: fetched.previous_revision.clone(),
                new_revision: fetched.record.revision.clone(),
            })
            .map_err(TaskFailure::program)?;
    }
    Ok((fetched, text))
}

/// Loads the modules of one task program, depth first.
struct ModuleLoader<'a> {
    /// The task whose program is loaded.
    task: &'a TaskInfo,
    /// The globals.
    globals: &'a Globals,
    /// Where module `print` output goes.
    printer: &'a TaskPrinter<'a>,
    /// The fetch cache and the caller environment of remote modules, or `None`
    /// when the program is loaded outside a build, where a remote module fails.
    remote: Option<RemoteLoads<'a>>,
    /// Every module read, and every module path found missing.
    accesses: Accesses,
    /// Every file the modules' top-level code changed.
    changes: FileChanges,
    /// How each module read and each file access of the modules' top-level code
    /// ended, when the run notes it, and otherwise `None`.
    outcomes: Option<AccessOutcomes>,
    /// The modules loaded so far, by absolute path or canonical URL.
    loaded: HashMap<ModuleId, FrozenModule>,
    /// The modules being loaded, outermost first, to find load cycles.
    loading: Vec<ModuleId>,
    /// Each loaded module, in the order loading finished.
    sources: Vec<LoadedSource>,
    /// The fetches of the program's loading, remote modules and the `fetch()` calls
    /// of the modules' top-level code, in the order they were made.
    fetches: Vec<FetchExplanation>,
    /// How long each fetch of `fetches` took, in nanoseconds, in the same order.
    fetch_nanos: Vec<u64>,
    /// The preload file of the directory where kizz runs, which kizz owns and the
    /// modules' top-level code may not write, when the build named it.
    owned: Option<&'a AbsolutePath>,
}

impl ModuleLoader<'_> {
    /// Load every module that `ast`, in the file `from`, loads; relative paths
    /// resolve as `loading_from` says.
    fn load_imports(
        &mut self,
        ast: &AstModule,
        loading_from: LoadingFrom<'_>,
        from: &str,
    ) -> Result<ModuleMap, TaskFailure> {
        let loads: Vec<(String, usize)> = ast
            .loads()
            .iter()
            .map(|load| {
                (
                    load.module_id.to_owned(),
                    load.span.resolve_span().begin.line.saturating_add(1),
                )
            })
            .collect();
        let mut imports = ModuleMap::default();
        for (id, line) in loads {
            let site = format!("{from}:{line}");
            let module = match loading_from {
                LoadingFrom::Local(dir) if !is_remote(&id) => {
                    self.load_module(&dir.join(&id), &id, from)?
                },
                LoadingFrom::Local(_) => self.load_remote(Source::parse(&id), &id, None, &site)?,
                LoadingFrom::Remote(parent) => {
                    self.load_remote(parent.source.resolve_module(&id), &id, Some(parent), &site)?
                },
            };
            imports.modules.insert(id, module);
        }
        Ok(imports)
    }

    /// Load the local module at `path`, which the file `from` loads as `id`.
    fn load_module(
        &mut self,
        path: &AbsolutePath,
        id: &str,
        from: &str,
    ) -> Result<FrozenModule, TaskFailure> {
        let key = ModuleId::Local(path.clone());
        if let Some(module) = self.loaded.get(&key) {
            return Ok(module.clone());
        }
        if self.loading.contains(&key) {
            return Err(TaskFailure::program(format!(
                "{from}: load(\"{id}\"): the module {path} loads itself, directly or indirectly"
            )));
        }
        let source = match fs::read_to_string(path) {
            Ok(source) => {
                self.record(path, AccessKind::Read, None);
                source
            },
            Err(error) => {
                let kind = if error.kind() == ErrorKind::NotFound {
                    AccessKind::Probe
                } else {
                    AccessKind::Read
                };
                self.record(path, kind, Some(&error));
                return Err(TaskFailure::program(format!(
                    "{from}: load(\"{id}\"): cannot read {path}: {error}"
                )));
            },
        };
        let name = path.to_string();
        let ast = AstModule::parse(&name, source.clone(), &Dialect::Extended)
            .map_err(TaskFailure::program)?;
        self.loading.push(key.clone());
        let imports = self.load_imports(&ast, LoadingFrom::Local(&parent_dir(path)), &name);
        self.loading.pop();
        let module = self.evaluate(ast, &name, &imports?)?;
        self.sources.push(LoadedSource {
            id: key.clone(),
            revision: None,
            source,
        });
        self.loaded.insert(key, module.clone());
        Ok(module)
    }

    /// Load the remote module that the `load` statement at `site` names as `id`:
    /// `parsed` is its source URL, or why it is not one, and `parent` is the remote
    /// module that holds the statement, if one does.
    ///
    /// A full URL's fragment is read against the caller environment; a module that a
    /// remote module loads by a relative path takes its options and is read at its
    /// commit, and has no fragment of its own (see [`remote_options`]). The module is
    /// fetched through the fetch cache of the build, which checks it at most once per
    /// build, and its source is read from the content store.
    ///
    /// Within one task program a module is fetched once: a later load of the same
    /// canonical URL, in the block or in a module, gets the module that the first
    /// load gave, whatever its fragment, so the first load's options decide. Its
    /// fragment is still read, so a fragment that kizz cannot read fails the task.
    fn load_remote(
        &mut self,
        parsed: Result<Source, SourceError>,
        id: &str,
        parent: Option<&RemoteModule>,
        site: &str,
    ) -> Result<FrozenModule, TaskFailure> {
        let failure = |message: String| load_failure(site, message);
        let source = parsed.map_err(|error| failure(error.to_string()))?;
        let url = source.display().to_owned();
        let Some(remote) = self.remote else {
            return Err(failure(format!(
                "`{url}` is a remote module, and remote modules load only in a build, through \
                 its fetch cache"
            )));
        };
        if source.kind() == SourceKind::Tree {
            return Err(failure(format!(
                "`{url}` names a tree, but a module is one file: remove the trailing `/`"
            )));
        }
        let options = remote_options(remote, &source, id, parent, site)?;
        let canonical = source.canonical().to_owned();
        let key = ModuleId::Remote(canonical.clone());
        if let Some(module) = self.loaded.get(&key) {
            return Ok(module.clone());
        }
        if self.loading.contains(&key) {
            return Err(failure(format!(
                "the module `{canonical}` loads itself, directly or indirectly"
            )));
        }
        let started = Instant::now();
        let (fetched, text) = fetch_module(remote, &source, &options, site)?;
        self.fetches.push(fetched.explanation(
            &canonical,
            FetchKind::Module,
            FileCounts::default(),
        ));
        self.fetch_nanos
            .push(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        let revision = fetched.record.revision.clone();
        let module = RemoteModule {
            at_commit: fetched
                .record
                .validator
                .get(ValidatorKind::Commit)
                .map(|commit| {
                    AtCommit {
                        commit: commit.to_owned(),
                        checked_at_nanos: options
                            .at_commit
                            .as_ref()
                            .map_or(fetched.record.checked_at_nanos, |at| at.checked_at_nanos),
                    }
                }),
            source,
            options,
        };
        let name = remote_name(&canonical, revision.as_deref());
        let ast = AstModule::parse(&name, text.clone(), &Dialect::Extended)
            .map_err(TaskFailure::program)?;
        self.loading.push(key.clone());
        let imports = self.load_imports(&ast, LoadingFrom::Remote(&module), &name);
        self.loading.pop();
        let frozen = self.evaluate(ast, &name, &imports?)?;
        self.sources.push(LoadedSource {
            id: key.clone(),
            revision,
            source: text,
        });
        self.loaded.insert(key, frozen.clone());
        Ok(frozen)
    }

    /// Evaluate and freeze the module `ast`, named `name`, with its `imports`.
    fn evaluate(
        &mut self,
        ast: AstModule,
        name: &str,
        imports: &ModuleMap,
    ) -> Result<FrozenModule, TaskFailure> {
        evaluate_module(
            ast,
            name,
            imports,
            self.task,
            self.globals,
            self.printer,
            &mut self.accesses,
            &mut self.changes,
            self.outcomes.as_mut(),
            self.remote.map(|remote| remote.fetch),
            &mut self.fetches,
            &mut self.fetch_nanos,
            self.owned,
        )
    }

    /// Record that loading touched the module at `path` in the way `kind` names,
    /// and note that the read failed with `error`, or succeeded when it is `None`,
    /// when the run notes outcomes.
    fn record(
        &mut self,
        path: &AbsolutePath,
        kind: AccessKind,
        error: Option<&io::Error>,
    ) {
        if let Some(outcomes) = &mut self.outcomes {
            outcomes.note(path.clone(), kind, error);
        }
        self.accesses.record(path.clone(), kind);
    }
}

/// Evaluate and freeze one module, named `name` in messages, outside any task,
/// recording the file accesses of its top-level code in `accesses`, the files it
/// changed in `changes`, and, when `outcomes` is `Some`, how each access ended in
/// it; its `fetch()` calls reach upstream through `fetch`, the build's fetch cache,
/// and it may not write `owned`, the file that kizz owns, when it is `Some`.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate part of the loading context"
)]
fn evaluate_module(
    ast: AstModule,
    name: &str,
    imports: &ModuleMap,
    task: &TaskInfo,
    globals: &Globals,
    printer: &TaskPrinter<'_>,
    accesses: &mut Accesses,
    changes: &mut FileChanges,
    outcomes: Option<&mut AccessOutcomes>,
    fetch: Option<&FetchCache<'_>>,
    fetches: &mut Vec<FetchExplanation>,
    fetch_nanos: &mut Vec<u64>,
    owned: Option<&AbsolutePath>,
) -> Result<FrozenModule, TaskFailure> {
    let marker = LoadingModule {
        module: name.to_owned(),
        dir: task.dir.clone(),
        printer,
        accesses: Cell::new(Accesses::new()),
        changes: Cell::new(FileChanges::new()),
        outcomes: Cell::new(outcomes.is_some().then(AccessOutcomes::new)),
        fetch,
        fetches: Cell::new(Vec::new()),
        fetch_nanos: Cell::new(Vec::new()),
        owned,
    };
    let result = Module::with_temp_heap(|module| {
        set_task_value(&module, task);
        {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(imports);
            eval.set_print_handler(printer);
            eval.extra = Some(&marker);
            eval.eval_module(ast, globals)
                .map_err(TaskFailure::program)?;
        }
        module.freeze().map_err(|error| {
            TaskFailure::program(format!(
                "cannot freeze the module {name}: {}",
                error.err_msg
            ))
        })
    });
    accesses.merge(marker.accesses.into_inner());
    changes.merge(marker.changes.into_inner());
    fetches.append(&mut marker.fetches.into_inner());
    fetch_nanos.append(&mut marker.fetch_nanos.into_inner());
    if let (Some(outcomes), Some(noted)) = (outcomes, marker.outcomes.into_inner()) {
        outcomes.merge(noted);
    }
    result
}

/// Hash one length-prefixed field.
fn hash_field(
    hasher: &mut blake3::Hasher,
    bytes: &[u8],
) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

/// The parts of a task program and the hash of each, so explanations can say
/// whether the block or a named loaded module changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProgramParts {
    /// The BLAKE3 hash of the block's source.
    pub block: [u8; 32],
    /// Every module the block loads, directly or indirectly, by its absolute path
    /// or its canonical URL, with the BLAKE3 hash of its source and, for a remote
    /// module, its revision, sorted by module.
    pub modules: Vec<ModuleHash>,
}

/// The hash of the program whose block has the source `block` and whose modules,
/// in the order their loading finished, are `sources`, and its parts.
///
/// The hash covers the block's source, then each module's identity, its absolute
/// path or its canonical URL, and its source. A remote module's fragment is in
/// neither, so a fragment changed through a variable changes no hash.
fn program_hash(
    block: &str,
    sources: &[LoadedSource],
) -> (ProgramHash, ProgramParts) {
    let mut hasher = blake3::Hasher::new_derive_key(PROGRAM_HASH_CONTEXT);
    hash_field(&mut hasher, block.as_bytes());
    for loaded in sources {
        let identity = match &loaded.id {
            ModuleId::Local(path) => path.as_path().as_os_str().as_encoded_bytes(),
            ModuleId::Remote(url) => url.as_bytes(),
        };
        hash_field(&mut hasher, identity);
        hash_field(&mut hasher, loaded.source.as_bytes());
    }
    let mut modules: Vec<ModuleHash> = sources
        .iter()
        .map(|loaded| {
            ModuleHash {
                module: match &loaded.id {
                    ModuleId::Local(path) => ModuleName::local(path.as_path()),
                    ModuleId::Remote(url) => ModuleName::remote(url.as_str()),
                },
                hash: ContentHash(*blake3::hash(loaded.source.as_bytes()).as_bytes()),
                revision: loaded.revision.clone(),
            }
        })
        .collect();
    modules.sort();
    (ProgramHash(*hasher.finalize().as_bytes()), ProgramParts {
        block: *blake3::hash(block.as_bytes()).as_bytes(),
        modules,
    })
}

/// The result of [`TaskProgram::load`] and [`TaskProgram::load_noting`].
#[derive(Debug)]
pub struct ProgramLoad {
    /// Every module the task read and every module path it found missing, with the
    /// file accesses of the modules' top-level code.
    pub accesses: Accesses,
    /// Every file the modules' top-level code changed through `fs.write` and
    /// `fs.write_json`, in the order it first changed each.
    pub changes: FileChanges,
    /// How each of those accesses ended, when the load noted it, and otherwise
    /// `None`.
    pub outcomes: Option<AccessOutcomes>,
    /// The fetches of the load: each remote module, and each `fetch()` of the
    /// modules' top-level code, in the order they were made.
    pub fetches: Vec<FetchExplanation>,
    /// How long each fetch of `fetches` took, in nanoseconds, in the same order.
    pub fetch_nanos: Vec<u64>,
    /// The loaded program, or why it could not be loaded.
    pub program: Result<TaskProgram, TaskFailure>,
}

/// A task program whose modules are loaded, ready to run.
pub struct TaskProgram {
    /// The task.
    task: TaskInfo,
    /// The parsed block.
    ast: AstModule,
    /// The modules the block loads.
    imports: ModuleMap,
    /// The hash of the block and every module it loads.
    hash: ProgramHash,
    /// The hashes of the block and of each module.
    parts: ProgramParts,
    /// Whether its run notes how each file access ended, as the load did.
    noting: bool,
    /// The preload file of the directory where kizz runs, which kizz owns and the
    /// program may not write, when the build named it.
    owned: Option<AbsolutePath>,
}

impl fmt::Debug for TaskProgram {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("TaskProgram")
            .field("task", &self.task)
            .field("hash", &self.hash)
            .field("parts", &self.parts)
            .finish_non_exhaustive()
    }
}

/// `source` after `lines` blank lines, so Starlark's line numbers are those of
/// the `kizz.md`.
///
/// The space is reserved first with `String::try_reserve_exact`, which returns an
/// error where `str::repeat` panics on a length that overflows, so the pushes that
/// follow fit.
///
/// # Errors
///
/// A [`TaskFailure::Program`] when the padded source cannot be allocated.
fn padded_source(
    lines: usize,
    source: &str,
) -> Result<String, TaskFailure> {
    let mut padded = String::new();
    padded
        .try_reserve_exact(lines.saturating_add(source.len()))
        .map_err(|error| {
            TaskFailure::program(format_args!(
                "cannot place the task's source after {lines} blank lines: {error}"
            ))
        })?;
    for _ in 0..lines {
        padded.push('\n');
    }
    padded.push_str(source);
    Ok(padded)
}

impl TaskProgram {
    /// Parse the task block and load every module it loads, directly or
    /// indirectly, outside a build: a remote module fails the task here, because
    /// only a build's fetch cache fetches remote modules.
    ///
    /// A `load` path is relative to the loading file, or absolute. Each module is
    /// evaluated once per task, outside the task, with `print` output going to
    /// `print`.
    #[must_use]
    pub fn load(
        task: TaskInfo,
        print: &dyn PrintSink,
    ) -> ProgramLoad {
        Self::load_noting(task, print, false, None)
    }

    /// Load the task program as [`TaskProgram::load`] does, with the remote modules
    /// that `remote` fetches, when it is given; when `noting` is set, also note how
    /// each module read and each file access ended, in [`ProgramLoad::outcomes`] and
    /// then in [`TaskRun::outcomes`] of its run, for the observation report of `kizz
    /// run --output`.
    ///
    /// A `load` target that starts with a scheme and `://` is a remote module: it is
    /// fetched through the build's fetch cache, by the options of its URL's fragment,
    /// whose `${VAR}` takes values from the caller environment of `remote`; a module
    /// that a remote module loads resolves against that module's location. Its
    /// identity is its canonical URL, and its source is part of the program hash
    /// with that URL. Any other target is a local path. Every remote module is
    /// fetched before any statement of the block runs.
    #[must_use]
    pub fn load_noting(
        task: TaskInfo,
        print: &dyn PrintSink,
        noting: bool,
        remote: Option<RemoteLoads<'_>>,
    ) -> ProgramLoad {
        Self::load_owning(task, print, noting, remote, None)
    }

    /// Load the task program as [`TaskProgram::load_noting`] does, in a build that
    /// kizz runs in the directory whose preload file is `owned`, when it is given:
    /// kizz owns that file, so the program, the top-level code of its modules
    /// included, may not write, create or remove it. Every `fs` function or
    /// `fetch()` that would fails the task at once with [`FileError::KizzOwned`],
    /// before anything is written ("Never a dependency" in the architecture).
    #[must_use]
    pub fn load_owning(
        task: TaskInfo,
        print: &dyn PrintSink,
        noting: bool,
        remote: Option<RemoteLoads<'_>>,
        owned: Option<AbsolutePath>,
    ) -> ProgramLoad {
        let globals = globals();
        let printer = TaskPrinter::new(&task, print);
        let mut loader = ModuleLoader {
            task: &task,
            globals: &globals,
            printer: &printer,
            remote,
            accesses: Accesses::new(),
            changes: FileChanges::new(),
            outcomes: noting.then(AccessOutcomes::new),
            loaded: HashMap::new(),
            loading: Vec::new(),
            sources: Vec::new(),
            fetches: Vec::new(),
            fetch_nanos: Vec::new(),
            owned: owned.as_ref(),
        };
        let file_name = task.relative_file.display().to_string();
        // Blank lines before the source make Starlark's line numbers those of the
        // `kizz.md`.
        let parsed = padded_source(task.line, &task.source)
            .and_then(|padded| {
                AstModule::parse(&file_name, padded, &Dialect::Extended)
                    .map_err(TaskFailure::program)
            })
            .and_then(|ast| {
                let imports =
                    loader.load_imports(&ast, LoadingFrom::Local(&task.dir), &file_name)?;
                Ok((ast, imports))
            });
        let ModuleLoader {
            accesses,
            changes,
            outcomes,
            sources,
            fetches,
            fetch_nanos,
            ..
        } = loader;
        let program = parsed.map(|(ast, imports)| {
            let (hash, parts) = program_hash(&task.source, &sources);
            Self {
                task,
                ast,
                imports,
                hash,
                parts,
                noting,
                owned,
            }
        });
        ProgramLoad {
            accesses,
            changes,
            outcomes,
            fetches,
            fetch_nanos,
            program,
        }
    }

    /// The hash of the block and every module it loads.
    #[must_use]
    pub const fn hash(&self) -> ProgramHash {
        self.hash
    }

    /// The hashes of the block and of each module it loads, so explanations can
    /// name the part that changed.
    #[must_use]
    pub const fn parts(&self) -> &ProgramParts {
        &self.parts
    }

    /// The task.
    #[must_use]
    pub const fn task(&self) -> &TaskInfo {
        &self.task
    }

    /// Evaluate the task block, handing each `run()` call to `executor` in program
    /// order, with `print` output going to `print`.
    ///
    /// The task environment starts empty. `caller` is the caller environment, the
    /// only one that `env.caller` and `env.inherit` read. The result holds every
    /// file access the program made while it ran, and every file it changed,
    /// whether or not it failed, and every step it left unchecked: when the
    /// program ends, whether it succeeded or failed, each step that exited with a
    /// non-zero code or was killed by a signal, whose `run()` had no `expect`, and
    /// whose result's `rc` and `signal` the program never read.
    ///
    /// The program runs outside a build, so its `fetch()` calls fail; a build runs
    /// it with [`TaskProgram::run_fetching`].
    #[must_use]
    pub fn run(
        self,
        caller: &BTreeMap<String, String>,
        executor: &dyn StepExecutor,
        print: &dyn PrintSink,
    ) -> TaskRun {
        self.run_fetching(caller, executor, print, None)
    }

    /// Run the task block as [`TaskProgram::run`] does, with its `fetch()` calls
    /// reaching upstream through `fetch`, the fetch cache of the build, when it is
    /// given.
    #[must_use]
    pub fn run_fetching(
        self,
        caller: &BTreeMap<String, String>,
        executor: &dyn StepExecutor,
        print: &dyn PrintSink,
        fetch: Option<&FetchCache<'_>>,
    ) -> TaskRun {
        let Self {
            task,
            ast,
            imports,
            noting,
            owned,
            ..
        } = self;
        let globals = globals();
        let printer = TaskPrinter::new(&task, print);
        let state = TaskState {
            task: &task,
            executor,
            printer: &printer,
            caller,
            env: Cell::new(BTreeMap::new()),
            accesses: Cell::new(Accesses::new()),
            changes: Cell::new(FileChanges::new()),
            outcomes: Cell::new(noting.then(AccessOutcomes::new)),
            unexpected: Cell::new(None),
            failed_step: Cell::new(None),
            started: Cell::new(0),
            watched: Cell::new(Vec::new()),
            fetch,
            fetches: Cell::new(Vec::new()),
            fetch_nanos: Cell::new(Vec::new()),
            owned: owned.as_ref(),
        };
        let result = Module::with_temp_heap(|module| {
            set_task_value(&module, &task);
            let mut eval = Evaluator::new(&module);
            eval.set_loader(&imports);
            eval.set_print_handler(&printer);
            eval.extra = Some(&state);
            eval.eval_module(ast, &globals).map(|_| ())
        });
        let result = result.map_err(|error| {
            let message = error.to_string();
            match state.unexpected.take() {
                Some(exit) => {
                    TaskFailure::UnexpectedExit {
                        exit: Box::new(exit),
                        message,
                    }
                },
                None => TaskFailure::Program { message },
            }
        });
        let unchecked = state
            .watched
            .take()
            .into_iter()
            .filter(|watched| !watched.checked.load(Ordering::Relaxed))
            .map(|watched| watched.exit)
            .collect();
        TaskRun {
            accesses: state.accesses.into_inner(),
            changes: state.changes.into_inner(),
            outcomes: state.outcomes.into_inner(),
            fetches: state.fetches.into_inner(),
            fetch_nanos: state.fetch_nanos.into_inner(),
            failed_step: state.failed_step.get(),
            result,
            unchecked,
        }
    }
}

/// The result of [`TaskProgram::run`].
#[derive(Debug)]
pub struct TaskRun {
    /// Every file access the program made while it ran, through the `fs`
    /// functions, `env.load_file`, and `env.read`, missing files and directory
    /// listings included.
    pub accesses: Accesses,
    /// Every file the program changed through `fs.write` and `fs.write_json` while
    /// it ran, in the order it first changed each, without repeats.
    pub changes: FileChanges,
    /// How each of those accesses ended, when the program was loaded with
    /// [`TaskProgram::load_noting`], and otherwise `None`.
    pub outcomes: Option<AccessOutcomes>,
    /// The fetches of the program's `fetch()` calls while it ran, in the order it
    /// made them, whether or not it failed.
    pub fetches: Vec<FetchExplanation>,
    /// How long each fetch of `fetches` took, in nanoseconds, in the same order.
    pub fetch_nanos: Vec<u64>,
    /// Whether the program succeeded, or why it failed. Unchecked steps never fail
    /// the run here; `kizz build --fail-unchecked` turns them into a failure.
    pub result: Result<(), TaskFailure>,
    /// Every step the program left unchecked, in the order they ran, with its
    /// command, how it ended, and its output; results from the cache included.
    pub unchecked: Vec<UncheckedExit>,
    /// The position of the step whose `run()` failed the program, by an exit
    /// status that `expect` did not accept or by a failure of the executor, when
    /// one did.
    pub failed_step: Option<u32>,
}

/// Unit tests for the runtime's own logic.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, borrow cells and lock"
)]
mod tests {
    use std::{cell::RefCell, collections::BTreeMap, path::PathBuf};

    use kizz_trace::{AbsolutePath, CapturedOutput, Termination};
    use starlark::{
        environment::Module,
        eval::Evaluator,
        syntax::{AstModule, Dialect},
    };

    use super::{
        PrintSink, TaskFailure, TaskInfo, TaskProgram, UnexpectedExit, globals, padded_source,
    };
    use crate::step::{StepError, StepExecutor, StepOutcome, StepSpec};

    /// D8.1: `fetch()` evaluated with neither a running task nor a module being
    /// loaded fails with the error of a function called outside any task, before it
    /// looks at its arguments.
    #[test]
    fn fetch_outside_a_task_and_a_loading_module_is_an_error() {
        let ast = AstModule::parse(
            "x.star",
            "fetch(\"https://h/a\", \"a\")\n".to_owned(),
            &Dialect::Extended,
        )
        .unwrap();
        let globals = globals();
        let error = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.eval_module(ast, &globals).map(|_| ())
        })
        .unwrap_err();
        assert!(
            error.to_string().contains(
                "fetch() cannot be called while a module is being loaded, outside any task"
            ),
            "{error}"
        );
    }

    /// Records each step and answers with exit status 0 and no output.
    #[derive(Default)]
    struct Recorder {
        /// The steps received, in order.
        steps: RefCell<Vec<StepSpec>>,
    }

    impl StepExecutor for Recorder {
        fn execute(
            &self,
            step: &StepSpec,
        ) -> Result<StepOutcome, StepError> {
            self.steps.borrow_mut().push(step.clone());
            Ok(StepOutcome {
                termination: Termination::Exited(0),
                output: CapturedOutput::empty(step.capture),
                cached: false,
            })
        }
    }

    /// Drops printed lines.
    struct NoPrint;

    impl PrintSink for NoPrint {
        fn print_line(
            &self,
            _line: &str,
        ) {
        }
    }

    /// A task in `/work` whose block is `source`.
    fn task(source: &str) -> TaskInfo {
        TaskInfo {
            dir: AbsolutePath::new("/work").unwrap(),
            file: AbsolutePath::new("/work/kizz.md").unwrap(),
            relative_file: PathBuf::from("kizz.md"),
            line: 1,
            index: 0,
            name: "task".to_owned(),
            heading: None,
            targets: vec!["ci".to_owned()],
            selected: vec!["ci".to_owned()],
            args: Vec::new(),
            cache_never: false,
            interactive: false,
            source: source.to_owned(),
        }
    }

    /// The per-run `env` applies to the task environment for one step only: a
    /// string sets a variable, and `None` removes it.
    #[test]
    fn per_run_env_sets_and_removes_task_variables() {
        let program = TaskProgram::load(
            task(
                "env.update({\"KEPT\": \"old\", \"REMOVED\": \"gone\"})\nrun(\"a\", env = \
                 {\"REMOVED\": None, \"ADDED\": \"new\", \"KEPT\": \"changed\"})\nrun(\"b\")\n",
            ),
            &NoPrint,
        )
        .program
        .unwrap();
        let recorder = Recorder::default();
        let start = BTreeMap::from([
            ("KEPT".to_owned(), "old".to_owned()),
            ("REMOVED".to_owned(), "gone".to_owned()),
        ]);
        program
            .run(&BTreeMap::new(), &recorder, &NoPrint)
            .result
            .unwrap();
        let envs: Vec<BTreeMap<String, String>> = recorder
            .steps
            .borrow()
            .iter()
            .map(|step| step.env.clone())
            .collect();
        assert_eq!(envs, [
            BTreeMap::from([
                ("ADDED".to_owned(), "new".to_owned()),
                ("KEPT".to_owned(), "changed".to_owned()),
            ]),
            start,
        ]);
    }

    /// An unexpected exit shows the command, its exit status, the accepted codes,
    /// and the merged output, with a newline added when the output lacks one.
    #[test]
    fn unexpected_exit_shows_command_status_and_output() {
        let exit = UnexpectedExit {
            argv: vec!["make".to_owned(), "all".to_owned()],
            cwd: AbsolutePath::new("/work").unwrap(),
            termination: Termination::Signaled(9),
            expect: vec![0],
            output: CapturedOutput::Merged {
                output: b"partial".to_vec(),
            },
        };
        assert_eq!(
            exit.to_string(),
            "command `make all`: killed by signal 9, but `expect` accepts exit code 0\n--- \
             output ---\npartial\n"
        );
    }

    /// A task's source after blank lines whose total length cannot be reserved is a
    /// program failure, where `str::repeat` would panic: `usize::MAX` lines saturate
    /// the length, which overflows the largest length a `String` can reserve, so the
    /// reservation fails at once, without allocating; a length that fits is built in
    /// full.
    #[test]
    fn padding_that_cannot_be_reserved_is_a_program_failure() {
        let Err(TaskFailure::Program { message }) = padded_source(usize::MAX, "run(\"a\")\n")
        else {
            panic!("the padding was reserved");
        };
        assert!(
            message.starts_with(&format!(
                "cannot place the task's source after {} blank lines: ",
                usize::MAX
            )),
            "{message}"
        );
        assert_eq!(padded_source(2, "x").unwrap(), "\n\nx");
        assert_eq!(padded_source(0, "x").unwrap(), "x");
    }
}

/// Unit tests of `expand_arguments`, the expansion of `run()`'s positional
/// arguments, on Starlark values that small programs build, or that a test
/// allocates directly: each form of the expansion, the errors with their exact
/// messages, the cycle check, the bound, and a nesting deep enough that a recursive
/// walk would overflow the stack.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod argument_tests {
    use starlark::{
        environment::{Globals, Module},
        eval::Evaluator,
        syntax::{AstModule, Dialect},
        values::{Heap, tuple::TupleRef},
    };

    use super::{MAX_ARGUMENT_VALUES, expand_arguments};

    /// The expansion of the positional arguments that `source` gives, a Starlark
    /// program whose last statement is the tuple of the arguments, or the message of
    /// the expansion's error.
    fn expand(source: &str) -> Result<Vec<String>, String> {
        Module::with_temp_heap(|module| {
            let ast =
                AstModule::parse("arguments.star", source.to_owned(), &Dialect::Extended).unwrap();
            let globals = Globals::standard();
            let mut eval = Evaluator::new(&module);
            let value = eval.eval_module(ast, &globals).unwrap();
            let arguments = TupleRef::from_value(value).unwrap();
            expand_arguments(arguments.content()).map_err(|error| error.to_string())
        })
    }

    /// `items` as owned strings.
    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|&item| item.to_owned()).collect()
    }

    /// Lists and tuples expand in place, in order and at any depth, wherever they
    /// stand: first, last, in the middle, nested, or as the whole command; empty ones
    /// add nothing; each string, one with spaces and an empty one included, stays one
    /// argument; and the same list used twice, side by side, adds its strings twice.
    #[test]
    fn lists_and_tuples_expand_in_place_and_strings_stay_whole() {
        let this_is_test = strings(&["echo", "this", "is", "test"]);
        for source in [
            "(\"echo\", \"this\", \"is\", \"test\")",
            "(\"echo\", [\"this\", \"is\", \"test\"])",
            "([\"echo\", \"this\"], \"is\", \"test\")",
            "(\"echo\", [\"this\"], \"is\", (\"test\",))",
            "(\"echo\", [[\"this\"], (\"is\", [])], \"test\")",
            "((\"echo\",), [[\"this\"], (\"is\", [])], \"test\")",
            "([\"echo\", \"this\", \"is\", \"test\"],)",
            "(((\"echo\", [[[\"this\"]]]), \"is\"), [], (), [[]], \"test\")",
        ] {
            assert_eq!(expand(source), Ok(this_is_test.clone()), "{source}");
        }
        assert_eq!(
            expand("(\"printf\", [\"%s|\", \"a b\"], \"\", [\"\"])"),
            Ok(strings(&["printf", "%s|", "a b", "", ""]))
        );
        assert_eq!(
            expand("opt = [\"-v\"]\n(\"tool\", opt, \"x\", [opt, opt])"),
            Ok(strings(&["tool", "-v", "x", "-v", "-v"]))
        );
        assert_eq!(
            expand("flags = []\n(\"tool\", flags, \"x\")"),
            Ok(strings(&["tool", "x"]))
        );
    }

    /// Arguments of nothing but empty lists and tuples, and no arguments at all,
    /// expand to no string, which `run()` then refuses as a call without a program.
    #[test]
    fn empty_lists_and_tuples_expand_to_nothing() {
        for source in ["()", "([],)", "([], ())", "([[]],)", "(([(), [[]]],),)"] {
            assert_eq!(expand(source), Ok(Vec::new()), "{source}");
        }
    }

    /// A value that is neither a string nor a list or tuple fails with its argument,
    /// its index path within the lists, and its type, as Starlark's `type()` names
    /// it, and the first such value in the order of the walk is the one named.
    #[test]
    fn other_values_fail_with_their_place_and_type() {
        for (source, message) in [
            (
                "(\"p\", \"a\", 5)",
                "run(): argument 3 is of type int, not a string, list or tuple",
            ),
            (
                "(\"p\", True)",
                "run(): argument 2 is of type bool, not a string, list or tuple",
            ),
            (
                "(\"p\", [\"a\", [None]])",
                "run(): argument 2 at [1][0] is of type NoneType, not a string, list or tuple",
            ),
            (
                "([{\"a\": 1}],)",
                "run(): argument 1 at [0] is of type dict, not a string, list or tuple",
            ),
            (
                "(\"p\", (\"a\", range(3)))",
                "run(): argument 2 at [1] is of type range, not a string, list or tuple",
            ),
            (
                "([], 5)",
                "run(): argument 2 is of type int, not a string, list or tuple",
            ),
            (
                "a = [\"x\"]\na.append(a)\n(\"p\", [1], a)",
                "run(): argument 2 at [0] is of type int, not a string, list or tuple",
            ),
        ] {
            assert_eq!(expand(source), Err(message.to_owned()), "{source}");
        }
    }

    /// A list or tuple that contains itself, directly, through another list, or
    /// through a list inside a tuple, fails where it is met again, with its own
    /// type, and the walk ends.
    #[test]
    fn a_list_or_tuple_that_contains_itself_fails() {
        for (source, message) in [
            (
                "a = [\"x\"]\na.append(a)\n(\"p\", a)",
                "run(): argument 2 at [1] is a list that contains itself",
            ),
            (
                "a = []\nb = [a]\na.append(b)\n(\"p\", a)",
                "run(): argument 2 at [0][0] is a list that contains itself",
            ),
            (
                "l = []\nt = (\"a\", l)\nl.append(t)\n(\"p\", t)",
                "run(): argument 2 at [1][0] is a tuple that contains itself",
            ),
        ] {
            assert_eq!(expand(source), Err(message.to_owned()), "{source}");
        }
    }

    /// The expansion visits at most [`MAX_ARGUMENT_VALUES`] values: a list of
    /// 999,999 strings is 1,000,000 values and expands, one more string fails, and so
    /// do twenty-one doublings of a shared list, which would expand to 2,097,152
    /// strings, before the walk goes further.
    #[test]
    fn the_expansion_stops_past_a_million_values() {
        let limit = "run(): the arguments expand to more than 1000000 strings, lists and tuples";
        assert_eq!(MAX_ARGUMENT_VALUES, 1_000_000);
        assert_eq!(
            expand("([\"x\"] * 999999,)").as_ref().map(Vec::len),
            Ok(999_999)
        );
        assert_eq!(expand("([\"x\"] * 1000000,)"), Err(limit.to_owned()));
        assert_eq!(
            expand("a = [\"x\"]\nfor _ in range(21):\n    a = [a, a]\n(a,)"),
            Err(limit.to_owned())
        );
    }

    /// A string inside 100,000 nested lists, passed inside a tuple, expands to that
    /// string, because the walk keeps its own stack rather than recursing. The lists
    /// are allocated directly on a heap, where no garbage collection runs: Starlark's
    /// collector, which the evaluator runs between a module's top-level statements,
    /// copies nested values recursively, so building this nesting in a program can
    /// overflow the stack in the collector, before any `run()` call.
    #[test]
    fn a_deep_nesting_expands_without_recursion() {
        Heap::temp(|heap| {
            let mut nested = heap.alloc("deep");
            for _ in 0..100_000 {
                nested = heap.alloc(vec![nested]);
            }
            let arguments = [heap.alloc("p"), heap.alloc((nested,))];
            assert_eq!(
                expand_arguments(&arguments).map_err(|error| error.to_string()),
                Ok(strings(&["p", "deep"]))
            );
        });
    }
}

/// Unit tests of `program_names`, which the documentation coverage test reads, and
/// of the result-attribute constants that it lists.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and borrow cells"
)]
mod names_tests {
    use std::{cell::RefCell, collections::BTreeMap, path::PathBuf};

    use kizz_trace::{AbsolutePath, CapturedOutput, Termination};
    use starlark::values::{Heap, StarlarkValue as _};

    use super::{
        MERGED_RESULT_ATTRIBUTES, MERGED_RESULT_BYTES_ATTRIBUTES, PrintSink, ProgramName,
        ProgramNames, RunResult, SPLIT_RESULT_ATTRIBUTES, SPLIT_RESULT_BYTES_ATTRIBUTES, TaskInfo,
        TaskProgram, program_names,
    };
    use crate::step::{StepError, StepExecutor, StepOutcome, StepSpec};

    /// Answers every step with exit status 0 and no output.
    struct Succeed;

    impl StepExecutor for Succeed {
        fn execute(
            &self,
            step: &StepSpec,
        ) -> Result<StepOutcome, StepError> {
            Ok(StepOutcome {
                termination: Termination::Exited(0),
                output: CapturedOutput::empty(step.capture),
                cached: false,
            })
        }
    }

    /// Keeps the lines that programs print.
    #[derive(Default)]
    struct Lines {
        /// The printed lines, in order, each with its prefix.
        lines: RefCell<Vec<String>>,
    }

    impl PrintSink for Lines {
        fn print_line(
            &self,
            line: &str,
        ) {
            self.lines.borrow_mut().push(line.to_owned());
        }
    }

    /// The members of `module` among `names`, without the module's name, sorted.
    fn members_of(
        names: &ProgramNames,
        module: &str,
    ) -> Vec<String> {
        let prefix = format!("{module}.");
        let mut members: Vec<String> = names
            .members
            .iter()
            .filter_map(|name| name.name.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        members.sort();
        members
    }

    /// `names` as owned strings, sorted.
    fn sorted(names: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = names.iter().map(|&name| name.to_owned()).collect();
        names.sort();
        names
    }

    /// What a task program in `/work` sees, as `dir()` lists it, of `env`, `fs`,
    /// `json`, `task`, and a `run()` result in each capture mode, each sorted.
    fn seen_by_a_program() -> Vec<Vec<String>> {
        let task = TaskInfo {
            dir: AbsolutePath::new("/work").unwrap(),
            file: AbsolutePath::new("/work/kizz.md").unwrap(),
            relative_file: PathBuf::from("kizz.md"),
            line: 1,
            index: 0,
            name: "task".to_owned(),
            heading: None,
            targets: vec!["ci".to_owned()],
            selected: vec!["ci".to_owned()],
            args: Vec::new(),
            cache_never: false,
            interactive: false,
            source: "print(json.encode([dir(env), dir(fs), dir(json), dir(task), \
                     dir(run(\"a\")), dir(run(\"a\", capture = \"merged\"))]))\n"
                .to_owned(),
        };
        let lines = Lines::default();
        let program = TaskProgram::load(task, &lines).program.unwrap();
        program
            .run(&BTreeMap::new(), &Succeed, &lines)
            .result
            .unwrap();
        let printed = lines.lines.borrow();
        let [line] = printed.as_slice() else {
            panic!("the program printed {printed:?}");
        };
        let (_task, text) = line.split_once(": ").unwrap();
        let seen: Vec<Vec<String>> = serde_json::from_str(text).unwrap();
        seen.into_iter()
            .map(|mut names| {
                names.sort();
                names
            })
            .collect()
    }

    /// The members, result attributes and `task` members that `program_names` lists
    /// are those that a task program sees with `dir()`; the globals are those that
    /// kizz adds to Starlark's standard ones, `task` included, and `run()`'s and
    /// `fetch()`'s parameters come from their signatures, the positional arguments
    /// first; a `fetch()` result's attributes are [`FETCH_RESULT_ATTRIBUTES`].
    #[test]
    fn program_names_are_what_programs_see() {
        let names = program_names();
        assert_eq!(seen_by_a_program(), [
            members_of(&names, "env"),
            members_of(&names, "fs"),
            members_of(&names, "json"),
            members_of(&names, "task"),
            sorted(&[SPLIT_RESULT_ATTRIBUTES, SPLIT_RESULT_BYTES_ATTRIBUTES].concat()),
            sorted(&[MERGED_RESULT_ATTRIBUTES, MERGED_RESULT_BYTES_ATTRIBUTES].concat()),
        ]);
        let globals: Vec<String> = names.globals.iter().map(ProgramName::written).collect();
        assert_eq!(globals, [
            "env",
            "fetch()",
            "fs",
            "gethostname()",
            "json",
            "print()",
            "run()",
            "task",
        ]);
        let members: Vec<String> = names.members.iter().map(ProgramName::written).collect();
        assert!(members.contains(&"env.inherit()".to_owned()), "{members:?}");
        assert!(members.contains(&"task.args".to_owned()), "{members:?}");
        assert!(members.contains(&"fs.file()".to_owned()), "{members:?}");
        assert_eq!(names.run_parameters, [
            "argv",
            "stdin",
            "env",
            "cwd",
            "capture",
            "stream",
            "interactive",
            "always",
            "untraced",
            "network",
            "sockets",
            "ignore",
            "track",
            "timestamps",
            "machine",
            "expect",
            "inline_shell_reason",
        ]);
        assert_eq!(names.result_attributes, [
            "rc",
            "signal",
            "stdout",
            "stderr",
            "cached",
            "output",
            "stdout_bytes",
            "stderr_bytes",
            "output_bytes",
        ]);
        assert_eq!(names.fetch_parameters, [
            "url",
            "to",
            "ttl",
            "on_failure",
            "sha256",
            "headers",
            "match",
            "vendor",
        ]);
        assert_eq!(names.fetch_result_attributes, [
            "path", "files", "changed", "revision", "checked", "stale"
        ]);
    }

    /// The keys of a JSON object, in the order its text has them.
    struct Keys {
        /// The keys, in order.
        keys: Vec<String>,
    }

    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            /// Collects the keys of an object and skips its values.
            struct KeysVisitor;

            impl<'de> serde::de::Visitor<'de> for KeysVisitor {
                type Value = Keys;

                fn expecting(
                    &self,
                    formatter: &mut std::fmt::Formatter<'_>,
                ) -> std::fmt::Result {
                    formatter.write_str("a JSON object")
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((key, serde::de::IgnoredAny)) =
                        map.next_entry::<String, serde::de::IgnoredAny>()?
                    {
                        keys.push(key);
                    }
                    Ok(Keys { keys })
                }
            }

            deserializer.deserialize_map(KeysVisitor)
        }
    }

    /// The attribute constants decide which attributes a `run()` result has: in
    /// each capture mode, `get_attr` and `has_attr` answer every name of the mode's
    /// constants, the text ones and the bytes ones, and no other, the other mode's
    /// names and unknown names included; `dir()` lists the text names, then the
    /// bytes names; and the JSON encoding writes exactly the text constant's names,
    /// in its order.
    #[test]
    fn the_attribute_constants_decide_what_a_result_has() {
        let modes = [
            (
                CapturedOutput::Split {
                    stdout: b"out".to_vec(),
                    stderr: b"err".to_vec(),
                },
                SPLIT_RESULT_ATTRIBUTES,
                SPLIT_RESULT_BYTES_ATTRIBUTES,
            ),
            (
                CapturedOutput::Merged {
                    output: b"both".to_vec(),
                },
                MERGED_RESULT_ATTRIBUTES,
                MERGED_RESULT_BYTES_ATTRIBUTES,
            ),
        ];
        let mut names: Vec<&str> = SPLIT_RESULT_ATTRIBUTES
            .iter()
            .chain(MERGED_RESULT_ATTRIBUTES)
            .chain(SPLIT_RESULT_BYTES_ATTRIBUTES)
            .chain(MERGED_RESULT_BYTES_ATTRIBUTES)
            .copied()
            .collect();
        names.extend(["duration", "checked", "RC", "", "bytes", "stdout_text"]);
        for (output, attributes, bytes_attributes) in modes {
            let result = RunResult::new(&StepOutcome {
                termination: Termination::Exited(3),
                output,
                cached: true,
            });
            Heap::temp(|heap| {
                for &name in &names {
                    let listed = attributes.contains(&name) || bytes_attributes.contains(&name);
                    assert_eq!(
                        result.get_attr(name, heap).is_some(),
                        listed,
                        "get_attr of {name:?} with {attributes:?}"
                    );
                    assert_eq!(
                        result.has_attr(name, heap),
                        listed,
                        "has_attr of {name:?} with {attributes:?}"
                    );
                }
            });
            assert_eq!(result.dir_attr(), [attributes, bytes_attributes].concat());
            let encoded = serde_json::to_string(&result).unwrap();
            let keys: Keys = serde_json::from_str(&encoded).unwrap();
            assert_eq!(keys.keys, attributes, "{encoded}");
        }
    }

    /// Reading a bytes attribute gives the raw captured bytes, also when they are
    /// not UTF-8, and does not check the result, while the text attribute, `str()`
    /// and equality stay as they were.
    #[test]
    fn the_bytes_attributes_hold_the_raw_output_and_check_nothing() {
        use std::sync::atomic::Ordering;

        use starlark::values::{ValueLike as _, bytes::StarlarkBytes};

        let raw = vec![0xFF, 0x00, b'a', 0xFE];
        let split = RunResult::new(&StepOutcome {
            termination: Termination::Exited(1),
            output: CapturedOutput::Split {
                stdout: raw.clone(),
                stderr: vec![0xC3],
            },
            cached: false,
        });
        let merged = RunResult::new(&StepOutcome {
            termination: Termination::Exited(1),
            output: CapturedOutput::Merged {
                output: raw.clone(),
            },
            cached: false,
        });
        Heap::temp(|heap| {
            for (result, name, expected) in [
                (&split, "stdout_bytes", raw.as_slice()),
                (&split, "stderr_bytes", &[0xC3][..]),
                (&merged, "output_bytes", raw.as_slice()),
            ] {
                let value = result.get_attr(name, heap).unwrap();
                assert_eq!(value.get_type(), "bytes", "{name}");
                assert_eq!(
                    value.downcast_ref::<StarlarkBytes>().unwrap().as_bytes(),
                    expected,
                    "{name}"
                );
                assert!(!result.checked.load(Ordering::Relaxed), "{name}");
            }
        });
        let invalid = char::REPLACEMENT_CHARACTER;
        assert_eq!(
            split.to_string(),
            format!(
                "run_result(rc=1, signal=None, stdout=\"{invalid}\\0a{invalid}\", \
                 stderr=\"{invalid}\", cached=False)"
            )
        );
        let other = RunResult::new(&StepOutcome {
            termination: Termination::Exited(1),
            output: CapturedOutput::Split {
                stdout: vec![0xFE, 0x00, b'a', 0xFF],
                stderr: vec![0xC4],
            },
            cached: false,
        });
        assert!(split.same_values(&other), "the text decides equality");
    }
}
