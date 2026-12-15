// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Terminal output helpers for the `kizz` command.
//!
//! Every line that kizz prints goes through [`out`] or [`err`], which write to the
//! locked standard output or standard error with `Write::write_fmt` and flush it.
//! The `print!` family of macros panics when a write fails, as it does on a closed
//! pipe such as `kizz list | head -1`, because Rust ignores `SIGPIPE`; a write or a
//! flush that fails here is dropped instead, and kizz goes on: it fails no step,
//! task or command for it, and its exit status is the one that its work gives
//! ("Kizz never panics"). The lines that task programs print and the help and
//! errors of the command line go the same way.
//!
//! Terminal handling ("Terminal handling"): a [`Screen`] says whether standard
//! output is a terminal, how wide it is, and whether lines are styled; the
//! functions that build styled lines, [`progress_text`], [`final_text`],
//! [`warning_text`], [`failure_header_text`] and [`status_text`], take it as a
//! value, so their tests need no terminal. Unstyled and not on a terminal, a line
//! is the plain line of [`kizz_core::progress`], byte for byte. On a terminal, the
//! time field of a progress line and of the final line is right-aligned to the
//! width, with at least two spaces before it. The live status line,
//! `running <task>: <command>`, is drawn on standard output only when it is a
//! terminal ([`show_status`]), and every other write, to either stream, erases it
//! first, so it never stays above a finished line.
//!
//! The banner is printed by [`print_banner`] only when the command line asks for
//! it, and the command line asks only when standard output is a terminal. Under
//! `kizz build --json`, [`records_only`] keeps standard output for the records:
//! every later line of text meant for it is dropped, the banner and the live
//! status line included, and only [`print_record`] writes there; standard error,
//! with kizz's errors and the lines of `print(..., debug=True)`
//! ([`print_debug_line`]), is unchanged. The failure and warning helpers that
//! print at once on standard error, [`print_task_failure`], [`print_failed_task`]
//! and [`print_warning_summary`], serve `kizz run` without `--quiet` and the errors
//! that stop a command before a build starts; a build holds its failures and
//! warnings and prints them on standard output when it ends.

use std::{
    fmt,
    io::{self, IsTerminal as _, Write},
    sync::atomic::{AtomicBool, Ordering},
};

use bpaf::ParseFailure;
use console::{Term, style};
use kizz_core::progress::SEPARATOR;

build_info::build_info!(fn build_metadata);

/// The bytes that move to the start of the line and erase it: they draw the
/// live status line over an older one, and erase it before another line.
const ERASE_LINE: &str = "\r\u{1b}[2K";

/// The width that a terminal whose size cannot be read is taken to have.
const DEFAULT_WIDTH: usize = 80;

/// Whether the live status line is on the terminal now, so the next write erases
/// it first.
static STATUS_SHOWN: AtomicBool = AtomicBool::new(false);

/// Whether standard output holds only the records of `kizz build --json`, so
/// every line of text meant for it, the banner and the live status line included,
/// is dropped ([`records_only`]).
static RECORDS_ONLY: AtomicBool = AtomicBool::new(false);

/// Keep standard output for the records of `kizz build --json` from here on:
/// every later line of text meant for it is dropped, and only [`print_record`]
/// writes there. Standard error is unchanged.
pub(crate) fn records_only() {
    RECORDS_ONLY.store(true, Ordering::Relaxed);
}

/// Whether standard output holds only records ([`records_only`]).
fn text_dropped() -> bool {
    RECORDS_ONLY.load(Ordering::Relaxed)
}

/// The SGR parameters of each style that kizz's lines use.
mod sgr {
    /// Green: `OK`, and the verdict of a build that succeeded.
    pub(super) const GREEN: &str = "32";
    /// Red: `FAIL`, and the verdict of a build that did not succeed.
    pub(super) const RED: &str = "31";
    /// Yellow: warnings, and the statuses `uncacheable` and `failed before`.
    pub(super) const YELLOW: &str = "33";
    /// Cyan: the statuses `new` and the `… changed` kinds.
    pub(super) const CYAN: &str = "36";
    /// Magenta: the statuses `always` and `untraced`.
    pub(super) const MAGENTA: &str = "35";
    /// Dim: paths, times, the statuses `unchanged` and `cached`, and the status
    /// line.
    pub(super) const DIM: &str = "2";
    /// Bold: the rules and text of a failure header.
    pub(super) const BOLD: &str = "1";
    /// Bold red: the `FAIL` of a failure header, and a verdict.
    pub(super) const BOLD_RED: &str = "1;31";
    /// Bold green: the verdict of a build that succeeded.
    pub(super) const BOLD_GREEN: &str = "1;32";
}

/// How kizz's standard output shows lines: whether it is a terminal, its width in
/// columns, and whether lines are styled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Screen {
    /// Whether standard output is a terminal.
    pub terminal: bool,
    /// The width of the terminal in columns; [`DEFAULT_WIDTH`] when it is not one.
    pub width: usize,
    /// Whether lines are styled with color, as the color policy decided.
    pub color: bool,
}

