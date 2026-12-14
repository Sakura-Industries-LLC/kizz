// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Command-line interface for the `kizz` tool.
//!
//! This module owns parsing, dynamic shell completion wiring, contextual Markdown
//! help (`kizz run <name> --help`, `kizz build <tag...> --help`), and command dispatch.

use std::{ffi::OsString, fmt, num::NonZeroUsize, path::PathBuf, process::ExitCode, str::FromStr};

use bpaf::{Args, Bpaf, ParseFailure, Parser};

#[cfg(debug_assertions)]
use crate::environment::TEST_FAULT;
use crate::{complete, help, ui};

/// The exit status for usage and configuration errors, and for scaffolded commands.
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
    /// Color policy for terminal output (auto, always, never).
    #[bpaf(external(color_option))]
    pub color: ColorMode,

    /// Show the startup banner.
    #[bpaf(long)]
    pub banner: bool,

    /// Suppress the startup banner (default).
    #[bpaf(long, hide)]
    pub no_banner: bool,

    /// Print extra detail (cached steps, environment values, full output).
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
        let records_only = matches!(self.command, Command::Build { json: true, .. });
        let completions = matches!(self.command, Command::Completions { .. });
        if records_only {
            ui::records_only();
        }
        catch_overflows(execute);
        if self.banner
            && !self.no_banner
            && !execute
            && !records_only
            && !completions
            && ui::stdout_is_terminal()
        {
            ui::print_banner();
        }

        match self.command {
            command @ Command::Build { .. } => build(command, self.verbose),
            Command::Why { target, cached } => {
                crate::why::run(
                    target.as_deref().map(std::path::Path::new),
                    cached,
                    self.verbose,
                )
            },
            Command::List { raw, tags } => crate::list::run(&tags, raw),
            Command::Cache(CacheCommand::Clean) => crate::cache::clean(),
            Command::Cache(CacheCommand::Optimize) => crate::cache::optimize(),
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
                let Some(name) = name else {
                    return help::list_runnable();
                };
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
            Command::Completions { shell } => emit_completions(shell),
            Command::Graph => stub("graph", "Show the learned task graph.", None),
            Command::Image => stub("image", "Build container images.", None),
        }
    }
}

/// Emit shell completion script for `shell`.
fn emit_completions(shell: complete::Shell) -> ExitCode {
    ui::print_text(shell.script());
    ExitCode::SUCCESS
}

/// Run `kizz build` from a [`Command::Build`].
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
            tags,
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
                &tags,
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
        | Command::Completions { .. }
        | Command::Image => ExitCode::from(USAGE_ERROR),
    }
}

/// Install kizz's stack-overflow handler.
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

/// Fault outside every stack guard when [`TEST_FAULT`] is set (debug builds only).
#[cfg(debug_assertions)]
fn fault_on_request() {
    if std::env::var_os(TEST_FAULT).is_some() {
        kizz_threads::overflow::fault_outside_guards();
    }
}

/// Print the scaffold message of a hidden stub command and return usage-error status.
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
pub fn run() -> ExitCode {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Bare `kizz` prints concise help and exits 0.
    if words.is_empty() {
        return match cli().run_inner(&["--help"]) {
            Err(failure) => {
                ui::print_parse_failure(&failure);
                ExitCode::SUCCESS
            },
            Ok(_) => ExitCode::SUCCESS,
        };
    }

    // Intercept `kizz run <name> --help` and `kizz build <tag...> --help` before `bpaf`
    // consumes `--help`, so users get console-rendered Markdown documentation.
    if let Some(code) = try_contextual_help(&words) {
        return code;
    }

    match cli().run_inner(Args::current_args()) {
        Ok(parsed) => parsed.exec(),
        Err(failure) => {
            let status = parse_failure_status(&failure);
            ui::print_parse_failure(&failure);
            ExitCode::from(status)
        },
    }
}

