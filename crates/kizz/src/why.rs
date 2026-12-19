// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `kizz why` command: the reasons stored by the most recent build for the tasks
//! under a path, the current directory by default, or for the one task that
//! `<kizz.md>:<line>` selects, with how each step's command ended and its stored
//! output, whole for a selected task or with `--verbose` and otherwise as line
//! counts, each step's untracked `/proc` and `/sys` accesses and how many accesses
//! it ignored, and each task's fetches, remote modules included, with how kizz
//! decided each. A task that only fetched, with no command, is shown too;
//! `--cached` still selects tasks by their commands. `--inline-shell-reasons`
//! lists instead the steps of the selected tasks whose `run()` gave an
//! `inline_shell_reason`, with the task, the step number, the command and the
//! reason, sorted by file and line.
//!
//! It reads the cache under the cache lock, as the cache commands do, so it waits
//! for a running build and says what it is waiting for. Environment values are
//! shown only with `--verbose`, because they can be secrets.
//!
//! The report and its warnings go through the `ui` helpers, which drop a write
//! that fails, such as one to a closed pipe, where the `print!` macros would panic
//! ("Kizz never panics"); the command still exits with the status of its work.

use std::{
    env,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    process::ExitCode,
};

use kizz_core::{Render, WhyNameLookup, task_lines, why, why_at, why_by_name};
use kizz_store::{CacheLock, LockDetails, Store, Verdict, cache_dir_from_env};

use crate::{cli::USAGE_ERROR, ui};

/// What the `TARGET` argument of `kizz why` selects.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selector {
    /// The tasks under a path, relative to the current directory.
    Path(PathBuf),
    /// The task of a `kizz.md`, relative to the current directory, whose block
    /// opens on a line.
    Line(PathBuf, u32),
    /// A task selected by `<name>` or `<subdir>/<name>`.
    Name(String),
}

/// Classify `arg` relative to `cwd`:
/// - An existing directory or `kizz.md` file selects by path.
/// - `<file>:<digits>` selects by file and line number.
/// - Otherwise, `<name>` or `<subdir>/<name>` selects by task name.
fn selector(
    path: &Path,
    cwd: &Path,
) -> Result<Selector, String> {
    let whole = Selector::Path(path.to_path_buf());
    if let Ok(meta) = cwd.join(path).symlink_metadata()
        && (meta.is_dir() || path.file_name().is_some_and(|n| n == "kizz.md"))
    {
        return Ok(whole);
    }
    let bytes = path.as_os_str().as_bytes();
    if let Some(colon) = bytes.iter().rposition(|&byte| byte == b':') {
        let (file, line) = (
            bytes.get(..colon).unwrap_or_default(),
            bytes.get(colon.saturating_add(1)..).unwrap_or_default(),
        );
        let line = std::str::from_utf8(line)
            .ok()
            .filter(|line| !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|line| line.parse::<u32>().ok());
        return match (file.is_empty(), line) {
            (false, Some(line)) => {
                Ok(Selector::Line(
                    PathBuf::from(std::ffi::OsStr::from_bytes(file)),
                    line,
                ))
            },
            _ => {
                Err(format!(
                    "`{}` is neither an existing path nor `<kizz.md>:<line>` with a line number",
                    path.display()
                ))
            },
        };
    }
    if let Some(name) = path.to_str() {
        return Ok(Selector::Name(name.to_owned()));
    }
    Ok(whole)
}

/// `lines` as text: `3`, `3 and 10`, or `3, 10 and 17`.
fn listed(lines: &[u32]) -> String {
    let shown: Vec<String> = lines.iter().map(ToString::to_string).collect();
    match shown.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

/// Print the reasons stored by the most recent build for the tasks under `path`,
/// relative to the current directory, or under the current directory without it,
/// or for the one task that `<kizz.md>:<line>` selects, filtering by task cache
/// status when `cached` is set and showing environment values and the whole
/// output of every step when `verbose` is set. With `inline_shell_reasons`, print
/// instead the steps of those tasks that gave an `inline_shell_reason`, with
/// their reasons. Return the exit status.
///
/// A malformed `<kizz.md>:<line>`, a line on which no recorded task of the file
/// opens, and a cache that cannot be located, locked, opened, or read exit with
/// [`USAGE_ERROR`].
pub(crate) fn run(
    path: Option<&Path>,
    cached: Option<bool>,
    inline_shell_reasons: bool,
    verbose: bool,
) -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            return failure(&format!("cannot read the current directory: {error}"));
        },
    };
    let selected = match path.map(|path| selector(path, &cwd)).transpose() {
        Ok(selected) => selected.unwrap_or_else(|| Selector::Path(PathBuf::new())),
        Err(message) => return failure(&message),
    };
    let cache = match cache_dir_from_env() {
        Ok(cache) => cache,
        Err(error) => return failure(&error.to_string()),
    };
    let lock = match CacheLock::acquire(&cache, &LockDetails::current(), |holder| {
        ui::print_waiting(&holder.to_string());
    }) {
        Ok(lock) => lock,
        Err(error) => return failure(&error.to_string()),
    };
    let store = match Store::open(&cache) {
        Ok(store) => store,
        Err(error) => return failure(&error.to_string()),
    };
    let render = Render {
        base: cwd.clone(),
        home: env::var_os(kizz_store::location::HOME)
            .map(PathBuf::from)
            .filter(|home| home.is_absolute()),
        verbose,
    };
    let mut report = match load_report(&store, &cwd, &selected, &render) {
        Ok(report) => report,
        Err(message) => return close(store, lock, &message),
    };
    if let Some(cached) = cached {
        report.tasks.retain(|task| {
            let fully_cached = task
                .steps
                .iter()
                .all(|step| matches!(step.verdict, Verdict::Cached));
            !task.steps.is_empty() && fully_cached == cached
        });
    }
    if inline_shell_reasons {
        ui::print_text(&render.inline_shell_reasons(&report));
    } else {
        ui::print_text(&render.why(&report));
        let warnings: Vec<String> = report
            .warnings()
            .iter()
            .map(|warning| render.repeated(warning))
            .collect();
        for warning in &warnings {
            ui::print_warning(warning);
        }
        ui::print_warning_summary(&warnings);
    }
    if let Err(error) = store.close() {
        return failure(&error.to_string());
    }
    if let Err(error) = lock.release() {
        return failure(&error.to_string());
    }
    ExitCode::SUCCESS
}