/// The [`Screen`] of this process's standard output, with the color policy that
/// `--color` set.
pub(crate) fn screen() -> Screen {
    let terminal = io::stdout().is_terminal();
    let width = if terminal {
        Term::stdout()
            .size_checked()
            .map_or(DEFAULT_WIDTH, |(_, columns)| usize::from(columns))
    } else {
        DEFAULT_WIDTH
    };
    Screen {
        terminal,
        width,
        color: console::colors_enabled(),
    }
}

/// Whether standard output is a terminal, which the banner needs.
pub(crate) fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

/// `text` in the style `code` when `color`, else as it is.
fn paint(
    text: &str,
    code: &str,
    color: bool,
) -> String {
    if color && !text.is_empty() {
        format!("\u{1b}[{code}m{text}\u{1b}[0m")
    } else {
        text.to_owned()
    }
}

/// The number of columns `text`, which holds no escape sequence, takes.
fn columns(text: &str) -> usize {
    text.chars().count()
}

/// The style of a status of a progress line, by its kind ("Statuses"): cyan for
/// `new` and the `… changed` kinds, magenta for `always` and `untraced`, yellow
/// for `uncacheable` and `failed before`, dim for `unchanged` and `cached`; none
/// for another text, such as a fetch's. A count in parentheses after the kind,
/// such as in `uncacheable (14 files)`, keeps the kind's style.
fn status_style(status: &str) -> Option<&'static str> {
    let kind = status
        .strip_suffix(')')
        .and_then(|rest| rest.split_once(" ("))
        .map_or(status, |(kind, _)| kind);
    match kind {
        "new" | "changed" | "program changed" | "args changed" | "env changed"
        | "options changed" | "machine changed" => Some(sgr::CYAN),
        "always" | "untraced" => Some(sgr::MAGENTA),
        "uncacheable" | "failed before" => Some(sgr::YELLOW),
        "unchanged" | "cached" => Some(sgr::DIM),
        _ => None,
    }
}

/// `left`, which takes `left_columns` columns, then the time field `time`, which
/// takes `time_columns`: after the separator when `screen` is not a terminal, and
/// otherwise right-aligned to its width, with at least two spaces before it.
fn with_time(
    left: &str,
    left_columns: usize,
    time: &str,
    time_columns: usize,
    screen: Screen,
) -> String {
    let gap = if screen.terminal {
        screen
            .width
            .saturating_sub(left_columns)
            .saturating_sub(time_columns)
            .max(SEPARATOR.len())
    } else {
        SEPARATOR.len()
    };
    format!("{left}{:gap$}{time}", "")
}

/// The progress line `line` of [`kizz_core::progress`] as `screen` shows it: a
/// task or step line has `OK` green and `FAIL` red, its status styled by kind
/// ([`status_style`]), the `file:line` of a task line and every time dim, and on a
/// terminal its time right-aligned; `ok: N tasks unchanged  T` has its time dim
/// and aligned the same way. Any other line is as it is.
pub(crate) fn progress_text(
    line: &str,
    screen: Screen,
) -> String {
    let (indent, body) = line
        .strip_prefix(SEPARATOR)
        .map_or(("", line), |body| (SEPARATOR, body));
    let fields: Vec<&str> = body.split(SEPARATOR).collect();
    let Some(ok) = fields
        .iter()
        .rposition(|field| *field == "OK" || *field == "FAIL")
    else {
        if line.starts_with("ok: ") {
            return timed_text(line, screen, str::to_owned);
        }
        return line.to_owned();
    };
    // A task line holds its status before `OK`, after its name and `file:line`; a
    // step or fetch line, after its first two fields, and a step line printed
    // without its status has none.
    let first_status = if indent.is_empty() { 1 } else { 2 };
    let status = ok.checked_sub(1).filter(|index| *index >= first_status);
    let file = if indent.is_empty() {
        let before = ok.checked_sub(2);
        let passed = before
            .and_then(|index| fields.get(index))
            .and_then(|field| field.strip_prefix("pass "))
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            });
        if passed { ok.checked_sub(3) } else { before }.filter(|index| *index > 0)
    } else {
        None
    };
    let mut left_plain = indent.to_owned();
    let mut left = indent.to_owned();
    let mut times = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if index > ok {
            times.push(*field);
            continue;
        }
        if index > 0 {
            left_plain.push_str(SEPARATOR);
            left.push_str(SEPARATOR);
        }
        left_plain.push_str(field);
        let code = if index == ok {
            Some(if *field == "OK" { sgr::GREEN } else { sgr::RED })
        } else if Some(index) == status {
            status_style(field)
        } else if Some(index) == file {
            Some(sgr::DIM)
        } else {
            None
        };
        match code {
            Some(code) => left.push_str(&paint(field, code, screen.color)),
            None => left.push_str(field),
        }
    }
    if times.is_empty() {
        return left;
    }
    let time = times.join(SEPARATOR);
    with_time(
        &left,
        columns(&left_plain),
        &paint(&time, sgr::DIM, screen.color),
        columns(&time),
        screen,
    )
}

