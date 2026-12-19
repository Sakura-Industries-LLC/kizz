// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Command-line interface for the `kizz` tool.
//!
//! This module owns parsing, dynamic shell completion wiring, contextual Markdown
//! help (`kizz run <name> --help`, `kizz build <tag...> --help`), and command dispatch.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt,
    num::NonZeroUsize,
    path::PathBuf,
    process::ExitCode,
    str::FromStr,
    sync::Arc,
};

use bpaf::{Args, Bpaf, ParseFailure, Parser};
use kizz_resolve::{DnsServer, DnsServerError};

#[cfg(debug_assertions)]
use crate::environment::{TEST_FAULT, TEST_RESOLV_CONF};
use crate::{
    complete,
    environment::DNS_SERVERS,
    help,
    resolvers::{NoResolvers, ResolverSet, Resolvers},
    ui,
};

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
    /// Run the selected command and return the process exit status; `resolvers` is
    /// the set of resolvers of the engine of `kizz build` and `kizz run`.
    pub fn exec(
        self,
        resolvers: Arc<dyn ResolverSet>,
    ) -> ExitCode {
        self.color.apply();
        let execute = matches!(self.command, Command::Execute { .. });
        let records_only = matches!(self.command, Command::Build { json: true, .. });
        let plain_text = matches!(
            self.command,
            Command::Completions { .. } | Command::Skill { .. }
        );
        if records_only {
            ui::records_only();
        }
        catch_overflows(execute);
        if self.banner
            && !self.no_banner
            && !execute
            && !records_only
            && !plain_text
            && ui::stdout_is_terminal()
        {
            ui::print_banner();
        }

        match self.command {
            command @ Command::Build { .. } => build(command, self.verbose, resolvers),
            command @ Command::Why { .. } => why(command, self.verbose),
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
                crate::execute::run(
                    crate::execute::Options {
                        output,
                        compact,
                        json,
                        program,
                    },
                    &*resolvers,
                )
            },
            Command::Run {
                no_cache,
                quiet,
                explain,
                fail_unchecked,
                cache_unknown_syscalls,
                offline,
                dns_server: _,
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
                            resolvers,
                        },
                    },
                })
            },
            Command::Completions { shell } => emit_completions(shell),
            Command::Skill { install, force } => crate::skill::run(install.as_deref(), force),
            Command::Graph => stub("graph", "Show the learned task graph.", None),
            Command::Image => stub("image", "Build container images.", None),
        }
    }
}

/// The option that names extra DNS servers.
const DNS_SERVER_OPTION: &str = "--dns-server";

/// The set of resolvers of `command` when it is `kizz build` or `kizz run`, from its
/// `--dns-server` values and kizz's `KIZZ_DNS_SERVERS`, or, for `kizz execute`, the
/// set of the system alone, whose nameservers and DNS endpoints intercept the
/// command's DNS; else none.
///
/// # Errors
///
/// The usage error of an invalid spec in either source.
fn command_resolvers(command: &Command) -> Result<Option<Resolvers>, String> {
    let resolvers = match command {
        Command::Build { dns_server, .. } | Command::Run { dns_server, .. } => {
            let variable = std::env::var_os(DNS_SERVERS);
            let servers = dns_servers(dns_server, variable.as_deref())?;
            // The TLS of an extra server reads only the trusted certificates of the
            // caller environment.
            let mut environment = BTreeMap::new();
            if let Ok(file) = std::env::var(kizz_fetch_net::SSL_CERT_FILE) {
                environment.insert(kizz_fetch_net::SSL_CERT_FILE.to_owned(), file);
            }
            if let Ok(dir) = std::env::var(kizz_fetch_net::SSL_CERT_DIR) {
                environment.insert(kizz_fetch_net::SSL_CERT_DIR.to_owned(), dir);
            }
            Resolvers::new(servers, environment)
        },
        // `kizz execute` takes no extra server.
        Command::Execute { .. } => Resolvers::new(Vec::new(), BTreeMap::new()),
        Command::Why { .. }
        | Command::List { .. }
        | Command::Cache(_)
        | Command::Completions { .. }
        | Command::Skill { .. }
        | Command::Graph
        | Command::Image => return Ok(None),
    };
    #[cfg(debug_assertions)]
    let resolvers = match test_resolv_conf() {
        Some((port, file)) => resolvers.with_test_system(file, port),
        None => resolvers,
    };
    Ok(Some(resolvers))
}

