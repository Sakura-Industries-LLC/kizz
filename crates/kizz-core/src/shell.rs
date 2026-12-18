// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The detection of a shell that `run()` gives an inline script.
//!
//! [`inline_shell`] looks at the argument vector and the `stdin` of one `run()` call
//! and reports whether its program is a shell given an inline script. The rules:
//!
//! * The program is the first argument, after a leading `env` at any path is skipped with
//!   its options (`-i`, `-0`, `-v`, `-u NAME`, `-C DIR`, their long forms, and `--`) and
//!   its `NAME=value` arguments. `env -S` is not unpacked: its program is not known, and
//!   the call is not flagged.
//! * The program is a shell when its base name, at any path, is one of `sh`, `bash`,
//!   `dash`, `zsh`, `ksh`, `mksh`, `ash` or `fish`, or when it is `busybox` followed by
//!   `sh` or `ash`. No other wrapper, such as `nice`, `timeout`, `sudo` or `xargs`, is
//!   looked through.
//! * The shell's options are scanned up to the first operand, `-` or `--`. `-o NAME`, `+o
//!   NAME`, `-O NAME`, `+O NAME`, `--rcfile FILE` and `--init-file FILE` take their
//!   argument, also when the letter is part of a group such as `-eo pipefail`.
//! * An inline script is a `-c` option anywhere among the options, alone or in a group
//!   (`-ec`, `-lc`, `-euxc`); for `fish` also `--command`, `-C` and `--init-command`.
//! * Without `-c`, a `-s` option, or no script operand at all, is an inline script when
//!   `stdin` is text or bytes. A shell that reads a `file` on its standard input runs a
//!   script file, and a shell without `stdin` reads `/dev/null`: neither is flagged.
//! * A call whose options are cut short, such as `sh -o` without the option's argument,
//!   is not flagged.
//!
//! The check is best-effort: it catches the common cases and is not foolproof. It
//! looks only at the `run()` call, never at what the command starts, and it reads
//! nothing from the file system. It is a pure function that never panics.

use std::fmt;

use crate::step::StepStdin;

/// The base names of the programs that are shells.
const SHELLS: [&str; 8] = ["sh", "bash", "dash", "zsh", "ksh", "mksh", "ash", "fish"];

/// The shells that `busybox` runs as its first argument.
const BUSYBOX_SHELLS: [&str; 2] = ["sh", "ash"];

/// The section of the recommended usage that shows the steps that replace an
/// inline shell script; the error for an inline shell without a reason points
/// to it.
pub const INLINE_SHELL_URL: &str = "https://sakura-industries-llc.github.io/kizz/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts";

/// What the error for an inline shell without `inline_shell_reason` says after
/// it names the shell and how the script is given.
pub const INLINE_SHELL_ADVICE: &str = "kizz steps replace inline shell scripts: one `run()` for \
     each command, `stdin=` or files under `tmp/` in place of pipes and `>`, `cwd=` \
     and `env=` in place of `cd` and `export`, and Starlark for conditions and loops, so that \
     each step is cached and explained on its own. Rewrite this call as such steps; see";

/// The end of the error for an inline shell without `inline_shell_reason`, after
/// the URL.
pub const INLINE_SHELL_REASON_ADVICE: &str = "Add `inline_shell_reason=\"...\"` (at least 20 \
     characters, saying why) to this `run()` only if the step cannot be expressed with those \
     alternatives, or if expressing it that way would be clearly worse, such as when the shell \
     itself is what a test checks.";

/// A shell given an inline script, as [`inline_shell`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineShell {
    /// The shell as the error message names it: its base name, such as `bash`, or
    /// `busybox sh`.
    pub shell: String,
    /// How the script is given.
    pub script: InlineScript,
}

/// How a shell is given its inline script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineScript {
    /// A `-c` option, alone or in a group, or `fish`'s `--command`, `-C` or
    /// `--init-command`.
    Command,
    /// A `-s` option, with `stdin` text or bytes.
    StdinOption,
    /// No script operand, with `stdin` text or bytes.
    StandardInput,
}