/// `line`, whose last field is a time, with the text before it styled by `head`,
/// its time dim, and on a terminal its time right-aligned; a line without a
/// separator is styled whole by `head`.
fn timed_text(
    line: &str,
    screen: Screen,
    head: impl Fn(&str) -> String,
) -> String {
    match line.rsplit_once(SEPARATOR) {
        Some((text, time)) => {
            with_time(
                &head(text),
                columns(text),
                &paint(time, sgr::DIM, screen.color),
                columns(time),
                screen,
            )
        },
        None => head(line),
    }
}

/// The final line `line` of a build as `screen` shows it: its verdict bold, green
/// when it succeeded and red otherwise, its time dim, and on a terminal its time
/// right-aligned.
pub(crate) fn final_text(
    line: &str,
    screen: Screen,
) -> String {
    timed_text(line, screen, |text| {
        match text.split_once(": ") {
            Some((verdict, counts)) => {
                let code = if verdict.ends_with(" succeeded") {
                    sgr::BOLD_GREEN
                } else {
                    sgr::BOLD_RED
                };
                format!("{}: {counts}", paint(verdict, code, screen.color))
            },
            None => text.to_owned(),
        }
    })
}

/// The held warning line `line` as `screen` shows it: yellow.
pub(crate) fn warning_text(
    line: &str,
    screen: Screen,
) -> String {
    paint(line, sgr::YELLOW, screen.color)
}

/// The header `line` of a failure block, `━━ FAIL …  ━━`, as `screen` shows it:
/// its rules and text bold, and `FAIL` bold red. Another line is as it is.
pub(crate) fn failure_header_text(
    line: &str,
    screen: Screen,
) -> String {
    let Some(middle) = line
        .strip_prefix("━━ FAIL ")
        .and_then(|rest| rest.strip_suffix(" ━━"))
    else {
        return line.to_owned();
    };
    format!(
        "{} {} {} {}",
        paint("━━", sgr::BOLD, screen.color),
        paint("FAIL", sgr::BOLD_RED, screen.color),
        paint(middle, sgr::BOLD, screen.color),
        paint("━━", sgr::BOLD, screen.color)
    )
}

/// The live status line of the step `command` of the task `task`:
/// `running <task>: <command>`, cut to the width of `screen` with `…` as its
/// last column when longer, and dim when styled.
pub(crate) fn status_text(
    task: &str,
    command: &str,
    screen: Screen,
) -> String {
    let text = format!("running {task}: {command}");
    let cut = if columns(&text) > screen.width {
        let mut cut: String = text.chars().take(screen.width.saturating_sub(1)).collect();
        if screen.width > 0 {
            cut.push('…');
        }
        cut
    } else {
        text
    };
    paint(&cut, sgr::DIM, screen.color)
}

/// Draw the status line `line` on `stream`, over the line the cursor is on, and
/// note in `shown` that it is there.
fn draw_status(
    stream: impl Write,
    shown: &AtomicBool,
    line: &str,
) {
    write_bytes_to(stream, format!("{ERASE_LINE}{line}").as_bytes());
    shown.store(true, Ordering::Relaxed);
}

/// Erase the status line from `stream` when `shown` says it is there.
fn erase_status(
    stream: impl Write,
    shown: &AtomicBool,
) {
    if shown.swap(false, Ordering::Relaxed) {
        write_bytes_to(stream, ERASE_LINE.as_bytes());
    }
}

/// Draw the live status line `running <task>: <command>` on standard output, only
/// when `screen` is a terminal; the next line printed erases it.
pub(crate) fn show_status(
    task: &str,
    command: &str,
    screen: Screen,
) {
    if screen.terminal && !text_dropped() {
        draw_status(
            io::stdout().lock(),
            &STATUS_SHOWN,
            &status_text(task, command, screen),
        );
    }
}

/// Erase the live status line from standard output, if it is there.
fn clear_status() {
    erase_status(io::stdout().lock(), &STATUS_SHOWN);
}

/// FIGlet-style `kizz` banner lines printed above command output.
const BANNER_LINES: [&str; 5] = [
    r" _    _",
    r"| | _(_)________",
    r"| |/ / |_  /_  /",
    r"|   <| |/ / / /",
    r"|_|\_\_/___/___|",
];

/// ANSI 256-color ramp used to render the banner from blue to purple.
const BANNER_COLORS: [u8; 5] = [33, 39, 63, 99, 129];