/// Check if `words` is `kizz run <name> --help` or `kizz build <tag...> --help` (with
/// `-h` or `--help` before `--`) and render the Markdown documentation if so.
fn try_contextual_help(words: &[OsString]) -> Option<ExitCode> {
    let mut color = ColorMode::Auto;
    let mut has_help = false;
    let mut cmd: Option<&str> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut iter = words.iter();
    while let Some(raw) = iter.next() {
        let word = raw.to_str()?;
        if word == "--" {
            break;
        }
        if word == "-h" || word == "--help" {
            has_help = true;
            continue;
        }
        if word == "--color" {
            if let Some(val) = iter.next().and_then(|v| v.to_str()) {
                color = val.parse().unwrap_or(ColorMode::Auto);
            }
            continue;
        }
        if let Some(val) = word.strip_prefix("--color=") {
            color = val.parse().unwrap_or(ColorMode::Auto);
            continue;
        }
        if word.starts_with('-') {
            if matches!(word, "--output" | "--max-passes") {
                let _ = iter.next();
            }
            continue;
        }
        if cmd.is_none() {
            cmd = Some(word);
        } else {
            positionals.push(word.to_owned());
        }
    }

    if !has_help || positionals.is_empty() {
        return None;
    }

    match cmd {
        Some("run") if positionals.len() == 1 => {
            color.apply();
            positionals.first().map(|name| help::run_task_help(name))
        },
        Some("build") => {
            color.apply();
            Some(help::build_tag_help(&positionals))
        },
        _ => None,
    }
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
    /// Build tasks matching one or more tags (e.g. `kizz build fix ci`).
    #[bpaf(command)]
    Build {
        /// Print full cache and fetch decisions for every command.
        #[bpaf(long)]
        explain: bool,

        /// Cache commands that made system calls the tracer does not recognize.
        #[bpaf(long)]
        cache_unknown_syscalls: bool,

        /// Fail tasks that leave a non-zero command exit unchecked.
        #[bpaf(long)]
        fail_unchecked: bool,

        /// Use only cached fetches and remote modules; never contact upstream.
        #[bpaf(long)]
        offline: bool,

        /// Emit build records as JSON Lines on stdout instead of text.
        #[bpaf(long)]
        json: bool,

        /// Write JSON Lines build records to FILE when the build finishes.
        #[bpaf(long, argument("FILE"))]
        output: Option<PathBuf>,

        /// Ignore `.kizz.json` when ordering tasks.
        #[bpaf(long)]
        no_preload: bool,

        /// Do not write or update `.kizz.json` (recommended in CI).
        #[bpaf(long)]
        no_save_preload: bool,

        /// Maximum number of build passes before failing as unsettled (at least 1).
        #[bpaf(long, argument("N"))]
        max_passes: Option<NonZeroUsize>,

        /// How tasks are scheduled.
        #[bpaf(external(execution), fallback(Execution::Sequential))]
        execution: Execution,

        /// One or more build tags (e.g. `fix ci`). Pass `--help` after a tag for its
        /// docs.
        #[bpaf(external(build_tags))]
        tags: Vec<String>,
    },

    /// Run one runnable task by name, streaming its output live.
    #[bpaf(command)]
    Run {
        /// Re-run every command of the task without using cache hits.
        #[bpaf(long)]
        no_cache: bool,

        /// Suppress live output and print compact build-style progress instead.
        #[bpaf(long)]
        quiet: bool,

        /// Print full cache and fetch decisions for every command.
        #[bpaf(long)]
        explain: bool,

        /// Fail the task if it leaves a non-zero command exit unchecked.
        #[bpaf(long)]
        fail_unchecked: bool,

        /// Cache commands that made system calls the tracer does not recognize.
        #[bpaf(long)]
        cache_unknown_syscalls: bool,

        /// Use only cached fetches and remote modules; never contact upstream.
        #[bpaf(long)]
        offline: bool,

        /// Write a traced observation report of the run to FILE.
        #[bpaf(long, argument("FILE"))]
        output: Option<PathBuf>,

        /// Combine observations across processes into one set (requires --output).
        #[bpaf(long)]
        compact: bool,

        /// Write the observation report as JSON (requires --output).
        #[bpaf(long)]
        json: bool,

        /// Task name (omit to list runnable tasks; pass `--help` after it for task docs).
        #[bpaf(external(run_name))]
        name: Option<String>,

        /// Task arguments passed after `--` (available as `task.args`).
        #[bpaf(external(task_arguments))]
        args: Vec<String>,
    },

    /// Explain why commands ran or were cached in the most recent build.
    #[bpaf(command)]
    Why {
        /// Filter to fully cached tasks (`true`) or tasks that ran (`false`).
        #[bpaf(long, argument("true|false"))]
        cached: Option<bool>,

        /// Task name (`<name>` or `<subdir>/<name>`), directory, or `kizz.md:<line>`.
        #[bpaf(external(why_target))]
        target: Option<String>,
    },

    /// List runnable tasks and build tags with their documentation summaries.
    #[bpaf(command)]
    List {
        /// Show raw file, line, tags, and options for every task.
        #[bpaf(long)]
        raw: bool,

        /// Filter to tasks carrying any of these tags.
        #[bpaf(external(list_tags))]
        tags: Vec<String>,
    },

    /// Clean up, reset or optimize the shared build cache.
    #[bpaf(command)]
    Cache(#[bpaf(external(cache_command))] CacheCommand),

    /// Trace any command's process tree and write a file-access report.
    #[bpaf(command)]
    Execute {
        /// Write the observation report to FILE (required).
        #[bpaf(long, argument("FILE"))]
        output: PathBuf,

        /// Combine observations across all processes into one set.
        #[bpaf(long)]
        compact: bool,

        /// Write the observation report as JSON instead of text.
        #[bpaf(long)]
        json: bool,

        /// Program and arguments, passed after `--`.
        #[bpaf(external(program_and_arguments))]
        program: Vec<OsString>,
    },

    /// Print shell tab-completion setup script (bash, zsh, fish, elvish).
    #[bpaf(command)]
    Completions {
        /// Target shell (`bash`, `zsh`, `fish`, or `elvish`).
        #[bpaf(external(completion_shell))]
        shell: complete::Shell,
    },

    /// Show the learned task graph (not implemented yet).
    #[bpaf(command, hide)]
    Graph,

    /// Build container images (not implemented yet).
    #[bpaf(command, hide)]
    Image,
}

/// `--color <auto|always|never>` with dynamic completion.
fn color_option() -> impl Parser<ColorMode> {
    bpaf::long("color")
        .help("Color policy for terminal output (auto, always, never).")
        .argument::<String>("auto|always|never")
        .complete(complete::color_modes)
        .parse(|value| value.parse::<ColorMode>())
        .fallback(ColorMode::Auto)
}

/// Build tags for `kizz build` with dynamic completion.
fn build_tags() -> impl Parser<Vec<String>> {
    bpaf::positional::<String>("TAG")
        .help("One or more build tags (e.g. `fix ci`). Pass `--help` after a tag for its docs.")
        .complete(complete::tags)
        .many()
}

/// Optional runnable task name for `kizz run` with dynamic completion.
fn run_name() -> impl Parser<Option<String>> {
    bpaf::positional::<String>("NAME")
        .help("Task name (omit to list runnable tasks; pass `--help` after it for task docs).")
        .complete(complete::runnable_tasks)
        .optional()
}

/// Optional target for `kizz why` with dynamic completion.
fn why_target() -> impl Parser<Option<String>> {
    bpaf::positional::<String>("TARGET")
        .help("Task name (`<name>` or `<subdir>/<name>`), directory, or `kizz.md:<line>`.")
        .complete(complete::why_targets)
        .optional()
}

/// Optional tag filters for `kizz list` with dynamic completion.
fn list_tags() -> impl Parser<Vec<String>> {
    bpaf::positional::<String>("TAG")
        .help("Filter to tasks carrying any of these tags.")
        .complete(complete::tags)
        .many()
}

/// Target shell for `kizz completions` with dynamic completion.
fn completion_shell() -> impl Parser<complete::Shell> {
    bpaf::positional::<String>("SHELL")
        .help("Target shell (`bash`, `zsh`, `fish`, or `elvish`).")
        .complete(complete::shells)
        .parse(|value| value.parse::<complete::Shell>())
}

/// Optional path for `kizz cache reset` with dynamic completion.
fn reset_path() -> impl Parser<Option<PathBuf>> {
    bpaf::positional::<String>("PATH")
        .help("Directory to reset (current directory by default).")
        .complete(complete::paths)
        .map(PathBuf::from)
        .optional()
}

/// The program and its arguments of `kizz execute`, strictly after `--`.
fn program_and_arguments() -> impl Parser<Vec<OsString>> {
    bpaf::positional::<OsString>("PROGRAM")
        .help("Program and arguments, passed after `--`")
        .strict()
        .some("kizz execute needs `--` and then the program to run")
}

/// The arguments of `kizz run`, strictly after `--`.
fn task_arguments() -> impl Parser<Vec<String>> {
    bpaf::positional::<OsString>("ARGUMENTS")
        .help("Task arguments, passed after `--` (read as `task.args`)")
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
    /// Run one task at a time (default).
    #[bpaf(long, hide)]
    Sequential,

    /// Run independent tasks in parallel (not implemented yet).
    #[bpaf(long, hide)]
    Parallel,
}

/// The `kizz cache` commands.
#[derive(Debug, Clone, Bpaf)]
pub enum CacheCommand {
    /// Remove cache entries for files that no longer exist.
    #[bpaf(command)]
    Clean,

    /// Wipe cache entries under a path, or the whole cache with `--all`.
    #[bpaf(command)]
    Reset {
        /// Wipe the entire cache.
        #[bpaf(long)]
        all: bool,

        /// Skip confirmation prompt.
        #[bpaf(long)]
        yes: bool,

        /// Delete recorded files of removed mirrors.
        #[bpaf(long)]
        remove_mirrors: bool,

        /// Leave recorded mirror files in place, untracked.
        #[bpaf(long)]
        keep_mirrors: bool,

        /// Directory to reset (current directory by default).
        #[bpaf(external(reset_path))]
        path: Option<PathBuf>,
    },

    /// Merge crashed runs' results and compact the cache database.
    #[bpaf(command)]
    Optimize,
}

/// Color policy for terminal output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    /// Use color when writing to a terminal that supports it.
    Auto,
    /// Always emit color escape sequences.
    Always,
    /// Never emit color escape sequences.
    Never,
}

