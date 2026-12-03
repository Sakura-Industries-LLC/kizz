// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Command-line interface for the `kizz` tool.
//!
//! This module owns parsing and dispatch only. Every command is parsed with all of
//! its options; `kizz build` runs in the `build` module, `kizz run` in the `run`
//! module, `kizz list` in the `list` module, `kizz why` in the `why` module, `kizz
//! cache` in the `cache` module, and `kizz execute` in the `execute` module, and the
//! other commands are scaffolds until later phases implement them. The banner is
//! printed only when standard output is a terminal, never with `--quiet` before
//! the command, `--no-banner` or `kizz build --json`, and `kizz execute` never
//! prints it. `--color` sets the styling of both streams ([`ColorMode`]): under
//! `auto`, standard error is styled only when standard output is.
//! `kizz build --json` keeps standard output for its records before anything is
//! printed. A `--quiet` after `run` is the option of `kizz run`, which prints as a
//! build does; one before the command only leaves out the banner.
//!
//! Before the banner and the command, [`Cli::exec`] installs kizz's handler of
//! stack overflows through `kizz_threads::overflow`, or prints a warning when it
//! cannot. In builds with `debug_assertions` only, the variable `KIZZ_TEST_FAULT`
//! then makes kizz fault outside every stack guard, for the end-to-end test.

use std::{ffi::OsString, fmt, num::NonZeroUsize, path::PathBuf, process::ExitCode, str::FromStr};

use bpaf::{Args, Bpaf, ParseFailure, Parser};

#[cfg(debug_assertions)]
use crate::environment::TEST_FAULT;
use crate::ui;

/// The exit status for usage and configuration errors, and for scaffolded
/// commands.
pub const USAGE_ERROR: u8 = 2;

/// The exit status when a task fails, or the build does not settle.
pub const TASK_FAILED: u8 = 1;

/// The exit status of a build interrupted with Ctrl-C.
pub const INTERRUPTED: u8 = 130;

/// The error `kizz build --parallel` prints.
pub const PARALLEL_NOT_IMPLEMENTED: &str = "parallel execution is not implemented yet; \
                                            `kizz build` runs one task at a time with \
                                            --sequential, the default";

/// Global `kizz` options.
#[derive(Debug, Clone, Bpaf)]
#[bpaf(options, version)]
pub struct Cli {
    /// Color policy for terminal output.
    #[bpaf(long, argument("auto|always|never"), fallback(ColorMode::Auto))]
    pub color: ColorMode,

    /// Suppress the banner.
    #[bpaf(long)]
    pub quiet: bool,

    /// Suppress the startup banner.
    #[bpaf(long)]
    pub no_banner: bool,

    /// Print more detail, such as cached commands and environment values.
    #[bpaf(short, long)]
    pub verbose: bool,

    /// The selected command.
    #[bpaf(external(command))]
    pub command: Command,
}

impl Cli {
    /// Run the selected command and return the process exit status.
    pub fn exec(self) -> ExitCode {
        self.color.apply();
        let execute = matches!(self.command, Command::Execute { .. });
        // `kizz build --json` keeps standard output for its records: no banner, no
        // status line and no text.
        let records_only = matches!(self.command, Command::Build { json: true, .. });
        if records_only {
            ui::records_only();
        }
        catch_overflows(execute);
        if !self.quiet && !self.no_banner && !execute && !records_only && ui::stdout_is_terminal() {
            ui::print_banner();
        }

        match self.command {
            command @ Command::Build { .. } => build(command, self.verbose),
            Command::Why { path, cached } => crate::why::run(path.as_deref(), cached, self.verbose),
            Command::List { targets } => crate::list::run(targets.as_deref()),
            Command::Cache(CacheCommand::Clean) => crate::cache::clean(),
            Command::Cache(CacheCommand::Reset {
                all,
                yes,
                remove_mirrors,
                keep_mirrors,
                path,
            }) => {
                crate::cache::reset(
                    path.as_deref(),
                    all,
                    yes,
                    crate::cache::MirrorChoice::of(remove_mirrors, keep_mirrors),
                )
            },
            Command::Execute {
                output,
                compact,
                json,
                program,
            } => {
                crate::execute::run(crate::execute::Options {
                    output,
                    compact,
                    json,
                    program,
                })
            },
            Command::Graph => stub("graph", "Show the learned task graph.", None),
            Command::Run {
                no_cache,
                quiet,
                explain,
                fail_unchecked,
                cache_unknown_syscalls,
                offline,
                output,
                compact,
                json,
                name,
                args,
            } => {
                crate::run::run(&crate::run::Options {
                    name,
                    args,
                    no_cache,
                    quiet,
                    output,
                    compact,
                    json,
                    build: crate::build::Options {
                        explain,
                        verbose: self.verbose,
                        engine: crate::build::EngineOptions {
                            cache_unknown_syscalls,
                            fail_unchecked,
                            offline,
                        },
                    },
                })
            },
            Command::Image => stub("image", "Build container images.", None),
        }
    }
}