/// Write `text` to `stream` and flush it. A write or a flush that fails, such as
/// one to a closed pipe, is dropped, where the `print!` macros would panic.
fn write_to(
    mut stream: impl Write,
    text: fmt::Arguments<'_>,
) {
    let written = stream.write_fmt(text).and_then(|()| stream.flush());
    // Output that cannot be written is dropped, and kizz goes on.
    drop(written);
}

/// Write `text` to standard output, dropping a failure, after erasing the live
/// status line; dropped whole when standard output holds only records.
fn out(text: fmt::Arguments<'_>) {
    if text_dropped() {
        return;
    }
    clear_status();
    write_to(io::stdout().lock(), text);
}

/// Write the record `line` of `kizz build --json` or `--output` to standard
/// output, with a newline: the only writer there once [`records_only`] is set.
pub(crate) fn print_record(line: &str) {
    clear_status();
    write_to(io::stdout().lock(), format_args!("{line}\n"));
}

/// Write `text` to standard error, dropping a failure, after erasing the live
/// status line from standard output.
fn err(text: fmt::Arguments<'_>) {
    clear_status();
    write_to(io::stderr().lock(), text);
}

/// Print the startup banner, with the version and commit from the build metadata.
pub(crate) fn print_banner() {
    let build_metadata = build_metadata();
    let git_hash = build_metadata
        .version_control
        .as_ref()
        .map_or("unknown", |version_control| {
            match version_control {
                build_info::VersionControl::Git(git) => git.commit_short_id.as_str(),
            }
        });

    out(format_args!("\n"));
    for (line, color) in BANNER_LINES.iter().zip(BANNER_COLORS) {
        out(format_args!("{}\n", style(line).color256(color).bold()));
    }
    out(format_args!(
        "{}\n",
        style("Traced, cached builds from kizz.md files").yellow()
    ));
    out(format_args!(
        "{}\n",
        style(format!(
            "v{} ({}) - Copyright (c) 2026, Sakura Industries LLC - AGPLv3 Only",
            build_metadata.crate_info.version, git_hash
        ))
        .dim()
    ));
    out(format_args!("\n"));
}

/// Print the message of a command line that did not parse into a command: help or
/// the version to standard output, a shell completion as it is, or the error to
/// standard error after `Error: `.
///
/// This is what `ParseFailure::print_message` prints without the `color` feature of
/// `bpaf`, which kizz does not enable, at `bpaf`'s width of 100 columns, but written
/// through [`out`] and [`err`], where `print_message` uses the `print!` macros.
pub(crate) fn print_parse_failure(failure: &ParseFailure) {
    let (to_stderr, text) = parse_failure_message(failure);
    if to_stderr {
        err(format_args!("{text}"));
    } else {
        out(format_args!("{text}"));
    }
}

/// The message that [`print_parse_failure`] prints for `failure`, and whether it
/// goes to standard error.
fn parse_failure_message(failure: &ParseFailure) -> (bool, String) {
    match failure {
        ParseFailure::Stdout(message, full) => (false, format!("{}\n", message.monochrome(*full))),
        ParseFailure::Completion(text) => (false, text.clone()),
        ParseFailure::Stderr(message) => (true, format!("Error: {}\n", message.monochrome(true))),
    }
}

/// Print the scaffold message of a command that is parsed but not implemented yet.
pub(crate) fn print_stub(
    command_name: &str,
    summary: &str,
    target: Option<String>,
) {
    let target = target.unwrap_or_else(|| "<none>".to_owned());
    out(format_args!(
        "{}\n{}\n{} {}\n",
        style(format!("command scaffolded: {command_name}"))
            .yellow()
            .bold(),
        style(summary).dim(),
        style("target:").bold(),
        target
    ));
    out(format_args!(
        "{}\n",
        style("This command is parsed but not wired to behavior yet.").dim()
    ));
}

/// Print an error message to standard error.
pub(crate) fn print_error(message: &str) {
    err(format_args!(
        "{} {}\n",
        style("error:").for_stderr().red().bold(),
        style(message).for_stderr().bold()
    ));
}

/// Print a warning to standard error, loudly: bold and colored.
pub(crate) fn print_warning(message: &str) {
    err(format_args!(
        "{}\n",
        style(format!("warning: {message}"))
            .for_stderr()
            .yellow()
            .bold()
    ));
}

/// Print a held warning line of a build to standard output, in yellow when
/// `screen` is styled ([`warning_text`]): a warning that belongs to no task, the
/// line of a kind of warning, or, with `--verbose`, a whole warning under it;
/// `line` is already prefixed.
pub(crate) fn print_warning_line(
    line: &str,
    screen: Screen,
) {
    out(format_args!("{}\n", warning_text(line, screen)));
}

/// Print a progress line of a build to standard output, as [`progress_text`]
/// shows it on `screen`.
pub(crate) fn print_progress(
    line: &str,
    screen: Screen,
) {
    out(format_args!("{}\n", progress_text(line, screen)));
}

