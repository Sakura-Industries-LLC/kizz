// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the `kizz` command line, which run the built binary.
//!
//! Every run gets an explicit environment that holds only `KIZZ_CACHE_DIR`, set to
//! a temporary directory, and runs in another temporary directory, so no run can
//! reach the real cache or a real project.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, lock and print"
)]

use std::{io, process::Command};

/// A line of the banner that no other output contains.
const BANNER_MARKER: &str = "Copyright (c) 2026, Sakura Industries LLC";

/// The line every scaffolded command prints.
const STUB_MARKER: &str = "This command is parsed but not wired to behavior yet.";

/// The start of every terminal escape sequence.
const ESCAPE: &str = "\u{1b}[";

/// What one run of `kizz` produced.
#[derive(Debug)]
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output, with invalid UTF-8 replaced.
    stdout: String,
    /// Standard error, with invalid UTF-8 replaced.
    stderr: String,
}

/// Run the `kizz` binary with `args` and a temporary cache and working directory.
fn kizz(args: &[&str]) -> io::Result<Run> {
    kizz_with(args, &[])
}

/// Run the `kizz` binary with `args`, a temporary cache and working directory, and
/// the variables `env`, with piped output.
fn kizz_with(
    args: &[&str],
    env: &[(&str, &str)],
) -> io::Result<Run> {
    let cache = tempfile::tempdir()?;
    let work = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .envs(env.iter().copied())
        .current_dir(work.path())
        .output()?;
    Ok(Run {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Every scaffolded command, with the name its scaffold message shows. `kizz build`,
/// `kizz list`, `kizz why`, `kizz cache`, `kizz execute` and `kizz run` are
/// implemented, and their own test files cover them.
const STUBS: [(&[&str], &str); 2] = [(&["graph"], "graph"), (&["image"], "image")];

/// `kizz --help` lists every command and exits with status 0, and the help of the
/// commands with options lists and describes them, `kizz build --fail-unchecked`,
/// every option of `kizz execute` and every option of `kizz run` included.
#[test]
fn help_lists_every_subcommand() {
    let run = kizz(&["--help"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    for command in [
        "build",
        "run",
        "why",
        "list",
        "cache",
        "execute",
        "completions",
        "skill",
    ] {
        assert!(
            run.stdout
                .lines()
                .any(|line| line.trim_start().starts_with(command)),
            "--help does not list {command}: {run:?}"
        );
    }
    for hidden in ["graph", "image"] {
        assert!(
            !run.stdout
                .lines()
                .any(|line| line.trim_start().starts_with(hidden)),
            "--help should hide stub {hidden}: {run:?}"
        );
    }
    for option in ["--color", "--banner", "--verbose", "--version"] {
        assert!(
            run.stdout.contains(option),
            "--help lacks {option}: {run:?}"
        );
    }

    // Bare `kizz` prints help and exits 0.
    let bare = kizz(&[]).unwrap();
    assert_eq!(bare.status, Some(0), "{bare:?}");
    assert!(bare.stdout.contains("build"), "{bare:?}");

    let cache = kizz(&["cache", "--help"]).unwrap();
    assert_eq!(cache.status, Some(0), "{cache:?}");
    assert!(
        cache.stdout.contains("clean")
            && cache.stdout.contains("reset")
            && cache.stdout.contains("optimize"),
        "{cache:?}"
    );

    let build = kizz(&["build", "--help"]).unwrap();
    assert_eq!(build.status, Some(0), "{build:?}");
    for option in [
        "--explain",
        "--cache-unknown-syscalls",
        "--fail-unchecked",
        "TAG",
    ] {
        assert!(
            build.stdout.contains(option),
            "build --help lacks {option}: {build:?}"
        );
    }

    let reset = kizz(&["cache", "reset", "--help"]).unwrap();
    assert_eq!(reset.status, Some(0), "{reset:?}");
    for option in ["--all", "--yes", "PATH"] {
        assert!(
            reset.stdout.contains(option),
            "cache reset --help lacks {option}: {reset:?}"
        );
    }

    let execute = kizz(&["execute", "--help"]).unwrap();
    assert_eq!(execute.status, Some(0), "{execute:?}");
    for option in ["--output", "--compact", "--json", "PROGRAM"] {
        assert!(
            execute.stdout.contains(option),
            "execute --help lacks {option}: {execute:?}"
        );
    }

    let run_help = kizz(&["run", "--help"]).unwrap();
    assert_eq!(run_help.status, Some(0), "{run_help:?}");
    for option in [
        "--no-cache",
        "--quiet",
        "--explain",
        "--fail-unchecked",
        "--cache-unknown-syscalls",
        "--output",
        "--compact",
        "--json",
        "NAME",
        "ARGUMENTS",
    ] {
        assert!(
            run_help.stdout.contains(option),
            "run --help lacks {option}: {run_help:?}"
        );
    }

    for shell in ["bash", "zsh", "fish", "elvish"] {
        let comp = kizz(&["completions", shell]).unwrap();
        assert_eq!(comp.status, Some(0), "{shell}: {comp:?}");
        assert!(!comp.stdout.is_empty(), "{shell}: empty completion script");
    }
}

/// `kizz --version` prints the version and exits with status 0.
#[test]
fn version_exits_successfully() {
    let run = kizz(&["--version"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains(env!("CARGO_PKG_VERSION")), "{run:?}");
}

/// Every command prints its scaffold message and exits with status 2.
#[test]
fn each_subcommand_prints_its_stub_message() {
    for (args, name) in STUBS {
        let run = kizz(args).unwrap();
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(
            run.stdout
                .contains(&format!("command scaffolded: {name}\n")),
            "{args:?}: {run:?}"
        );
        assert!(run.stdout.contains(STUB_MARKER), "{args:?}: {run:?}");
        assert_eq!(run.stderr, "", "{args:?}: {run:?}");
    }
}

/// A scaffold message says that its command was given no target.
#[test]
fn stub_messages_name_no_target() {
    for (args, _) in STUBS {
        let run = kizz(args).unwrap();
        assert!(run.stdout.contains("target: <none>\n"), "{args:?}: {run:?}");
    }
}

/// `kizz build --parallel` fails with the not-implemented error and status 2,
/// without running the build.
#[test]
fn build_parallel_fails_with_not_implemented_error() {
    for args in [
        &["build", "--parallel"][..],
        &["build", "--parallel", "--explain", "ci"][..],
    ] {
        let run = kizz(args).unwrap();
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(
            run.stderr
                .contains("error: parallel execution is not implemented yet"),
            "{args:?}: {run:?}"
        );
        assert!(
            !run.stdout.contains("command scaffolded"),
            "{args:?}: {run:?}"
        );
    }
}

/// Unknown commands and options, invalid option values, conflicting options, and a
/// missing command are usage errors with status 2.
#[test]
fn command_line_errors_exit_with_status_2() {
    for args in [
        &["nonexistent"][..],
        &["--nonexistent", "graph"][..],
        &["build", "--nonexistent"][..],
        &["build", "--sequential", "--parallel"][..],
        &["--color", "sometimes", "graph"][..],
        &["cache"][..],
        &["cache", "nonexistent"][..],
        &["cache", "reset", "--all", "sub"][..],
        &["cache", "optimize", "extra"][..],
        &["cache", "optimize", "--all"][..],
        &["graph", "extra"][..],
        &["skill", "extra"][..],
    ] {
        let run = kizz(args).unwrap();
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert_ne!(run.stderr, "", "{args:?}: {run:?}");
        assert!(
            !run.stdout.contains("command scaffolded"),
            "{args:?}: {run:?}"
        );
    }
}

/// The arguments, the variables and the source named in the error of one case of
/// [`invalid_dns_servers_are_usage_errors`].
type DnsCase = (
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// An invalid DNS server spec is a usage error with status 2 that quotes the spec
/// and names its source, before anything runs: in `--dns-server`, in
/// `KIZZ_DNS_SERVERS`, and in either beside a valid other source, for `kizz build`
/// and `kizz run`. Valid servers of both sources pass the check.
#[test]
fn invalid_dns_servers_are_usage_errors() {
    let cases: [DnsCase; 5] = [
        (
            &["build", "--dns-server", "9.9.9.9.9", "ci"],
            &[],
            "--dns-server",
        ),
        (
            &["build", "ci"],
            &[("KIZZ_DNS_SERVERS", "9.9.9.9.9")],
            "KIZZ_DNS_SERVERS",
        ),
        (
            &["build", "--dns-server", "dot:9.9.9.9", "ci"],
            &[("KIZZ_DNS_SERVERS", "8.8.8.8,9.9.9.9.9")],
            "KIZZ_DNS_SERVERS",
        ),
        (
            &["build", "--dns-server", "9.9.9.9.9", "ci"],
            &[("KIZZ_DNS_SERVERS", "8.8.8.8")],
            "--dns-server",
        ),
        (
            &["run", "--dns-server=8.8.8.8,9.9.9.9.9", "lint"],
            &[],
            "--dns-server",
        ),
    ];
    for (args, env, source) in cases {
        let run = kizz_with(args, env).unwrap();
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(
            run.stderr
                .contains(&format!("invalid DNS server `9.9.9.9.9` in {source}")),
            "{args:?}: {run:?}"
        );
    }
    let run = kizz_with(&["build", "--dns-server", "dot:9.9.9.9", "ci"], &[(
        "KIZZ_DNS_SERVERS",
        "8.8.8.8",
    )])
    .unwrap();
    assert!(!run.stderr.contains("DNS server"), "{run:?}");
}

/// `kizz build --help` and `kizz run --help` list `--dns-server`.
#[test]
fn help_lists_the_dns_server_option() {
    for command in ["build", "run"] {
        let run = kizz(&[command, "--help"]).unwrap();
        assert_eq!(run.status, Some(0), "{command}: {run:?}");
        assert!(
            run.stdout.contains("--dns-server=SPEC"),
            "{command}: {run:?}"
        );
    }
}

/// `kizz why --help` documents `--inline-shell-reasons`, and the completion of
/// `kizz why --inline` offers it.
#[test]
fn why_help_and_completion_know_the_inline_shell_reasons_option() {
    let help = kizz(&["why", "--help"]).unwrap();
    assert_eq!(help.status, Some(0), "{help:?}");
    assert!(help.stdout.contains("--inline-shell-reasons"), "{help:?}");
    assert!(help.stdout.contains("inline_shell_reason"), "{help:?}");
    let completion = kizz(&["--bpaf-complete-rev=1", "why", "--inline"]).unwrap();
    assert!(
        completion.stdout.contains("--inline-shell-reasons"),
        "{completion:?}"
    );
}

/// `kizz skill --help` shows the summary of `kizz skill` and exits with 0, and the
/// completion of `kizz sk` offers `skill`.
#[test]
fn skill_help_and_completion() {
    let help = kizz(&["skill", "--help"]).unwrap();
    assert_eq!(help.status, Some(0), "{help:?}");
    assert!(
        help.stdout.contains("Print the agent skill for kizz"),
        "{help:?}"
    );
    let completion = kizz(&["--bpaf-complete-rev=1", "sk"]).unwrap();
    assert!(
        completion
            .stdout
            .lines()
            .any(|line| line.split_whitespace().next() == Some("skill")),
        "{completion:?}"
    );
}

/// `kizz skill --help` shows `--install` and `--force`, and the completion of
/// `kizz skill --in` offers `--install`.
#[test]
fn skill_help_and_completion_know_the_install_options() {
    let help = kizz(&["skill", "--help"]).unwrap();
    assert_eq!(help.status, Some(0), "{help:?}");
    assert!(help.stdout.contains("--install"), "{help:?}");
    assert!(help.stdout.contains("--force"), "{help:?}");
    let completion = kizz(&["--bpaf-complete-rev=1", "skill", "--in"]).unwrap();
    assert!(completion.stdout.contains("--install"), "{completion:?}");
}

/// `kizz cache optimize` parses with no argument and runs: on an empty cache it says
/// that there is nothing to optimize, creates no database, and exits with status 0.
/// Its help starts with its summary.
#[test]
fn cache_optimize_parses_and_runs_on_an_empty_cache() {
    let cache = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(["--no-banner", "cache", "optimize"])
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .current_dir(work.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "the cache at `{}` is empty; nothing to optimize\n",
            cache.path().display()
        )
    );
    assert!(!cache.path().join("db").exists(), "{output:?}");

    let optimize = kizz(&["cache", "optimize", "--help"]).unwrap();
    assert_eq!(optimize.status, Some(0), "{optimize:?}");
    assert!(
        optimize
            .stdout
            .starts_with("Merge crashed runs' results and compact the cache database."),
        "{optimize:?}"
    );
}

/// The banner is printed only when standard output is a terminal, so piped output
/// never has it: not by default, not with `--color always`, and not for `kizz
/// list` or `kizz why`; `--quiet` and `--no-banner` leave it out too. The
/// terminal case is in `terminal.rs`.
#[test]
fn quiet_and_no_banner_suppress_the_banner() {
    for args in [
        &["graph"][..],
        &["--color", "always", "graph"],
        &["--banner", "graph"],
        &["--no-banner", "graph"],
    ] {
        let run = kizz(args).unwrap();
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(!run.stdout.contains(BANNER_MARKER), "{args:?}: {run:?}");
        assert!(run.stdout.contains(STUB_MARKER), "{args:?}: {run:?}");
    }
    for args in [&["list"][..], &["why"]] {
        let run = kizz(args).unwrap();
        assert!(!run.stdout.contains(BANNER_MARKER), "{args:?}: {run:?}");
        assert!(!run.stderr.contains(BANNER_MARKER), "{args:?}: {run:?}");
    }
}

/// Piped, `--color auto` and `--color never` output has no escape sequences, and
/// `--color always` output is styled, on both standard output and standard error.
/// `NO_COLOR` keeps `--color auto` plain and does not turn `--color always` off;
/// `CLICOLOR_FORCE` styles both streams under `--color auto`, as the test of
/// standard output decides for both.
#[test]
fn color_option_controls_styling() {
    for color in ["never", "auto"] {
        let plain = kizz(&["--color", color, "graph"]).unwrap();
        assert!(plain.stdout.contains(STUB_MARKER), "{plain:?}");
        assert!(!plain.stdout.contains(ESCAPE), "{plain:?}");
        let plain_error = kizz(&["--color", color, "build", "--parallel"]).unwrap();
        assert!(plain_error.stderr.contains("error:"), "{plain_error:?}");
        assert!(!plain_error.stderr.contains(ESCAPE), "{plain_error:?}");
    }

    let styled = kizz(&["--color", "always", "graph"]).unwrap();
    assert!(styled.stdout.contains(ESCAPE), "{styled:?}");
    assert!(!styled.stdout.contains(BANNER_MARKER), "{styled:?}");
    let styled_error = kizz(&["--color", "always", "build", "--parallel"]).unwrap();
    assert!(styled_error.stderr.contains(ESCAPE), "{styled_error:?}");

    let no_color = kizz_with(&["--color", "auto", "graph"], &[("NO_COLOR", "1")]).unwrap();
    assert!(!no_color.stdout.contains(ESCAPE), "{no_color:?}");
    let forced = kizz_with(&["--color", "always", "graph"], &[("NO_COLOR", "1")]).unwrap();
    assert!(forced.stdout.contains(ESCAPE), "{forced:?}");

    for args in [&["graph"][..], &["build", "--parallel"]] {
        let forced = kizz_with(args, &[("CLICOLOR_FORCE", "1")]).unwrap();
        assert!(
            forced.stdout.contains(ESCAPE) || forced.stderr.contains(ESCAPE),
            "{args:?}: {forced:?}"
        );
        let off = kizz_with(args, &[("CLICOLOR_FORCE", "0")]).unwrap();
        assert!(!off.stdout.contains(ESCAPE), "{args:?}: {off:?}");
        assert!(!off.stderr.contains(ESCAPE), "{args:?}: {off:?}");
    }
}