/// Run `kizz build` as `command`, a [`Command::Build`], says, with `--verbose` as
/// `verbose` gives it, and return the exit status; `--parallel` is not implemented
/// yet, and fails with [`USAGE_ERROR`], as does another command, which
/// [`Cli::exec`] never gives it.
fn build(
    command: Command,
    verbose: bool,
) -> ExitCode {
    match command {
        Command::Build {
            execution: Execution::Parallel,
            ..
        } => {
            ui::print_error(PARALLEL_NOT_IMPLEMENTED);
            ExitCode::from(USAGE_ERROR)
        },
        Command::Build {
            targets,
            explain,
            cache_unknown_syscalls,
            fail_unchecked,
            offline,
            json,
            output,
            no_preload,
            no_save_preload,
            max_passes,
            ..
        } => {
            crate::build::run(
                targets.as_deref(),
                crate::build::Options {
                    explain,
                    verbose,
                    engine: crate::build::EngineOptions {
                        cache_unknown_syscalls,
                        fail_unchecked,
                        offline,
                    },
                },
                &crate::build::Records { json, output },
                crate::build::Preload {
                    read: !no_preload,
                    save: !no_save_preload,
                    max_passes,
                },
            )
        },
        Command::Why { .. }
        | Command::List { .. }
        | Command::Cache(_)
        | Command::Execute { .. }
        | Command::Graph
        | Command::Run { .. }
        | Command::Image => ExitCode::from(USAGE_ERROR),
    }
}

/// Install kizz's handler of stack overflows, which exits with 125 after an
/// overflow in `kizz execute` and with [`USAGE_ERROR`] in every other command. When
/// it cannot be installed, print one warning and go on without it, so the command
/// runs as it would without the handler.
fn catch_overflows(execute: bool) {
    let status = if execute {
        kizz_core::STATUS_FAILED
    } else {
        USAGE_ERROR
    };
    if let Err(error) = kizz_threads::overflow::install(status) {
        ui::print_warning(&format!(
            "kizz cannot catch a stack overflow, so an overflow will abort it: {error}"
        ));
    }
    #[cfg(debug_assertions)]
    fault_on_request();
}

/// Fault outside every stack guard when [`TEST_FAULT`] is set, so that the
/// end-to-end test sees the handler hand a real fault on; only in builds with
/// `debug_assertions`.
#[cfg(debug_assertions)]
fn fault_on_request() {
    if std::env::var_os(TEST_FAULT).is_some() {
        kizz_threads::overflow::fault_outside_guards();
    }
}

/// Print the scaffold message of a command and return the usage-error status.
fn stub(
    command_name: &str,
    summary: &str,
    target: Option<String>,
) -> ExitCode {
    ui::print_stub(command_name, summary, target);
    ExitCode::from(USAGE_ERROR)
}

/// Parse the process's command line, run the selected command, and return the exit
/// status.
///
/// Help and version requests exit with status 0, and every command-line error
/// exits with [`USAGE_ERROR`]. Their message is written through the `ui` module,
/// which drops a write that fails, such as one to a closed pipe, where `bpaf`'s
/// `ParseFailure::print_message` would panic in the `print!` macros.
pub fn run() -> ExitCode {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    match cli().run_inner(Args::current_args()) {
        Ok(parsed) => parsed.with_quiet_by_place(&words).exec(),
        Err(failure) => {
            let status = parse_failure_status(&failure);
            ui::print_parse_failure(&failure);
            ExitCode::from(status)
        },
    }
}

impl Cli {
    /// This command line, parsed from `words`, the words after the program's name,
    /// with each `--quiet` given to the option that its place names under `kizz
    /// run`: one before the command is the global option, which only leaves out the
    /// banner, and one after `run` and before `--` is the option of `kizz run`.
    /// `bpaf` gives a global flag the first match anywhere on the command line, so
    /// it would take a `--quiet` written after `run`.
    fn with_quiet_by_place(
        mut self,
        words: &[OsString],
    ) -> Self {
        let (global, own) = quiet_places(words);
        if let Command::Run { quiet, .. } = &mut self.command {
            self.quiet = global;
            *quiet = own;
        }
        self
    }
}

/// Where `--quiet` is written among `words`, the words after the program's name:
/// whether before the command, and whether after a `run` command and before `--`.
/// The command is the first word that is not an option nor the value of a
/// separate `--color`.
fn quiet_places(words: &[OsString]) -> (bool, bool) {
    let mut before = false;
    let mut rest = words.iter();
    let mut command = None;
    while let Some(word) = rest.next() {
        if word == "--" {
            break;
        }
        if word == "--color" {
            rest.next();
        } else if word == "--quiet" {
            before = true;
        } else if !word.as_encoded_bytes().starts_with(b"-") {
            command = Some(word);
            break;
        }
    }
    let after = command.is_some_and(|command| command == "run")
        && rest
            .take_while(|word| *word != "--")
            .any(|word| word == "--quiet");
    (before, after)
}