impl fmt::Display for InlineShell {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let how = match self.script {
            InlineScript::Command => "an inline script given with `-c`",
            InlineScript::StdinOption => "a script on `stdin` given with `-s`",
            InlineScript::StandardInput => "a script on `stdin` and no script file",
        };
        write!(f, "`{}` with {how}", self.shell)
    }
}

/// Whether `argv` with `stdin` runs a shell on an inline script, by the rules of
/// the [module documentation](self).
#[must_use]
pub fn inline_shell(
    argv: &[String],
    stdin: &StepStdin,
) -> Option<InlineShell> {
    let (shell, options) = find_shell(skip_env(argv)?)?;
    let scan = scan_options(&shell, options)?;
    let script = if scan.command {
        InlineScript::Command
    } else {
        if !matches!(stdin, StepStdin::Text(_) | StepStdin::Bytes(_)) {
            return None;
        }
        if scan.stdin_option {
            InlineScript::StdinOption
        } else if scan.operand {
            return None;
        } else {
            InlineScript::StandardInput
        }
    };
    Some(InlineShell { shell, script })
}

/// The base name of a program: what follows its last `/`.
fn base_name(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// The argument vector after a leading `env` with its options and `NAME=value`
/// arguments, or `None` where the program cannot be known.
fn skip_env(argv: &[String]) -> Option<&[String]> {
    let Some((first, mut rest)) = argv.split_first() else {
        return Some(argv);
    };
    if base_name(first) != "env" {
        return Some(argv);
    }
    let mut options = true;
    while let Some((arg, after)) = rest.split_first() {
        let arg = arg.as_str();
        if options && arg.starts_with('-') {
            rest = match arg {
                "--" => {
                    options = false;
                    after
                },
                "-u" | "-C" | "--unset" | "--chdir" => after.get(1..)?,
                _ if arg.starts_with("-S") || arg.starts_with("--split-string") => return None,
                _ => after,
            };
        } else if arg.contains('=') {
            rest = after;
        } else {
            return Some(rest);
        }
    }
    Some(rest)
}

/// The shell's name and its arguments after the program, or `None` when the
/// program is not a shell.
fn find_shell(argv: &[String]) -> Option<(String, &[String])> {
    let (program, rest) = argv.split_first()?;
    let name = base_name(program);
    if name == "busybox" {
        let (applet, rest) = rest.split_first()?;
        let applet = applet.as_str();
        return BUSYBOX_SHELLS
            .contains(&applet)
            .then(|| (format!("busybox {applet}"), rest));
    }
    SHELLS.contains(&name).then(|| (name.to_owned(), rest))
}

/// What the options of a shell say about its script.
#[derive(Debug, Default)]
struct Scan {
    /// A `-c` option, or `fish`'s inline-command options.
    command: bool,
    /// A `-s` option.
    stdin_option: bool,
    /// A script operand follows the options.
    operand: bool,
}

/// Scans the options of `shell` up to the first operand, `-` or `--`; `None` when an
/// option lacks its argument.
fn scan_options(
    shell: &str,
    mut args: &[String],
) -> Option<Scan> {
    let fish = shell == "fish";
    let mut scan = Scan::default();
    while let Some((arg, mut after)) = args.split_first() {
        let arg = arg.as_str();
        if arg == "-" || arg == "--" {
            scan.operand = !after.is_empty();
            return Some(scan);
        }
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            match name {
                "command" | "init-command" if fish => scan.command = true,
                "rcfile" | "init-file" if !long.contains('=') => after = after.get(1..)?,
                _ => {},
            }
        } else if let Some(group) = arg.strip_prefix('-').or_else(|| arg.strip_prefix('+')) {
            if group.is_empty() {
                scan.operand = true;
                return Some(scan);
            }
            let minus = arg.starts_with('-');
            for letter in group.chars() {
                match letter {
                    'c' if minus => scan.command = true,
                    'C' if minus && fish => scan.command = true,
                    's' if minus => scan.stdin_option = true,
                    'o' | 'O' => after = after.get(1..)?,
                    _ => {},
                }
            }
        } else {
            scan.operand = true;
            return Some(scan);
        }
        args = after;
    }
    Some(scan)
}