/// Print the final line of a build to standard output, as [`final_text`] shows
/// it on `screen`.
pub(crate) fn print_final(
    line: &str,
    screen: Screen,
) {
    out(format_args!("{}\n", final_text(line, screen)));
}

/// Print a line of a failure block to standard output: its header as
/// [`failure_header_text`] shows it on `screen`, and any other line as it is.
pub(crate) fn print_failure_line(
    line: &str,
    screen: Screen,
) {
    out(format_args!("{}\n", failure_header_text(line, screen)));
}

/// Print to standard error that the command waits for the cache lock, and who
/// holds it.
pub(crate) fn print_waiting(holder: &str) {
    err(format_args!(
        "{} {}\n",
        style("waiting for the kizz cache, which is in use by")
            .for_stderr()
            .yellow(),
        style(holder).for_stderr().bold()
    ));
}

/// Print a notice about the cache to standard error, in yellow: a clone that a
/// recovery dropped or left, or a run's results that were not merged into the cache.
pub(crate) fn print_cache_notice(message: &str) {
    err(format_args!("{}\n", style(message).for_stderr().yellow()));
}

/// Print one line of the cache timings to standard error, unstyled, as it is.
pub(crate) fn print_timing(line: &str) {
    err(format_args!("{line}\n"));
}

/// Print a question to standard error, followed by a space and no line break, so
/// the answer follows it on the same line; the stream is flushed, so the question
/// shows before the answer is read.
pub(crate) fn print_question(question: &str) {
    err(format_args!("{} ", style(question).for_stderr().bold()));
}

/// Repeat every warning in a final summary on standard error; print nothing when
/// there are none.
pub(crate) fn print_warning_summary(warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    err(format_args!(
        "{}\n",
        style(format!("{}:", count(warnings.len(), "warning")))
            .for_stderr()
            .yellow()
            .bold()
    ));
    for warning in warnings {
        for line in warning.lines() {
            err(format_args!(
                "  {}\n",
                style(line).for_stderr().yellow().bold()
            ));
        }
    }
}

/// Print one task as `path/kizz.md:LINE (Heading) [targets]`, followed by its task
/// options in their info-string form, such as `name=lint cache=never`, when it has
/// any; a task without targets shows `[]`. A task with a name, which `kizz run`
/// can run, ends with `; runnable, interactive` or `; runnable, not interactive`
/// by `interactive`; `interactive` is `None` for a task without a name.
pub(crate) fn print_task(
    location: &str,
    targets: &[String],
    options: &[String],
    interactive: Option<bool>,
) {
    let options = if options.is_empty() {
        String::new()
    } else {
        format!(" {}", style(options.join(" ")).magenta())
    };
    let mark = match interactive {
        None => String::new(),
        Some(true) => format!("; {}", style("runnable, interactive").green()),
        Some(false) => format!("; {}", style("runnable, not interactive").green()),
    };
    out(format_args!(
        "{} {}{options}{mark}\n",
        style(location).bold(),
        style(format!("[{}]", targets.join(", "))).cyan()
    ));
}

/// Print a dimmed summary line.
pub(crate) fn print_summary(message: &str) {
    out(format_args!("{}\n", style(message).dim()));
}

/// Print a command that came from the cache under `kizz run`: `text` names it.
pub(crate) fn print_cached(text: &str) {
    out(format_args!(
        "{} {}\n",
        style("cached").dim(),
        style(text).dim()
    ));
}

/// Print a command that starts to run under `kizz run`: `text` names it and gives
/// its one-line reason.
pub(crate) fn print_run(text: &str) {
    out(format_args!("{} {text}\n", style("run").green().bold()));
}

/// Print a fetch of a task program: `text` names it and, without `--explain`,
/// says how many files it changed.
pub(crate) fn print_fetched(text: &str) {
    out(format_args!("{} {text}\n", style("fetched").cyan().bold()));
}

/// Write `bytes` to `stream` as they are and flush it, dropping a failure, as
/// [`write_to`] does.
fn write_bytes_to(
    mut stream: impl Write,
    bytes: &[u8],
) {
    let written = stream.write_all(bytes).and_then(|()| stream.flush());
    // Output that cannot be written is dropped, and kizz goes on.
    drop(written);
}

/// Write `bytes`, output that a command wrote to standard output, to standard
/// output as they are, such as the stored output of a cache hit.
pub(crate) fn print_output(bytes: &[u8]) {
    if text_dropped() {
        return;
    }
    clear_status();
    write_bytes_to(io::stdout().lock(), bytes);
}

/// Write `bytes`, output that a command wrote to standard error, to standard
/// error as they are, such as the stored output of a cache hit.
pub(crate) fn print_error_output(bytes: &[u8]) {
    clear_status();
    write_bytes_to(io::stderr().lock(), bytes);
}

/// Print one line of detail under a command, indented.
pub(crate) fn print_detail(line: &str) {
    out(format_args!("  {line}\n"));
}