/// The exit status for a command line that did not parse into a command.
fn parse_failure_status(failure: &ParseFailure) -> u8 {
    match failure {
        ParseFailure::Stdout(..) | ParseFailure::Completion(_) => 0,
        ParseFailure::Stderr(_) => USAGE_ERROR,
    }
}

/// The selected command and its parsed arguments.
#[derive(Debug, Clone, Bpaf)]
pub enum Command {
    /// Run the tasks for the targets in the current directory and below.
    #[bpaf(command)]
    Build {
        /// Print the full reason for every command, cached ones included, and how
        /// kizz decided every fetch.
        #[bpaf(long)]
        explain: bool,

        /// Cache commands that made system calls the tracer does not know.
        #[bpaf(long)]
        cache_unknown_syscalls: bool,

        /// Fail a task that leaves a non-zero exit unchecked: no `expect`, and no
        /// read of `rc` or `signal`.
        #[bpaf(long)]
        fail_unchecked: bool,

        /// Never check upstream for kizz's own fetches (`fetch()` and remote
        /// `load()`): use what the fetch store holds, and ignore `ttl`. It does not
        /// block the network access of commands.
        #[bpaf(long)]
        offline: bool,

        /// Write the build's records as JSON Lines to standard output, in place of
        /// the text: one JSON object on each line, the `build` record first and the
        /// `summary` record last.
        #[bpaf(long)]
        json: bool,

        /// Also write the build's records as JSON Lines to this file, in an
        /// existing directory, replaced when the build ends; without --json,
        /// standard output keeps the text.
        #[bpaf(long, argument("FILE"))]
        output: Option<PathBuf>,

        /// Do not read kizz.preload.json for the build order, and report nothing
        /// about it. A build that succeeds still saves the file, its order learned
        /// from the cache alone, unless --no-save-preload is given too.
        #[bpaf(long)]
        no_preload: bool,

        /// Never write, create or replace kizz.preload.json; recommended in CI, so
        /// that a build never changes the checkout. The file is still read.
        #[bpaf(long)]
        no_save_preload: bool,

        /// Stop a build that has not settled after this many passes, the confirming
        /// one included; N is at least 1. The default is 10 when every selected
        /// task is known from the cache or kizz.preload.json, and otherwise the
        /// larger of 10 and one more than the number of selected tasks.
        #[bpaf(long, argument("N"))]
        max_passes: Option<NonZeroUsize>,

        /// How tasks are scheduled.
        #[bpaf(external(execution), fallback(Execution::Sequential))]
        execution: Execution,

        /// One target, or several joined with `+`, such as `ci+check`.
        #[bpaf(positional("TARGETS"))]
        targets: Option<String>,
    },

    /// Print why each command ran or was cached in the most recent build, how each
    /// ended, its output, and what each task fetched.
    #[bpaf(command)]
    Why {
        /// Show only fully cached tasks (true) or tasks with a command that ran (false).
        #[bpaf(long, argument("true|false"))]
        cached: Option<bool>,

        /// Show tasks under this path, the current directory by default, or the one
        /// task whose block opens on a line, given as the path of its kizz.md, a colon
        /// and the line, such as kizz.md:10, with the whole output of each step.
        #[bpaf(positional("PATH"))]
        path: Option<PathBuf>,
    },

    /// List the discovered tasks with their file, line, heading, targets and options.
    #[bpaf(command)]
    List {
        /// Show only the tasks of these targets, joined with `+`.
        #[bpaf(positional("TARGETS"))]
        targets: Option<String>,
    },