/// Unit tests of the detection: the table of verdicts and totality.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use kizz_trace::AbsolutePath;

    use super::*;

    /// The kinds of `stdin` the table uses.
    #[derive(Debug, Clone, Copy)]
    enum In {
        None,
        Text,
        Bytes,
        File,
    }

    fn stdin(kind: In) -> StepStdin {
        match kind {
            In::None => StepStdin::None,
            In::Text => StepStdin::Text("echo hi\n".to_owned()),
            In::Bytes => StepStdin::Bytes(b"echo hi\n".to_vec()),
            In::File => AbsolutePath::new("/w/script.sh").map_or(StepStdin::None, StepStdin::File),
        }
    }

    fn argv(command: &str) -> Vec<String> {
        command.split_whitespace().map(str::to_owned).collect()
    }

    /// The inline rows: the command, its `stdin`, the shell's name and how the
    /// script is given.
    const INLINE: &[(&str, In, &str, InlineScript)] = &[
        ("sh -c X", In::None, "sh", InlineScript::Command),
        ("/bin/sh -c X", In::None, "sh", InlineScript::Command),
        ("bash -ec X", In::None, "bash", InlineScript::Command),
        ("bash -lc X", In::None, "bash", InlineScript::Command),
        ("bash -euxc X", In::None, "bash", InlineScript::Command),
        (
            "bash -o pipefail -c X",
            In::None,
            "bash",
            InlineScript::Command,
        ),
        ("bash --norc -c X", In::None, "bash", InlineScript::Command),
        ("dash -c X", In::None, "dash", InlineScript::Command),
        ("zsh -c X", In::None, "zsh", InlineScript::Command),
        ("ksh -c X", In::None, "ksh", InlineScript::Command),
        ("mksh -c X", In::None, "mksh", InlineScript::Command),
        ("ash -c X", In::None, "ash", InlineScript::Command),
        ("fish -c X", In::None, "fish", InlineScript::Command),
        ("fish --command X", In::None, "fish", InlineScript::Command),
        ("fish --command=X", In::None, "fish", InlineScript::Command),
        ("fish -C X", In::None, "fish", InlineScript::Command),
        (
            "fish --init-command X",
            In::None,
            "fish",
            InlineScript::Command,
        ),
        (
            "busybox sh -c X",
            In::None,
            "busybox sh",
            InlineScript::Command,
        ),
        (
            "busybox ash -c X",
            In::None,
            "busybox ash",
            InlineScript::Command,
        ),
        ("env bash -c X", In::None, "bash", InlineScript::Command),
        (
            "/usr/bin/env bash -c X",
            In::None,
            "bash",
            InlineScript::Command,
        ),
        (
            "env -i A=1 B=2 sh -c X",
            In::None,
            "sh",
            InlineScript::Command,
        ),
        ("env -u A sh -c X", In::None, "sh", InlineScript::Command),
        ("env -- A=1 sh -c X", In::None, "sh", InlineScript::Command),
        ("sh -c X arg0 arg1", In::None, "sh", InlineScript::Command),
        (
            "bash -eo pipefail -c X",
            In::None,
            "bash",
            InlineScript::Command,
        ),
        (
            "bash +o posix -c X",
            In::None,
            "bash",
            InlineScript::Command,
        ),
        (
            "bash --rcfile rc -c X",
            In::None,
            "bash",
            InlineScript::Command,
        ),
        ("sh -c X", In::File, "sh", InlineScript::Command),
        ("sh", In::Text, "sh", InlineScript::StandardInput),
        ("sh", In::Bytes, "sh", InlineScript::StandardInput),
        ("bash -s", In::Bytes, "bash", InlineScript::StdinOption),
        ("sh -s arg", In::Text, "sh", InlineScript::StdinOption),
        ("sh -e", In::Text, "sh", InlineScript::StandardInput),
        ("sh --", In::Text, "sh", InlineScript::StandardInput),
    ];

    /// The rows that are not inline: the command and its `stdin`.
    const NOT_INLINE: &[(&str, In)] = &[
        ("sh build/foo.sh", In::None),
        ("sh build/foo.sh", In::Text),
        ("bash -e build/foo.sh -c", In::None),
        ("sh -- script -c", In::None),
        ("sh -- script -c", In::Text),
        ("sh - script -c", In::Text),
        ("sh", In::File),
        ("bash -s", In::File),
        ("sh", In::None),
        ("bash -s", In::None),
        ("bash --version", In::None),
        ("python -c X", In::None),
        ("node -e X", In::None),
        ("cargo -c", In::None),
        ("env A=1 cargo build", In::None),
        ("env -S sh -c X", In::None),
        ("busybox ls -c", In::None),
        ("git -c a=b status", In::None),
        ("./sh-wrapper -c X", In::None),
        ("shellcheck -c x", In::None),
        ("bash-completion -c", In::None),
        ("nice sh -c X", In::None),
        ("bash -o", In::None),
        ("sh -o", In::Text),
        ("bash --rcfile", In::Text),
        ("env -u", In::None),
        ("", In::None),
        ("", In::Text),
        ("env", In::None),
        ("env", In::Text),
        ("busybox", In::None),
        ("busybox", In::Text),
    ];

    #[test]
    fn inline_rows() {
        for &(command, kind, shell, script) in INLINE {
            assert_eq!(
                inline_shell(&argv(command), &stdin(kind)),
                Some(InlineShell {
                    shell: shell.to_owned(),
                    script
                }),
                "{command:?} with {kind:?}",
            );
        }
    }

    #[test]
    fn not_inline_rows() {
        for &(command, kind) in NOT_INLINE {
            assert_eq!(
                inline_shell(&argv(command), &stdin(kind)),
                None,
                "{command:?} with {kind:?}"
            );
        }
    }

    /// Every prefix of every row's arguments, with every kind of `stdin`, returns
    /// without a panic.
    #[test]
    fn total_on_every_prefix() {
        let commands = INLINE
            .iter()
            .map(|row| row.0)
            .chain(NOT_INLINE.iter().map(|row| row.0))
            .chain([
                "-c",
                "--",
                "-",
                "+",
                "env -C",
                "env --chdir=d -",
                "fish --",
                "busybox sh -",
            ]);
        for command in commands {
            let args = argv(command);
            for len in 0..=args.len() {
                let prefix = args.get(..len).unwrap_or_default();
                for kind in [In::None, In::Text, In::Bytes, In::File] {
                    drop(inline_shell(prefix, &stdin(kind)));
                }
            }
        }
    }

    #[test]
    fn display_names_the_shell_and_the_option() {
        let found = inline_shell(&argv("/bin/bash -ec X"), &StepStdin::None);
        assert_eq!(
            found.map(|shell| shell.to_string()),
            Some("`bash` with an inline script given with `-c`".to_owned()),
        );
    }

    /// The advice of the error names the keyword, its minimum and the URL's page and
    /// anchor of the recommended usage.
    #[test]
    fn the_advice_names_the_keyword_and_the_section() {
        assert!(INLINE_SHELL_URL.starts_with("https://"));
        assert!(
            INLINE_SHELL_URL
                .ends_with("/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts")
        );
        assert!(INLINE_SHELL_ADVICE.ends_with("see"));
        assert!(INLINE_SHELL_REASON_ADVICE.contains("inline_shell_reason=\"...\""));
        assert!(INLINE_SHELL_REASON_ADVICE.contains("at least 20"));
        assert!(INLINE_SHELL_REASON_ADVICE.contains("only if"));
    }
}
