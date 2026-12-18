// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The boundary between task programs and the engine.
//!
//! Each `run()` call in a task program builds a [`StepSpec`], the step
//! specification, and hands it to the [`StepExecutor`] the task runs with. The
//! executor decides how the step is run, traced, and cached, and returns a
//! [`StepOutcome`]: how the command ended, its raw captured output, and whether the
//! outcome came from the cache. Tests implement [`StepExecutor`] with a fake.

use std::{collections::BTreeMap, fmt};

use kizz_trace::{AbsolutePath, CaptureMode, CapturedOutput, Termination};

use crate::{network::NetworkPolicy, sockets::SocketsPolicy};

/// One step, as a `run()` call in a task program specifies it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command options mirror the Starlark API"
)]
pub struct StepSpec {
    /// The argument vector: the program, then its arguments, each string exactly as
    /// written, after `run()` expanded the lists and tuples among its arguments.
    pub argv: Vec<String>,
    /// The standard input: `/dev/null`, text, bytes, or a file.
    pub stdin: StepStdin,
    /// The exact environment of the command: the task environment with the
    /// per-run `env` applied.
    pub env: BTreeMap<String, String>,
    /// The absolute working directory: the task directory, or `cwd` resolved
    /// against it.
    pub cwd: AbsolutePath,
    /// How standard output and standard error are captured.
    pub capture: CaptureMode,
    /// Whether output is also echoed live to the terminal.
    pub stream: bool,
    /// Whether the command runs on every build, even when cached.
    pub always: bool,
    /// Run without observing dependencies; implies one uncached execution per build.
    pub untraced: bool,
    /// Whether the command was marked interactive: it gets the terminal, nothing of
    /// its output is captured, and it is never cached.
    pub interactive: bool,
    /// Which network calls the command may make: `network=False` (the default),
    /// `network=True`, or a list of rules. It is never part of the step key.
    pub network: NetworkPolicy,
    /// Which Unix sockets the command may connect to: `sockets=False` (the
    /// default), `sockets=True`, or a list of patterns. It is never part of the step
    /// key; the tracer enforces it on a traced command.
    pub sockets: SocketsPolicy,
    /// The user exceptions: patterns of paths not recorded as dependencies.
    pub ignore: Vec<String>,
    /// The `/proc` and `/sys` files whose content counts as an input.
    pub track: Vec<String>,
    /// Whether a different modification or change time of a file or directory that
    /// the step read, ran, listed, or checked is a change, even when the content is
    /// the same.
    pub timestamps: bool,
    /// The names of the parts of the machine state that count as an input of the
    /// step, sorted and without repeats; each is a [`MachinePart`] name.
    ///
    /// [`MachinePart`]: kizz_store::MachinePart
    pub machine: Vec<String>,
    /// The acceptable exit codes, or `None` when the exit status never fails the
    /// task.
    pub expect: Option<Vec<i32>>,
    /// The reason that `run(inline_shell_reason=...)` gave for running a shell
    /// with an inline script, trimmed, or `None`. It is stored with the step and
    /// shown by `kizz why`, and it is never part of the step key.
    pub inline_shell_reason: Option<String>,
}

impl StepSpec {
    /// The command as messages show it: the argument vector joined with spaces.
    #[must_use]
    pub fn command(&self) -> String {
        self.argv.join(" ")
    }
}

/// The standard input of a step, as `run(stdin=...)` gave it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StepStdin {
    /// No `stdin`: the command reads `/dev/null`.
    #[default]
    None,
    /// A string, passed as its UTF-8 bytes.
    Text(String),
    /// Bytes, passed unchanged.
    Bytes(Vec<u8>),
    /// A `file`, resolved against the task directory, which kizz opens as the
    /// command's standard input without reading it, and records as an input that
    /// the command read.
    File(AbsolutePath),
}

/// The outcome of one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    /// How the command ended.
    pub termination: Termination,
    /// The raw captured output, exactly as the command wrote it or as the cache
    /// recorded it.
    pub output: CapturedOutput,
    /// Whether the outcome came from the cache.
    pub cached: bool,
}

/// A step the executor could not run, such as a program that does not exist.
///
/// It fails the task with its message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct StepError {
    /// What went wrong.
    pub message: String,
}

impl StepError {
    /// An error with `message`.
    #[must_use]
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

/// Runs the steps of a task program.
///
/// The runtime calls [`StepExecutor::execute`] once for each `run()` call, in
/// program order, and returns the outcome to the program.
pub trait StepExecutor {
    /// Run one step and return its outcome.
    ///
    /// # Errors
    ///
    /// Returns [`StepError`] when the step cannot be run; the task then fails.
    fn execute(
        &self,
        step: &StepSpec,
    ) -> Result<StepOutcome, StepError>;
}