    /// Clean up or reset the shared cache.
    #[bpaf(command)]
    Cache(#[bpaf(external(cache_command))] CacheCommand),

    /// Run a program, trace its whole process tree, and write a report of what it
    /// touched.
    ///
    /// The program gets kizz's environment, working directory, standard streams and
    /// terminal, and kizz exits with its status: its exit code, or 128 plus the
    /// signal that killed it; 127 when it is not found, 126 when it cannot be run,
    /// 125 when kizz fails, and 2 for a command-line error. No kizz.md and no cache
    /// are needed or used.
    #[bpaf(command)]
    Execute {
        /// Write the observation report to this file, which is replaced once the
        /// program's whole process tree has ended; required, in an existing
        /// directory.
        #[bpaf(long, argument("FILE"))]
        output: PathBuf,

        /// Combine the observations of every process into one set, instead of a
        /// report for each process.
        #[bpaf(long)]
        compact: bool,

        /// Write JSON instead of readable text.
        #[bpaf(long)]
        json: bool,

        /// The program and its arguments, after the required `--`.
        #[bpaf(external(program_and_arguments))]
        program: Vec<OsString>,
    },

    /// Show the learned task graph (not implemented yet).
    #[bpaf(command)]
    Graph,

    /// Run one task by its name, once, showing each command and its output live.
    ///
    /// The task named NAME whose kizz.md is the fewest directory levels below the
    /// current directory runs once, with the cache, as a build runs it: no other
    /// task, and no further pass. The words after `--` are its arguments, which its
    /// program reads as `task.args`. Exit status: 0 when the task succeeds, 1 when
    /// it fails, 2 for usage and configuration errors, and 130 when interrupted; a
    /// report that cannot be written makes a run that succeeded exit with 2.
    #[bpaf(command)]
    Run {
        /// Run every command of the task, as if each had `always = True`, and still
        /// record each result.
        #[bpaf(long)]
        no_cache: bool,

        /// Print what `kizz build` prints, with no live output: the task line and
        /// step lines, a failure's block and the warnings when the run ends, and the
        /// final line, `run succeeded`, `run failed` or `run interrupted`. Unlike
        /// the global `kizz --quiet`, written after `run`.
        #[bpaf(long)]
        quiet: bool,

        /// Print the full reason for every command, cached ones included, and how
        /// kizz decided every fetch.
        #[bpaf(long)]
        explain: bool,

        /// Fail the task when it leaves a non-zero exit unchecked: no `expect`, and
        /// no read of `rc` or `signal`.
        #[bpaf(long)]
        fail_unchecked: bool,

        /// Cache commands that made system calls the tracer does not know.
        #[bpaf(long)]
        cache_unknown_syscalls: bool,

        /// Never check upstream for kizz's own fetches (`fetch()` and remote
        /// `load()`): use what the fetch store holds, and ignore `ttl`. It does not
        /// block the network access of commands.
        #[bpaf(long)]
        offline: bool,

        /// Write an observation report of the run's commands to this file, in an
        /// existing directory, once the run ends: each command that ran with its
        /// process tree, each cache hit as cached, and the task program's own
        /// accesses.
        #[bpaf(long, argument("FILE"))]
        output: Option<PathBuf>,

        /// Combine the observations of every process of the report into one set;
        /// needs --output.
        #[bpaf(long)]
        compact: bool,

        /// Write the report as JSON instead of readable text; needs --output.
        #[bpaf(long)]
        json: bool,

        /// The name of the task, which its `name=` option gives.
        #[bpaf(positional("NAME"))]
        name: String,

        /// The task's arguments, after `--`.
        #[bpaf(external(task_arguments))]
        args: Vec<String>,
    },

    /// Build container images (not implemented yet).
    #[bpaf(command)]
    Image,
}

/// The program and its arguments of `kizz execute`: strict positional arguments,
/// which come only after `--`, at least the program.
fn program_and_arguments() -> impl Parser<Vec<OsString>> {
    bpaf::positional::<OsString>("PROGRAM")
        .help(
            "The program to run, after `--`, and its arguments; a name without `/` is looked \
             up in PATH",
        )
        .strict()
        .some("kizz execute needs `--` and then the program to run")
}

/// The arguments of `kizz run`: strict positional arguments, which come only after
/// `--`, so a word after the name without `--` is a usage error that says to put it
/// after `--`; each must be valid UTF-8, because `task.args` holds strings.
fn task_arguments() -> impl Parser<Vec<String>> {
    bpaf::positional::<OsString>("ARGUMENTS")
        .help("The task's arguments, after `--`, which its program reads as `task.args`")
        .strict()
        .many()
        .parse(|words: Vec<OsString>| {
            words
                .into_iter()
                .map(|word| {
                    word.into_string().map_err(|word| {
                        format!(
                            "the argument {} is not valid UTF-8, and `task.args` holds strings",
                            word.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<String>, String>>()
        })
}

/// How `kizz build` schedules tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Bpaf)]
pub enum Execution {
    /// Run one task at a time (the default).
    #[bpaf(long)]
    Sequential,

    /// Run independent tasks in parallel (not implemented yet).
    #[bpaf(long)]
    Parallel,
}

/// The `kizz cache` commands.
#[derive(Debug, Clone, Bpaf)]
pub enum CacheCommand {
    /// Remove entries for files and dependencies that no longer exist.
    #[bpaf(command)]
    Clean,

    /// Wipe the entries under a path, or the whole cache with --all, after
    /// confirmation.
    #[bpaf(command)]
    Reset {
        /// Wipe the whole cache.
        #[bpaf(long)]
        all: bool,

        /// Skip the confirmation.
        #[bpaf(long)]
        yes: bool,

        /// Also delete the recorded files of the mirrors whose records the reset
        /// removes.
        #[bpaf(long)]
        remove_mirrors: bool,

        /// Leave the files of the mirrors whose records the reset removes in place,
        /// untracked.
        #[bpaf(long)]
        keep_mirrors: bool,

        /// Wipe the entries for tasks under this path; the current directory by
        /// default.
        #[bpaf(positional("PATH"))]
        path: Option<PathBuf>,
    },
}

/// Color policy for terminal output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    /// Use color when the output is a terminal that supports it.
    Auto,
    /// Always emit color escape sequences.
    Always,
    /// Never emit color escape sequences.
    Never,
}

impl ColorMode {
    /// Apply the policy to the terminal styling of standard output and standard
    /// error. Under `auto`, both streams follow what the terminal library decides
    /// for standard output, from whether it is a terminal and from `NO_COLOR`,
    /// `CLICOLOR`, `CLICOLOR_FORCE` and `TERM`, so standard error is styled only
    /// when standard output is.
    fn apply(self) {
        let enabled = match self {
            Self::Auto => console::colors_enabled(),
            Self::Always => true,
            Self::Never => false,
        };
        console::set_colors_enabled(enabled);
        console::set_colors_enabled_stderr(enabled);
    }
}

impl fmt::Display for ColorMode {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        })
    }
}

impl FromStr for ColorMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(format!("unsupported color mode: {other}")),
        }
    }
}