/// Load the `WhyReport` for `selected` from `store`.
fn load_report(
    store: &Store,
    cwd: &Path,
    selected: &Selector,
    render: &Render,
) -> Result<kizz_core::WhyReport, String> {
    match selected {
        Selector::Name(name) => {
            let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            match why_by_name(store, &root, name) {
                Ok(WhyNameLookup::Found(report)) => Ok(report),
                Ok(WhyNameLookup::Ambiguous { name, selectors }) => {
                    Err(format!(
                        "multiple tasks named `{name}` under `.`; specify one of: {}",
                        selectors.join(" ")
                    ))
                },
                Ok(WhyNameLookup::NotFound {
                    selector,
                    available,
                }) => {
                    let tail = if available.is_empty() {
                        "no recorded tasks under `.`".to_owned()
                    } else {
                        format!("recorded tasks: {}", available.join(", "))
                    };
                    Err(format!("no recorded task `{selector}` under `.`; {tail}"))
                },
                Err(error) => Err(format!("cannot read the cache: {error}")),
            }
        },
        Selector::Line(path, line) => {
            let target = cwd.join(path);
            let target = target.canonicalize().unwrap_or(target);
            match why_at(store, &target, *line) {
                Ok(report) if report.tasks.is_empty() => {
                    let message = match task_lines(store, &target) {
                        Ok(lines) if lines.is_empty() => {
                            format!("no build has recorded a task of `{}`", render.path(&target))
                        },
                        Ok(lines) => {
                            format!(
                                "no recorded task of `{}` opens on line {line}; its recorded \
                                 tasks open on line{} {}",
                                render.path(&target),
                                if lines.len() == 1 { "" } else { "s" },
                                listed(&lines)
                            )
                        },
                        Err(error) => format!("cannot read the cache: {error}"),
                    };
                    Err(message)
                },
                Ok(report) => Ok(report),
                Err(error) => Err(format!("cannot read the cache: {error}")),
            }
        },
        Selector::Path(path) => {
            let target = cwd.join(path);
            let target = target.canonicalize().unwrap_or(target);
            why(store, &target).map_err(|error| format!("cannot read the cache: {error}"))
        },
    }
}

/// Close `store`, release `lock`, then print `message` as an error and return the
/// usage-error status.
fn close(
    store: Store,
    lock: CacheLock,
    message: &str,
) -> ExitCode {
    if let Err(error) = store.close() {
        return failure(&error.to_string());
    }
    if let Err(error) = lock.release() {
        return failure(&error.to_string());
    }
    failure(message)
}

/// Print `message` as an error and return the usage-error status.
fn failure(message: &str) -> ExitCode {
    ui::print_error(message);
    ExitCode::from(USAGE_ERROR)
}

/// Unit tests for the selector of `PATH`.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and write files"
)]
mod tests {
    use std::{error::Error, fs, path::PathBuf};

    use super::{Selector, listed, selector};

    /// `kizz.md:10` and `./a/kizz.md:3` select a line, a path with no colon is a
    /// path, a path whose name really contains `:7` and exists is that path, and
    /// `kizz.md:x` is a usage error.
    #[test]
    fn the_selector_tells_lines_from_paths() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path();
        assert_eq!(
            selector("kizz.md:10".as_ref(), cwd)?,
            Selector::Line(PathBuf::from("kizz.md"), 10)
        );
        assert_eq!(
            selector("./a/kizz.md:3".as_ref(), cwd)?,
            Selector::Line(PathBuf::from("./a/kizz.md"), 3)
        );
        fs::create_dir_all(cwd.join("sub/dir"))?;
        assert_eq!(
            selector("sub/dir".as_ref(), cwd)?,
            Selector::Path(PathBuf::from("sub/dir"))
        );
        assert_eq!(
            selector("clippy".as_ref(), cwd)?,
            Selector::Name("clippy".to_owned())
        );
        assert_eq!(
            selector("crates/clippy".as_ref(), cwd)?,
            Selector::Name("crates/clippy".to_owned())
        );
        for malformed in ["kizz.md:x", "kizz.md:", ":3", "kizz.md:-1"] {
            let error = selector(malformed.as_ref(), cwd);
            assert!(error.is_err(), "{malformed}: {error:?}");
        }
        Ok(())
    }

    /// Lines are listed with commas and a final `and`.
    #[test]
    fn lines_are_listed() {
        assert_eq!(listed(&[3]), "3");
        assert_eq!(listed(&[3, 10]), "3 and 10");
        assert_eq!(listed(&[3, 10, 17]), "3, 10 and 17");
    }
}