impl ColorMode {
    /// Apply the policy to both stdout and stderr.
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
    use std::path::PathBuf;

    use super::{Cli, ColorMode, Command, Execution, cli};
    use crate::complete::Shell;

    /// Parse a command line that must be valid.
    fn parse(args: &[&str]) -> Cli {
        cli().run_inner(args).unwrap()
    }

    /// The parser satisfies bpaf's own consistency checks.
    #[test]
    fn parser_invariants_hold() {
        cli().check_invariants(false);
    }

    /// Global options parse with their defaults.
    #[test]
    fn parses_global_options() {
        let defaults = parse(&["list"]);
        assert_eq!(defaults.color, ColorMode::Auto);
        assert!(!defaults.banner && !defaults.verbose);

        let set = parse(&["--color", "never", "--banner", "-v", "list"]);
        assert_eq!(set.color, ColorMode::Never);
        assert!(set.banner && set.verbose);
    }

    /// `kizz build` parses multiple space-separated tags and options.
    #[test]
    fn parses_build() {
        match parse(&["build", "fix", "ci"]).command {
            Command::Build {
                tags, execution, ..
            } => {
                assert_eq!(tags, vec!["fix", "ci"]);
                assert_eq!(execution, Execution::Sequential);
            },
            other => panic!("expected build, got {other:?}"),
        }
        match parse(&["build", "--json", "--output=out/report.jsonl", "ci"]).command {
            Command::Build {
                json, output, tags, ..
            } => {
                assert!(json);
                assert_eq!(output, Some(PathBuf::from("out/report.jsonl")));
                assert_eq!(tags, vec!["ci"]);
            },
            other => panic!("expected build, got {other:?}"),
        }
    }

    /// `kizz run` accepts optional task name, `--quiet`, and arguments after `--`.
    #[test]
    fn parses_run() {
        match parse(&["run"]).command {
            Command::Run { name, args, .. } => {
                assert_eq!(name, None);
                assert_eq!(args, Vec::<String>::new());
            },
            other => panic!("expected run, got {other:?}"),
        }
        match parse(&["run", "--quiet", "greet", "--", "world"]).command {
            Command::Run {
                quiet, name, args, ..
            } => {
                assert!(quiet);
                assert_eq!(name.as_deref(), Some("greet"));
                assert_eq!(args, vec!["world"]);
            },
            other => panic!("expected run, got {other:?}"),
        }
    }

    /// `kizz completions` parses supported shells.
    #[test]
    fn parses_completions() {
        match parse(&["completions", "zsh"]).command {
            Command::Completions { shell } => assert_eq!(shell, Shell::Zsh),
            other => panic!("expected completions, got {other:?}"),
        }
    }
}
