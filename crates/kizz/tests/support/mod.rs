// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Helpers that the end-to-end tests of `kizz build` share for its output.
//!
//! Times are not deterministic, so the golden tests compare the output of a build
//! with its time fields removed ([`untimed`]): the last field of a task line, a step
//! line, the `ok:` line and the final line, when it is a time such as `0.4s`,
//! `41.2s`, `1m12s` or `1h02m`, or two of them as `this / last`, is removed with
//! the two spaces before it. A step line without a time keeps its last field,
//! `OK` or `FAIL`. Unit tests of `kizz_core::progress` pin the time format itself.
//!
//! [`final_line`] asserts that the final line of a build, or of `kizz run --quiet`,
//! which ends with the same line and the verdict of a run, is the last line of its
//! standard output, and returns it.
//!
//! The records of `kizz build --json` and `--output` are compared after
//! [`untimed_records`] replaces the values of their time fields with `null`.
//!
//! The metadata line of each step of `kizz why` holds times since the epoch and
//! durations; [`untimed_why`] replaces each with `TIME`, so the golden tests of
//! `kizz why` keep its counts and its form.

#![allow(
    clippy::disallowed_macros,
    dead_code,
    reason = "test code: the helpers assert, and a test file uses only some of them"
)]

/// The prefixes of the final line of `kizz build` and of `kizz run --quiet`.
const VERDICTS: [&str; 7] = [
    "build succeeded: ",
    "build failed: ",
    "build did not settle: ",
    "build interrupted: ",
    "run succeeded: ",
    "run failed: ",
    "run interrupted: ",
];

/// Whether `field` is one time as a line shows it: `0.4s`, `41.2s`, `1m12s` or
/// `1h02m`.
fn is_time(field: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if let Some(seconds) = field.strip_suffix('s') {
        if let Some((whole, tenth)) = seconds.split_once('.') {
            return digits(whole) && tenth.len() == 1 && digits(tenth);
        }
        if let Some((minutes, seconds)) = seconds.split_once('m') {
            return digits(minutes) && seconds.len() == 2 && digits(seconds);
        }
        return false;
    }
    if let Some(minutes) = field.strip_suffix('m')
        && let Some((hours, minutes)) = minutes.split_once('h')
    {
        return digits(hours) && minutes.len() == 2 && digits(minutes);
    }
    false
}

/// Whether `field` is a time field: one time, or `this / last`.
fn is_time_field(field: &str) -> bool {
    match field.split_once(" / ") {
        Some((this, last)) => is_time(this) && is_time(last),
        None => is_time(field),
    }
}

/// `line` without its time field, if its last field is one.
#[must_use]
pub fn untimed_line(line: &str) -> &str {
    match line.rsplit_once("  ") {
        Some((rest, field)) if is_time_field(field) => rest,
        Some(_) | None => line,
    }
}

/// `output`, the standard output of a build, with the time field of every line
/// removed, each line still ended with a newline.
#[must_use]
pub fn untimed(output: &str) -> String {
    let mut text = String::new();
    for line in output.lines() {
        text.push_str(untimed_line(line));
        text.push('\n');
    }
    text
}

/// The final line of `output`, the standard output of a build that reached its
/// end, without its time; asserts that it is the last line and that no other line
/// is a final line.
#[must_use]
pub fn final_line(output: &str) -> String {
    let last = output.lines().last().unwrap_or_default();
    assert!(
        VERDICTS.iter().any(|verdict| last.starts_with(verdict)),
        "the last line is not the final line:\n{output}"
    );
    let finals = output
        .lines()
        .filter(|line| VERDICTS.iter().any(|verdict| line.starts_with(verdict)))
        .count();
    assert_eq!(finals, 1, "more than one final line:\n{output}");
    untimed_line(last).to_owned()
}

/// Whether `word` is a time since the epoch as `kizz why` shows it: seconds with
/// nine decimals, such as `1764756131.000000000`.
fn is_stamp(word: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    word.split_once('.')
        .is_some_and(|(whole, part)| digits(whole) && part.len() == 9 && digits(part))
}

/// Whether `line` is the metadata line of a step in `kizz why`: `ran N times, …`,
/// or `cached; N hits…` for a record that was hit.
fn is_metadata_line(line: &str) -> bool {
    let line = line.trim_start();
    (line.starts_with("ran ") && line.contains(", last at ")) || line.starts_with("cached; ")
}

/// `output`, the standard output of `kizz why`, with every time since the epoch
/// and every duration of each step's metadata line replaced by `TIME`, each line
/// still ended with a newline. Every other line, and the counts of the metadata
/// line, stay as they are.
#[must_use]
pub fn untimed_why(output: &str) -> String {
    let mut text = String::new();
    for line in output.lines() {
        if is_metadata_line(line) {
            let words: Vec<String> = line
                .split(' ')
                .map(|word| {
                    let bare = word.trim_end_matches([',', ';']);
                    if is_time(bare) || is_stamp(bare) {
                        format!("TIME{}", word.strip_prefix(bare).unwrap_or_default())
                    } else {
                        word.to_owned()
                    }
                })
                .collect();
            text.push_str(&words.join(" "));
        } else {
            text.push_str(line);
        }
        text.push('\n');
    }
    text
}

/// Wait until the file `path` exists, for at most a minute: a test's command
/// creates such a file, `started`, to say that it runs, because a build echoes no
/// command output live and the test cannot wait for a line.
///
/// # Errors
///
/// When the file does not exist after a minute.
pub fn wait_for_file(path: &std::path::Path) -> Result<(), String> {
    let deadline = std::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(60))
        .ok_or("no deadline")?;
    while !path.exists() {
        if std::time::Instant::now() > deadline {
            return Err(format!("{} never appeared", path.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

/// The fields of a record of `kizz build --json` or `--output` that hold times.
const RECORD_TIMES: [&str; 2] = ["seconds", "last_seconds"];

/// The records of `text`, the standard output of `kizz build --json` or the file
/// of `--output`: each line parsed as one JSON object, with the values of its time
/// fields, `seconds` and `last_seconds`, replaced by `null`, since times are not
/// deterministic. The fields themselves stay, so a test still sees every field of
/// each record.
///
/// # Errors
///
/// When a line is not one JSON object.
pub fn untimed_records(text: &str) -> Result<Vec<serde_json::Value>, String> {
    text.lines()
        .map(|line| {
            let mut record: serde_json::Value = serde_json::from_str(line)
                .map_err(|error| format!("not one JSON object: {line:?}: {error}"))?;
            let object = record
                .as_object_mut()
                .ok_or_else(|| format!("not a JSON object: {line:?}"))?;
            for field in RECORD_TIMES {
                if let Some(value) = object.get_mut(field) {
                    *value = serde_json::Value::Null;
                }
            }
            Ok(record)
        })
        .collect()
}
