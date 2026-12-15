// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Helpers that the golden tests of the report of `kizz why` share.
//!
//! The metadata line of each step of the report holds times since the epoch and
//! durations, which are not deterministic; [`untimed_why`] replaces each with
//! `TIME`, so the golden tests keep the line's counts and its form. The golden
//! test `why_shows_the_step_metadata` in `tests/explain.rs` does not mask the
//! line, so it pins the times themselves.

#![allow(
    dead_code,
    reason = "test code: a test file uses only some of the helpers"
)]

/// Whether `text` is one or more ASCII digits.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `word` is one duration as the report shows it: `0.4s`, `41.2s`,
/// `1m12s` or `1h02m`.
fn is_time(word: &str) -> bool {
    if let Some(seconds) = word.strip_suffix('s') {
        if let Some((whole, tenth)) = seconds.split_once('.') {
            return digits(whole) && tenth.len() == 1 && digits(tenth);
        }
        if let Some((minutes, seconds)) = seconds.split_once('m') {
            return digits(minutes) && seconds.len() == 2 && digits(seconds);
        }
        return false;
    }
    if let Some(minutes) = word.strip_suffix('m')
        && let Some((hours, minutes)) = minutes.split_once('h')
    {
        return digits(hours) && minutes.len() == 2 && digits(minutes);
    }
    false
}

/// Whether `word` is a time since the epoch as the report shows it: seconds with
/// nine decimals, such as `1764756131.000000000`.
fn is_stamp(word: &str) -> bool {
    word.split_once('.')
        .is_some_and(|(whole, part)| digits(whole) && part.len() == 9 && digits(part))
}

/// Whether `line` is the metadata line of a step: `ran N times, last at …`, or
/// `cached; N hits…` for a record that was hit.
fn is_metadata_line(line: &str) -> bool {
    let line = line.trim_start();
    (line.starts_with("ran ") && line.contains(", last at ")) || line.starts_with("cached; ")
}

/// `output`, a report of `kizz why`, with every time since the epoch and every
/// duration of each step's metadata line replaced by `TIME`, each line still ended
/// with a newline. Every other line, and the counts of the metadata line, stay as
/// they are.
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