/// The port and the file of [`TEST_RESOLV_CONF`], `PORT:FILE`, when it is set and
/// valid (debug builds only); a value that is not a port, a colon and a file is
/// ignored.
#[cfg(debug_assertions)]
fn test_resolv_conf() -> Option<(u16, PathBuf)> {
    let value = std::env::var_os(TEST_RESOLV_CONF)?;
    let (port, file) = value.to_str()?.split_once(':')?;
    let port = port.parse().ok()?;
    (!file.is_empty()).then(|| (port, PathBuf::from(file)))
}

/// The extra DNS servers of the `--dns-server` values `option` and of the value
/// `variable` of `KIZZ_DNS_SERVERS`, each a comma list: the union of both sources,
/// the variable's first, each server once, in order. Neither source replaces the
/// other, and the system resolver, which is always used, is not among them.
///
/// # Errors
///
/// A message that quotes the first invalid spec and names its source, the option's
/// first; a variable that is not UTF-8 is an error too.
fn dns_servers(
    option: &[String],
    variable: Option<&OsStr>,
) -> Result<Vec<DnsServer>, String> {
    let invalid = |source: &'static str| {
        move |error: DnsServerError| {
            format!(
                "invalid DNS server `{}` in {source}: {}",
                error.spec, error.problem
            )
        }
    };
    let mut from_option = Vec::new();
    for value in option {
        from_option.extend(DnsServer::parse_list(value).map_err(invalid(DNS_SERVER_OPTION))?);
    }
    let from_variable = match variable {
        None => Vec::new(),
        Some(value) => {
            let text = value
                .to_str()
                .ok_or_else(|| format!("{DNS_SERVERS} is not valid UTF-8"))?;
            DnsServer::parse_list(text).map_err(invalid(DNS_SERVERS))?
        },
    };
    let mut servers: Vec<DnsServer> = Vec::new();
    for server in from_variable.into_iter().chain(from_option) {
        if !servers.contains(&server) {
            servers.push(server);
        }
    }
    Ok(servers)
}

/// Emit shell completion script for `shell`.
fn emit_completions(shell: complete::Shell) -> ExitCode {
    ui::print_text(shell.script());
    ExitCode::SUCCESS
}

/// Run `kizz why` from a [`Command::Why`].
fn why(
    command: Command,
    verbose: bool,
) -> ExitCode {
    let Command::Why {
        target,
        cached,
        inline_shell_reasons,
    } = command
    else {
        return ExitCode::from(USAGE_ERROR);
    };
    crate::why::run(
        target.as_deref().map(std::path::Path::new),
        cached,
        inline_shell_reasons,
        verbose,
    )
}