/// Print one line to standard output: a line that a task program printed, already
/// prefixed with its task, or a line of `kizz cache`.
pub(crate) fn print_line(line: &str) {
    out(format_args!("{line}\n"));
}

/// Print one line of `print(..., debug=True)` to standard error at once, already in
/// its form `<task>  <file>:<line>  pass N: <text>`: it is never held, and never
/// part of the build's report on standard output.
pub(crate) fn print_debug_line(line: &str) {
    err(format_args!("{line}\n"));
}

/// Print `text` to standard output as it is, such as a report that ends with its
/// own line break.
pub(crate) fn print_text(text: &str) {
    out(format_args!("{text}"));
}

/// Print to standard error that `task` failed, with `message`, which holds the
/// error, the Starlark stack, and the failing command's captured output, indented:
/// `kizz run` prints its failure so; `kizz build` holds failures as blocks instead.
pub(crate) fn print_task_failure(
    task: &str,
    message: &str,
) {
    err(format_args!(
        "{} {}\n",
        style("error:").for_stderr().red().bold(),
        style(format!("{task} failed:")).for_stderr().bold()
    ));
    for line in message.lines() {
        err(format_args!("  {line}\n"));
    }
}

/// Print to standard error that `task` failed when `kizz run` without `--quiet`
/// ended, with the paths it looked for and did not find.
pub(crate) fn print_failed_task(
    task: &str,
    missing: &[String],
) {
    err(format_args!(
        "{} {}\n",
        style("failed:").for_stderr().red().bold(),
        style(task).for_stderr().bold()
    ));
    if missing.is_empty() {
        err(format_args!("  it looked for no path that is missing\n"));
    } else {
        err(format_args!(
            "  it looked for these paths and did not find them:\n"
        ));
        for path in missing {
            err(format_args!("    {path}\n"));
        }
    }
}

/// `number` followed by `singular` when `number` is 1, and by `plural` otherwise.
pub(crate) fn count_as(
    number: usize,
    singular: &str,
    plural: &str,
) -> String {
    if number == 1 {
        format!("1 {singular}")
    } else {
        format!("{number} {plural}")
    }
}

/// `number` followed by `singular`, made plural with `s` unless `number` is 1.
pub(crate) fn count(
    number: usize,
    singular: &str,
) -> String {
    if number == 1 {
        format!("1 {singular}")
    } else {
        format!("{number} {singular}s")
    }
}

/// Unit tests of the writes that fail, and of the messages of the command line.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, and read bpaf's messages with its accessors"
)]
mod tests {
    use std::{
        io::{self, Write},
        sync::atomic::AtomicBool,
    };

    use super::{
        Screen, draw_status, erase_status, failure_header_text, final_text, parse_failure_message,
        progress_text, status_text, warning_text, write_to,
    };
    use crate::cli::cli;

    /// A stream whose every write and flush fails, as a closed pipe's does.
    struct Closed {
        /// How many writes and flushes were tried.
        tries: usize,
    }