/// Unit tests for command-line parsing.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::{ffi::OsString, num::NonZeroUsize, os::unix::ffi::OsStringExt as _, path::PathBuf};

    use super::{CacheCommand, Cli, ColorMode, Command, Execution, USAGE_ERROR, cli};

    /// Parse a command line that must be valid, as [`super::run`] parses it, each
    /// `--quiet` given to the option its place names.
    fn parse(args: &[&str]) -> Cli {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        cli().run_inner(args).unwrap().with_quiet_by_place(&words)
    }

    /// The parser satisfies bpaf's own consistency checks.
    #[test]
    fn parser_invariants_hold() {
        cli().check_invariants(false);
    }

    /// Global options parse, with their defaults.
    #[test]
    fn parses_global_options() {
        let defaults = parse(&["graph"]);
        assert_eq!(defaults.color, ColorMode::Auto);
        assert!(!defaults.quiet && !defaults.no_banner && !defaults.verbose);

        let set = parse(&["--color", "never", "--quiet", "--no-banner", "-v", "graph"]);
        assert_eq!(set.color, ColorMode::Never);
        assert!(set.quiet && set.no_banner && set.verbose);
        assert!(parse(&["--verbose", "run", "lint"]).verbose);
        assert_eq!(
            parse(&["--color", "always", "image"]).color,
            ColorMode::Always
        );
    }

    /// `kizz build` parses its targets and options, and is sequential by default;
    /// `--fail-unchecked` is off unless given.
    #[test]
    fn parses_build() {
        match parse(&["build", "ci+check"]).command {
            Command::Build {
                explain,
                cache_unknown_syscalls,
                fail_unchecked,
                offline,
                json,
                output,
                no_preload,
                no_save_preload,
                max_passes,
                execution,
                targets,
            } => {
                assert!(!no_preload && !no_save_preload && max_passes.is_none());
                assert!(!explain && !cache_unknown_syscalls && !fail_unchecked && !offline);
                assert!(!json && output.is_none());
                assert_eq!(execution, Execution::Sequential);
                assert_eq!(targets.as_deref(), Some("ci+check"));
            },
            other => panic!("expected build, got {other:?}"),
        }
        match parse(&["build", "--explain", "--parallel"]).command {
            Command::Build {
                explain,
                cache_unknown_syscalls,
                fail_unchecked,
                offline,
                json,
                output,
                no_preload,
                no_save_preload,
                max_passes,
                execution,
                targets,
            } => {
                assert!(!no_preload && !no_save_preload && max_passes.is_none());
                assert!(explain && !cache_unknown_syscalls && !fail_unchecked && !offline);
                assert!(!json && output.is_none());
                assert_eq!(execution, Execution::Parallel);
                assert_eq!(targets, None);
            },
            other => panic!("expected build, got {other:?}"),
        }
        match parse(&["build", "--cache-unknown-syscalls", "TARGET"]).command {
            Command::Build {
                explain,
                cache_unknown_syscalls,
                fail_unchecked,
                offline,
                json,
                output,
                no_preload,
                no_save_preload,
                max_passes,
                execution,
                targets,
            } => {
                assert!(!no_preload && !no_save_preload && max_passes.is_none());
                assert!(!explain && cache_unknown_syscalls && !fail_unchecked && !offline);
                assert!(!json && output.is_none());
                assert_eq!(execution, Execution::Sequential);
                assert_eq!(targets.as_deref(), Some("TARGET"));
            },
            other => panic!("expected build, got {other:?}"),
        }
        assert!(matches!(
            parse(&["build", "--sequential", "ci"]).command,
            Command::Build {
                execution: Execution::Sequential,
                ..
            }
        ));
        match parse(&["build", "--json", "--output=out/report.jsonl", "ci"]).command {
            Command::Build {
                explain,
                json,
                output,
                targets,
                ..
            } => {
                assert!(json && !explain);
                assert_eq!(output, Some(PathBuf::from("out/report.jsonl")));
                assert_eq!(targets.as_deref(), Some("ci"));
            },
            other => panic!("expected build, got {other:?}"),
        }
    }

    /// `kizz build --fail-unchecked TARGET` parses, with the option set and every
    /// other option at its default.
    #[test]
    fn parses_build_fail_unchecked() {
        match parse(&["build", "--fail-unchecked", "TARGET"]).command {
            Command::Build {
                explain,
                cache_unknown_syscalls,
                fail_unchecked,
                offline,
                json,
                output,
                no_preload,
                no_save_preload,
                max_passes,
                execution,
                targets,
            } => {
                assert!(!no_preload && !no_save_preload && max_passes.is_none());
                assert!(fail_unchecked && !explain && !cache_unknown_syscalls && !offline);
                assert!(!json && output.is_none());
                assert_eq!(execution, Execution::Sequential);
                assert_eq!(targets.as_deref(), Some("TARGET"));
            },
            other => panic!("expected build, got {other:?}"),
        }
    }

    /// `kizz build --offline ci` and `kizz run --offline name` parse with the
    /// option set and every other option at its default; `kizz execute` has no
    /// `--offline`, so giving it there is a usage error.
    #[test]
    fn parses_offline() {
        match parse(&["build", "--offline", "ci"]).command {
            Command::Build {
                explain,
                cache_unknown_syscalls,
                fail_unchecked,
                offline,
                json,
                output,
                no_preload,
                no_save_preload,
                max_passes,
                execution,
                targets,
            } => {
                assert!(!no_preload && !no_save_preload && max_passes.is_none());
                assert!(offline && !explain && !cache_unknown_syscalls && !fail_unchecked);
                assert!(!json && output.is_none());
                assert_eq!(execution, Execution::Sequential);
                assert_eq!(targets.as_deref(), Some("ci"));
            },
            other => panic!("expected build, got {other:?}"),
        }
        match parse(&["run", "--offline", "name"]).command {
            Command::Run {
                no_cache,
                quiet,
                explain,
                fail_unchecked,
                cache_unknown_syscalls,
                offline,
                output,
                compact,
                json,
                name,
                args,
            } => {
                assert!(offline && !no_cache && !quiet && !explain && !fail_unchecked);
                assert!(!cache_unknown_syscalls && output.is_none() && !compact && !json);
                assert_eq!(name, "name");
                assert_eq!(args, Vec::<String>::new());
            },
            other => panic!("expected run, got {other:?}"),
        }
        for args in [
            &["execute", "--offline", "--output=out.txt", "--", "make"][..],
            &["execute", "--output=out.txt", "--offline", "--", "make"][..],
        ] {
            let failure = cli().run_inner(args).unwrap_err();
            assert_eq!(
                super::parse_failure_status(&failure),
                USAGE_ERROR,
                "{args:?}"
            );
        }
    }

    /// `kizz build --no-preload` and `--no-save-preload` parse, each alone and both
    /// together, and each is off unless given; `kizz run` has neither, so giving
    /// either there is a usage error.
    #[test]
    fn parses_preload_options() {
        for (args, read_off, save_off) in [
            (&["build", "ci"][..], false, false),
            (&["build", "--no-preload", "ci"][..], true, false),
            (&["build", "--no-save-preload", "ci"][..], false, true),
            (
                &["build", "--no-preload", "--no-save-preload", "ci"][..],
                true,
                true,
            ),
        ] {
            match parse(args).command {
                Command::Build {
                    no_preload,
                    no_save_preload,
                    targets,
                    ..
                } => {
                    assert_eq!(
                        (no_preload, no_save_preload),
                        (read_off, save_off),
                        "{args:?}"
                    );
                    assert_eq!(targets.as_deref(), Some("ci"));
                },
                other => panic!("expected build, got {other:?}"),
            }
        }
        for args in [
            &["run", "--no-preload", "lint"][..],
            &["run", "--no-save-preload", "lint"][..],
        ] {
            let failure = cli().run_inner(args).unwrap_err();
            assert_eq!(
                super::parse_failure_status(&failure),
                USAGE_ERROR,
                "{args:?}"
            );
        }
    }

    /// `kizz build --max-passes=N` parses a whole number of at least 1, and is
    /// unset unless given; `0`, a negative number or anything else is a usage
    /// error, and `kizz run` has no such option.
    #[test]
    fn parses_max_passes() {
        for (args, expected) in [
            (&["build", "--max-passes=1", "ci"][..], 1),
            (&["build", "--max-passes=4", "ci"][..], 4),
            (&["build", "--max-passes", "50", "ci"][..], 50),
        ] {
            match parse(args).command {
                Command::Build {
                    max_passes,
                    targets,
                    ..
                } => {
                    assert_eq!(
                        max_passes.map(NonZeroUsize::get),
                        Some(expected),
                        "{args:?}"
                    );
                    assert_eq!(targets.as_deref(), Some("ci"));
                },
                other => panic!("expected build, got {other:?}"),
            }
        }
        for args in [
            &["build", "--max-passes=0", "ci"][..],
            &["build", "--max-passes=-1", "ci"][..],
            &["build", "--max-passes=x", "ci"][..],
            &["build", "--max-passes=", "ci"][..],
            &["run", "--max-passes=4", "lint"][..],
        ] {
            let failure = cli().run_inner(args).unwrap_err();
            assert_eq!(
                super::parse_failure_status(&failure),
                USAGE_ERROR,
                "{args:?}"
            );
        }
    }

    /// `kizz why`, `kizz list`, and the stubs parse.
    #[test]
    fn parses_other_commands() {
        assert!(matches!(parse(&["why"]).command, Command::Why {
            path: None,
            cached: None,
        }));
        match parse(&["why", "sub/dir"]).command {
            Command::Why { path, cached: None } => assert_eq!(path, Some(PathBuf::from("sub/dir"))),
            other => panic!("expected why, got {other:?}"),
        }
        match parse(&["list", "ci"]).command {
            Command::List { targets } => assert_eq!(targets.as_deref(), Some("ci")),
            other => panic!("expected list, got {other:?}"),
        }
        assert!(matches!(parse(&["graph"]).command, Command::Graph));
        assert!(matches!(parse(&["image"]).command, Command::Image));
    }

    /// `kizz run` parses its name, its options and the arguments after `--`, where
    /// words that look like options are arguments of the task; without `--` it has
    /// no arguments, and every option is off unless given, `--output` included;
    /// `--output`, `--compact` and `--json` parse with the others.
    #[test]
    fn parses_run() {
        match parse(&["run", "lint"]).command {
            Command::Run {
                no_cache,
                quiet,
                explain,
                fail_unchecked,
                cache_unknown_syscalls,
                offline,
                output,
                compact,
                json,
                name,
                args,
            } => {
                assert!(!no_cache && !explain && !fail_unchecked && !cache_unknown_syscalls);
                assert!(!offline && !quiet);
                assert!(output.is_none() && !compact && !json);
                assert_eq!(name, "lint");
                assert_eq!(args, Vec::<String>::new());
            },
            other => panic!("expected run, got {other:?}"),
        }
        match parse(&[
            "run",
            "--no-cache",
            "--explain",
            "--fail-unchecked",
            "--cache-unknown-syscalls",
            "--output=report.json",
            "--compact",
            "--json",
            "lint",
            "--",
            "a",
            "--fix",
            "",
        ])
        .command
        {
            Command::Run {
                no_cache,
                quiet,
                explain,
                fail_unchecked,
                cache_unknown_syscalls,
                offline,
                output,
                compact,
                json,
                name,
                args,
            } => {
                assert!(no_cache && explain && fail_unchecked && cache_unknown_syscalls);
                assert!(!offline && !quiet);
                assert_eq!(output, Some(PathBuf::from("report.json")));
                assert!(compact && json);
                assert_eq!(name, "lint");
                assert_eq!(args, ["a", "--fix", ""]);
            },
            other => panic!("expected run, got {other:?}"),
        }
        match parse(&["run", "--output", "r.txt", "lint"]).command {
            Command::Run {
                output,
                compact,
                json,
                ..
            } => {
                assert_eq!(output, Some(PathBuf::from("r.txt")));
                assert!(!compact && !json);
            },
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// `kizz run --quiet` sets the option of `kizz run`, the global `kizz --quiet`
    /// only the global one, and both together set both; after `--`, `--quiet` is
    /// an argument of the task and sets neither.
    #[test]
    fn parses_run_quiet() {
        for (args, global, own, task) in [
            (&["run", "--quiet", "lint"][..], false, true, &[][..]),
            (
                &["--color", "never", "run", "--quiet", "lint"][..],
                false,
                true,
                &[][..],
            ),
            (&["--quiet", "run", "lint"][..], true, false, &[][..]),
            (
                &["--quiet", "run", "--quiet", "lint"][..],
                true,
                true,
                &[][..],
            ),
            (
                &["run", "lint", "--", "--quiet"][..],
                false,
                false,
                &["--quiet"][..],
            ),
        ] {
            let parsed = parse(args);
            assert_eq!(parsed.quiet, global, "{args:?}");
            match parsed.command {
                Command::Run {
                    quiet,
                    name,
                    args: task_args,
                    ..
                } => {
                    assert_eq!(quiet, own, "{args:?}");
                    assert_eq!(name, "lint", "{args:?}");
                    assert_eq!(task_args, task, "{args:?}");
                },
                other => panic!("expected run, got {other:?}"),
            }
        }
    }

    /// A word after the name of `kizz run` without `--` is a usage error that says
    /// to put it after `--`, and an argument that is not valid UTF-8 is a usage
    /// error that says so.
    #[test]
    fn run_arguments_come_after_the_separator_and_are_utf_8() {
        let failure = cli().run_inner(&["run", "lint", "extra"]).unwrap_err();
        assert_eq!(super::parse_failure_status(&failure), USAGE_ERROR);
        let message = failure.unwrap_stderr();
        assert!(message.contains("right side of"), "{message}");
        assert!(message.contains("--"), "{message}");
        let invalid = OsString::from_vec(b"\xff".to_vec());
        let args = [
            OsString::from("run"),
            OsString::from("lint"),
            OsString::from("--"),
            invalid,
        ];
        let failure = cli().run_inner(&args[..]).unwrap_err();
        assert_eq!(super::parse_failure_status(&failure), USAGE_ERROR);
        let message = failure.unwrap_stderr();
        assert!(message.contains("is not valid UTF-8"), "{message}");
    }

    /// `kizz cache clean` and `kizz cache reset` parse with their options, the
    /// mirror options included; both mirror options together parse, and the reset
    /// refuses them as contradicting each other.
    #[test]
    fn parses_cache_commands() {
        assert!(matches!(
            parse(&["cache", "clean"]).command,
            Command::Cache(CacheCommand::Clean)
        ));
        match parse(&["cache", "reset", "--all", "--yes"]).command {
            Command::Cache(CacheCommand::Reset {
                all,
                yes,
                remove_mirrors,
                keep_mirrors,
                path,
            }) => {
                assert!(all && yes && !remove_mirrors && !keep_mirrors);
                assert_eq!(path, None);
            },
            other => panic!("expected cache reset, got {other:?}"),
        }
        match parse(&["cache", "reset", "project"]).command {
            Command::Cache(CacheCommand::Reset { all, yes, path, .. }) => {
                assert!(!all && !yes);
                assert_eq!(path, Some(PathBuf::from("project")));
            },
            other => panic!("expected cache reset, got {other:?}"),
        }
        match parse(&["cache", "reset", "--remove-mirrors", "--keep-mirrors"]).command {
            Command::Cache(CacheCommand::Reset {
                remove_mirrors,
                keep_mirrors,
                ..
            }) => {
                assert!(remove_mirrors && keep_mirrors);
            },
            other => panic!("expected cache reset, got {other:?}"),
        }
    }

    /// `kizz execute` parses `--output`, `--compact` and `--json`, and the program
    /// with its arguments after `--`, where words that look like options are
    /// arguments of the program.
    #[test]
    fn parses_execute() {
        let words =
            |words: &[&str]| -> Vec<OsString> { words.iter().map(OsString::from).collect() };
        match parse(&["execute", "--output=out.txt", "--", "make", "-j8", "--keep"]).command {
            Command::Execute {
                output,
                compact,
                json,
                program,
            } => {
                assert_eq!(output, PathBuf::from("out.txt"));
                assert!(!compact && !json);
                assert_eq!(program, words(&["make", "-j8", "--keep"]));
            },
            other => panic!("expected execute, got {other:?}"),
        }
        match parse(&[
            "--quiet",
            "execute",
            "--compact",
            "--json",
            "--output",
            "r.json",
            "--",
            "sh",
            "-c",
            "echo hi",
        ])
        .command
        {
            Command::Execute {
                output,
                compact,
                json,
                program,
            } => {
                assert_eq!(output, PathBuf::from("r.json"));
                assert!(compact && json);
                assert_eq!(program, words(&["sh", "-c", "echo hi"]));
            },
            other => panic!("expected execute, got {other:?}"),
        }
    }

    /// Invalid command lines fail to parse with the usage-error status.
    #[test]
    fn rejects_invalid_command_lines() {
        for args in [
            &[][..],
            &["nonexistent"][..],
            &["--nonexistent", "graph"][..],
            &["build", "--nonexistent"][..],
            &["build", "--sequential", "--parallel"][..],
            &["--color", "sometimes", "graph"][..],
            &["cache"][..],
            &["cache", "nonexistent"][..],
            &["execute"][..],
            &["execute", "--", "make"][..],
            &["execute", "--output=out.txt"][..],
            &["execute", "--output=out.txt", "make"][..],
            &["execute", "--output=out.txt", "--"][..],
            &["run"][..],
            &["run", "lint", "extra"][..],
        ] {
            let failure = cli().run_inner(args).unwrap_err();
            assert_eq!(
                super::parse_failure_status(&failure),
                USAGE_ERROR,
                "{args:?}"
            );
        }
        for args in [
            &["--help"][..],
            &["--version"][..],
            &["build", "--help"][..],
            &["execute", "--help"][..],
            &["run", "--help"][..],
        ] {
            let failure = cli().run_inner(args).unwrap_err();
            assert_eq!(super::parse_failure_status(&failure), 0, "{args:?}");
        }
    }

    /// Color modes round-trip through their names.
    #[test]
    fn color_modes_round_trip() {
        for mode in [ColorMode::Auto, ColorMode::Always, ColorMode::Never] {
            assert_eq!(mode.to_string().parse::<ColorMode>(), Ok(mode));
        }
        assert!("sometimes".parse::<ColorMode>().is_err());
    }
}