/// Run `kizz build` from a [`Command::Build`].
fn build(
    command: Command,
    verbose: bool,
    resolvers: Arc<dyn ResolverSet>,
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
                        resolvers,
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
        | Command::Skill { .. }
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
        Ok(parsed) => {
            // The extra DNS servers are checked before anything runs; the set of
            // resolvers goes to the command's engine, and starts nothing until the
            // engine asks for it. A command without a set gets an empty one.
            let resolvers: Arc<dyn ResolverSet> = match command_resolvers(&parsed.command) {
                Ok(Some(resolvers)) => Arc::new(resolvers),
                Ok(None) => Arc::new(NoResolvers),
                Err(message) => {
                    parsed.color.apply();
                    ui::print_error(&message);
                    return ExitCode::from(USAGE_ERROR);
                },
            };
            parsed.exec(resolvers)
        },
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
            if matches!(word, "--output" | "--max-passes" | DNS_SERVER_OPTION) {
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

        /// Add DNS servers for kizz's own lookups to the system resolver (repeatable,
        /// comma lists).
        #[bpaf(long("dns-server"), argument("SPEC"), many)]
        dns_server: Vec<String>,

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

        /// Add DNS servers for kizz's own lookups to the system resolver (repeatable,
        /// comma lists).
        #[bpaf(long("dns-server"), argument("SPEC"), many)]
        dns_server: Vec<String>,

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

        /// List the steps that gave an `inline_shell_reason`, with their reasons.
        #[bpaf(long)]
        inline_shell_reasons: bool,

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

    /// Print the agent skill for kizz, a guide to writing `kizz.md` and using kizz.
    #[bpaf(command)]
    Skill {
        /// Write a stub skill, which tells agents to run `kizz skill`, to
        /// DIR/kizz/SKILL.md.
        #[bpaf(external(skill_install))]
        install: Option<PathBuf>,

        /// Overwrite a DIR/kizz/SKILL.md that is not the stub (requires --install).
        #[bpaf(long)]
        force: bool,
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

/// Optional skills directory for `kizz skill --install` with dynamic completion.
fn skill_install() -> impl Parser<Option<PathBuf>> {
    bpaf::long("install")
        .help("Write a stub skill, which tells agents to run `kizz skill`, to DIR/kizz/SKILL.md.")
        .argument::<String>("DIR")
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
    use std::{ffi::OsStr, path::PathBuf};

    use kizz_resolve::DnsServer;

    use super::{Cli, ColorMode, Command, Execution, cli, dns_servers};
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

    /// The `--dns-server` values of a parsed `kizz build` or `kizz run`.
    fn dns_values(args: &[&str]) -> Vec<String> {
        match parse(args).command {
            Command::Build { dns_server, .. } | Command::Run { dns_server, .. } => dns_server,
            other => panic!("expected build or run, got {other:?}"),
        }
    }

    /// The servers of the valid specs `specs`.
    fn servers(specs: &[&str]) -> Vec<DnsServer> {
        specs
            .iter()
            .map(|spec| DnsServer::parse(spec).unwrap())
            .collect()
    }

    /// The union of the option values `option` and the variable `variable`.
    fn union(
        option: &[&str],
        variable: Option<&str>,
    ) -> Result<Vec<DnsServer>, String> {
        let option: Vec<String> = option.iter().map(|value| (*value).to_owned()).collect();
        dns_servers(&option, variable.map(OsStr::new))
    }

    /// `--dns-server` is repeatable on `kizz build` and `kizz run`, each value a comma
    /// list, and absent by default.
    #[test]
    fn parses_repeated_dns_servers() {
        assert_eq!(dns_values(&["build", "ci"]), Vec::<String>::new());
        assert_eq!(dns_values(&["run", "lint"]), Vec::<String>::new());
        let values = dns_values(&[
            "build",
            "--dns-server",
            "8.8.8.8,dot:9.9.9.9",
            "--dns-server=doh:1.1.1.1",
            "ci",
        ]);
        assert_eq!(values, ["8.8.8.8,dot:9.9.9.9", "doh:1.1.1.1"]);
        assert_eq!(
            union(&["8.8.8.8,dot:9.9.9.9", "doh:1.1.1.1"], None),
            Ok(servers(&["8.8.8.8", "dot:9.9.9.9", "doh:1.1.1.1"]))
        );
        let values = dns_values(&["run", "--dns-server", "tcp:8.8.4.4", "lint"]);
        assert_eq!(values, ["tcp:8.8.4.4"]);
    }

    /// The servers are the union of the variable's and the option's, each once: only
    /// one source, both, and a server that both name.
    #[test]
    fn the_option_and_the_variable_add_up() {
        assert_eq!(union(&[], None), Ok(Vec::new()));
        assert_eq!(union(&["dot:9.9.9.9"], None), Ok(servers(&["dot:9.9.9.9"])));
        assert_eq!(
            union(&[], Some("8.8.8.8,doh:1.1.1.1")),
            Ok(servers(&["8.8.8.8", "doh:1.1.1.1"]))
        );
        assert_eq!(
            union(&["dot:9.9.9.9"], Some("8.8.8.8")),
            Ok(servers(&["8.8.8.8", "dot:9.9.9.9"]))
        );
        assert_eq!(
            union(
                &["8.8.8.8,dot:9.9.9.9", "8.8.8.8:53"],
                Some("dot:9.9.9.9,8.8.8.8")
            ),
            Ok(servers(&["dot:9.9.9.9", "8.8.8.8"]))
        );
        assert_eq!(union(&[], Some("")), Ok(Vec::new()));
    }

    /// An invalid spec of either source is an error that quotes it and names its
    /// source, alone and beside a valid other source.
    #[test]
    fn an_invalid_spec_of_either_source_fails() {
        for (option, variable, source) in [
            (&["9.9.9.9.9"][..], None, "--dns-server"),
            (&["8.8.8.8,9.9.9.9.9"][..], Some("1.1.1.1"), "--dns-server"),
            (&[][..], Some("9.9.9.9.9"), "KIZZ_DNS_SERVERS"),
            (
                &["dot:9.9.9.9"][..],
                Some("8.8.8.8,9.9.9.9.9"),
                "KIZZ_DNS_SERVERS",
            ),
        ] {
            let message = union(option, variable).unwrap_err();
            assert!(message.contains("`9.9.9.9.9`"), "{message}");
            assert!(message.contains(source), "{message}");
        }
        let message = union(&["8.8.8.8,"], None).unwrap_err();
        assert!(message.contains("--dns-server"), "{message}");
    }
}