    impl Write for Closed {
        fn write(
            &mut self,
            _bytes: &[u8],
        ) -> io::Result<usize> {
            self.tries = self.tries.saturating_add(1);
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            self.tries = self.tries.saturating_add(1);
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    /// A write to a stream that fails, as a closed pipe does, returns without a
    /// panic, after it tried the write.
    #[test]
    fn a_failed_write_is_dropped() {
        let mut closed = Closed { tries: 0 };
        write_to(&mut closed, format_args!("lost\n"));
        assert!(closed.tries >= 1);
    }

    /// A write that succeeds reaches the stream whole, and is flushed.
    #[test]
    fn a_write_reaches_the_stream() {
        let mut written = Vec::new();
        write_to(&mut written, format_args!("one {}\n", 2));
        assert_eq!(written, b"one 2\n");
    }

    /// Help goes to standard output and an error to standard error after
    /// `Error: `, each as `bpaf` renders it and with a final line break, as
    /// `ParseFailure::print_message` printed them.
    #[test]
    fn the_messages_of_the_command_line_are_bpaf_s() {
        let help_args: &[&str] = &["--help"];
        let help = cli().run_inner(help_args).unwrap_err();
        let (to_stderr, text) = parse_failure_message(&help);
        assert!(!to_stderr);
        assert_eq!(text, format!("{}\n", help.unwrap_stdout()));
        let wrong_args: &[&str] = &["--no-such-option"];
        let wrong = cli().run_inner(wrong_args).unwrap_err();
        let (to_stderr, text) = parse_failure_message(&wrong);
        assert!(to_stderr);
        assert_eq!(text, format!("Error: {}\n", wrong.unwrap_stderr()));
    }

    /// Output that is not a terminal and not styled: a pipe under `--color auto`.
    const PIPED: Screen = Screen {
        terminal: false,
        width: 80,
        color: false,
    };

    /// Output that is not a terminal but styled: a pipe under `--color always`.
    const STYLED: Screen = Screen {
        terminal: false,
        width: 80,
        color: true,
    };

    /// A terminal 80 columns wide, not styled: `NO_COLOR` or `--color never`.
    const TERMINAL: Screen = Screen {
        terminal: true,
        width: 80,
        color: false,
    };

    /// A task line with `OK` (P1's example), as a build pipes it.
    const TASK_OK: &str = "test  kizz.md:258  changed (4 read)  OK  41.2s / 1m12s";

    /// A task line with `FAIL`, in pass 2, as a build pipes it.
    const TASK_FAIL: &str = "lint  kizz.md:180  pass 2  new  FAIL  3.4s";

    /// The line of a kind of warning, as a build pipes it.
    const WARNING: &str =
        "warning: 1 self-inflicted rerun; first: kizz.md:10; details: kizz why kizz.md:10";

    /// The header of a failure block, as a build pipes it.
    const HEADER: &str = "━━ FAIL lint  kizz.md:180  pass 2  step 2 ━━";

    /// The sequence that ends a style.
    const RESET: &str = "\u{1b}[0m";

    /// The sequence of dim text.
    const DIM: &str = "\u{1b}[2m";

    /// The sequence of green text.
    const GREEN: &str = "\u{1b}[32m";

    /// The sequence of cyan text.
    const CYAN: &str = "\u{1b}[36m";

    /// The sequence of red text.
    const RED: &str = "\u{1b}[31m";

    /// The sequence of bold text.
    const BOLD: &str = "\u{1b}[1m";

    /// The sequence of bold red text.
    const BOLD_RED: &str = "\u{1b}[1;31m";

    /// The sequence of bold green text.
    const BOLD_GREEN: &str = "\u{1b}[1;32m";

    /// The bytes that erase the line the cursor is on.
    const ERASE: &str = "\r\u{1b}[2K";

    /// Unstyled and not on a terminal, every line is the piped line of the golden
    /// tests of progress, failures and warnings, byte for byte.
    #[test]
    fn piped_unstyled_lines_are_the_plain_lines() {
        for line in [
            TASK_OK,
            TASK_FAIL,
            "  step 1  cargo test --workspace  changed (1 read)  OK  41.2s",
            "  step 1  cargo test --workspace  OK  41.2s",
            "  step 2  sh -c exit 3  new  FAIL",
            "ok: 14 tasks unchanged  0.3s",
            "build failed: 2 tasks, 1 failed, 2 ran, 0 cached  3.7s",
        ] {
            assert_eq!(progress_text(line, PIPED), line);
        }
        assert_eq!(
            final_text(
                "build failed: 2 tasks, 1 failed, 2 ran, 0 cached  3.7s",
                PIPED
            ),
            "build failed: 2 tasks, 1 failed, 2 ran, 0 cached  3.7s"
        );
        assert_eq!(warning_text(WARNING, PIPED), WARNING);
        assert_eq!(failure_header_text(HEADER, PIPED), HEADER);
    }

    /// Styled, `OK` is green and `FAIL` red, a status has its kind's color, a
    /// task's `file:line` and every time are dim, a warning line is yellow, and a
    /// failure header has bold rules and a bold red `FAIL`; the text between the
    /// escape sequences is the plain line's.
    #[test]
    fn styled_lines_have_their_colors() {
        assert_eq!(
            progress_text(TASK_OK, STYLED),
            format!(
                "test  {DIM}kizz.md:258{RESET}  {CYAN}changed (4 read){RESET}  \
                 {GREEN}OK{RESET}  {DIM}41.2s / 1m12s{RESET}"
            )
        );
        assert_eq!(
            progress_text(TASK_FAIL, STYLED),
            format!(
                "lint  {DIM}kizz.md:180{RESET}  pass 2  {CYAN}new{RESET}  {RED}FAIL{RESET}  \
                 {DIM}3.4s{RESET}"
            )
        );
        assert_eq!(
            warning_text(WARNING, STYLED),
            format!("\u{1b}[33m{WARNING}{RESET}")
        );
        assert_eq!(
            failure_header_text(HEADER, STYLED),
            format!(
                "{BOLD}━━{RESET} {BOLD_RED}FAIL{RESET} {BOLD}lint  kizz.md:180  pass 2  step \
                 2{RESET} {BOLD}━━{RESET}"
            )
        );
        assert_eq!(
            progress_text("ok: 14 tasks unchanged  0.3s", STYLED),
            format!("ok: 14 tasks unchanged  {DIM}0.3s{RESET}")
        );
        assert_eq!(
            final_text(
                "build succeeded: 1 task, 0 failed, 1 ran, 0 cached  0.4s",
                STYLED
            ),
            format!(
                "{BOLD_GREEN}build succeeded{RESET}: 1 task, 0 failed, 1 ran, 0 cached  \
                 {DIM}0.4s{RESET}"
            )
        );
        assert_eq!(
            final_text(
                "build failed: 1 task, 1 failed, 1 ran, 0 cached  0.4s",
                STYLED
            ),
            format!(
                "{BOLD_RED}build failed{RESET}: 1 task, 1 failed, 1 ran, 0 cached  \
                 {DIM}0.4s{RESET}"
            )
        );
    }

    /// Each status of the fixed vocabulary has the color of its kind: cyan for
    /// `new` and the `… changed` kinds, magenta for `always` and `untraced`,
    /// yellow for `uncacheable` and `failed before`, dim for `unchanged` and
    /// `cached`.
    #[test]
    fn each_status_has_the_color_of_its_kind() {
        for (status, code) in [
            ("new", "36"),
            ("changed (3 files)", "36"),
            ("changed (1 file)", "36"),
            ("changed (2 read, 1 probe)", "36"),
            ("changed (1 missing)", "36"),
            ("program changed", "36"),
            ("args changed", "36"),
            ("env changed (2 variables)", "36"),
            ("options changed (2 options)", "36"),
            ("machine changed (1 name)", "36"),
            ("always", "35"),
            ("untraced", "35"),
            ("uncacheable", "33"),
            ("uncacheable (14 files)", "33"),
            ("failed before", "33"),
            ("unchanged", "2"),
            ("cached", "2"),
        ] {
            assert_eq!(
                progress_text(&format!("  step 1  true  {status}  OK"), STYLED),
                format!("  step 1  true  \u{1b}[{code}m{status}{RESET}  {GREEN}OK{RESET}"),
                "{status}"
            );
        }
        // A step line printed without its status styles its command as it is, even
        // a command that reads like a status.
        assert_eq!(
            progress_text("  step 1  cached  OK", STYLED),
            format!("  step 1  cached  {GREEN}OK{RESET}")
        );
    }

    /// On a terminal 80 columns wide, the time field ends in column 80, with the
    /// color sequences not counted; a line too long for the width keeps two spaces
    /// before its time.
    #[test]
    fn on_a_terminal_the_time_is_right_aligned() {
        let aligned = progress_text("test  kizz.md:3  new  OK  1.0s", TERMINAL);
        assert_eq!(
            aligned,
            format!("test  kizz.md:3  new  OK{}1.0s", " ".repeat(52))
        );
        assert_eq!(aligned.chars().count(), 80);
        let step = progress_text("  step 1  sleep 1  new  OK  1.0s", TERMINAL);
        assert_eq!(
            step,
            format!("  step 1  sleep 1  new  OK{}1.0s", " ".repeat(50))
        );
        let styled = progress_text("test  kizz.md:3  new  OK  1.0s", Screen {
            color: true,
            ..TERMINAL
        });
        assert_eq!(
            styled,
            format!(
                "test  {DIM}kizz.md:3{RESET}  {CYAN}new{RESET}  {GREEN}OK{RESET}{}{DIM}1.0s{RESET}",
                " ".repeat(52)
            )
        );
        let final_line = final_text(
            "build succeeded: 1 task, 0 failed, 1 ran, 0 cached  1.0s",
            TERMINAL,
        );
        assert_eq!(final_line.chars().count(), 80);
        assert!(final_line.ends_with(" 1.0s"), "{final_line}");

        let long = format!("{}  kizz.md:3  new  OK  1.0s", "t".repeat(80));
        assert_eq!(progress_text(&long, TERMINAL), long);
    }

    /// The status line is cut to the width, its last column `…`, and a short one
    /// is whole.
    #[test]
    fn the_status_line_is_cut_to_the_width() {
        let narrow = Screen {
            width: 20,
            ..TERMINAL
        };
        assert_eq!(
            status_text("test", "cargo test --workspace", narrow),
            "running test: cargo…"
        );
        assert_eq!(
            status_text("test", "cargo test", TERMINAL),
            "running test: cargo test"
        );
        assert_eq!(
            status_text("test", "cargo test", Screen {
                color: true,
                ..TERMINAL
            }),
            format!("{DIM}running test: cargo test{RESET}")
        );
    }

    /// The bytes written for "status line, then a finished line" draw the status
    /// line over the current line, then erase it before the finished line; a
    /// second line erases nothing more.
    #[test]
    fn a_finished_line_erases_the_status_line_first() {
        let shown = AtomicBool::new(false);
        let mut written = Vec::new();
        draw_status(&mut written, &shown, "running test: sleep 1");
        erase_status(&mut written, &shown);
        write_to(
            &mut written,
            format_args!("test  kizz.md:3  new  OK  1.0s\n"),
        );
        erase_status(&mut written, &shown);
        write_to(&mut written, format_args!("ok: 1 task unchanged  0.1s\n"));
        assert_eq!(
            String::from_utf8(written).unwrap(),
            format!(
                "{ERASE}running test: sleep 1{ERASE}test  kizz.md:3  new  OK  1.0s\nok: 1 task \
                 unchanged  0.1s\n"
            )
        );
    }
}
