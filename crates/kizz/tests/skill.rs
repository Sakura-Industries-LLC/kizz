// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz skill`, which run the built binary, and checks of the
//! skill's source, `crates/kizz/skill/SKILL.md`.
//!
//! Every run gets an explicit environment that holds only `KIZZ_CACHE_DIR`, set to
//! a temporary directory, and runs in another, empty temporary directory.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: the tests assert, read files and fail on any error"
)]

use std::{fs, path::Path, process::Command};

/// The placeholder that `kizz skill` replaces with its version.
const VERSION_PLACEHOLDER: &str = "{{kizz_version}}";

/// The copyright comment that follows the frontmatter.
const COPYRIGHT: &str =
    "<!-- Copyright (c) 2026 Sakura Industries LLC. SPDX-License-Identifier: Apache-2.0 -->";

/// The most lines that the full skill may have.
const MAX_LINES: usize = 120;

/// The most bytes that the full skill may have.
const MAX_BYTES: usize = 8000;

/// The skill's source, read from the repository.
fn source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("skill/SKILL.md");
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The skill that `kizz skill` must print: the source with its placeholder
/// replaced by the crate version.
fn expected() -> String {
    source().replace(VERSION_PLACEHOLDER, env!("CARGO_PKG_VERSION"))
}

/// What one run of `kizz` produced, and whether it left its cache and working
/// directories empty.
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output.
    stdout: Vec<u8>,
    /// Standard error.
    stderr: Vec<u8>,
    /// Whether the cache or the working directory holds an entry after the run.
    left_files: bool,
}

/// Whether `dir` holds any entry.
fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().next().is_some()
}

/// Run the `kizz` binary with `args`, an empty temporary cache directory and an
/// empty temporary working directory.
fn kizz(args: &[&str]) -> Run {
    let cache = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .current_dir(work.path())
        .output()
        .unwrap();
    Run {
        status: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
        left_files: has_entries(cache.path()) || has_entries(work.path()),
    }
}

/// `kizz skill` prints exactly the source with the version in place of its
/// placeholder, exits with 0, writes nothing to standard error and creates no
/// file; `--banner` changes nothing.
#[test]
fn skill_prints_the_embedded_skill_with_its_version() {
    let expected = expected();
    for args in [&["skill"][..], &["--banner", "skill"][..]] {
        let run = kizz(args);
        assert_eq!(run.status, Some(0), "{args:?}");
        assert_eq!(String::from_utf8(run.stdout).unwrap(), expected, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&run.stderr), "", "{args:?}");
        assert!(!run.left_files, "{args:?}: the run created a file");
    }
}

/// The source holds the placeholder exactly once, and the printed skill holds the
/// crate version on that line and no `{{`.
#[test]
fn the_version_stamp_is_the_crate_version() {
    let source = source();
    assert_eq!(source.matches(VERSION_PLACEHOLDER).count(), 1);
    let line = source
        .lines()
        .find(|line| line.contains(VERSION_PLACEHOLDER))
        .unwrap();
    let printed = String::from_utf8(kizz(&["skill"]).stdout).unwrap();
    assert!(!printed.contains("{{"), "{printed}");
    let stamped = line.replace(VERSION_PLACEHOLDER, env!("CARGO_PKG_VERSION"));
    assert!(
        printed.lines().any(|printed| printed == stamped),
        "{stamped:?} not in {printed}"
    );
}

/// The frontmatter is first and holds exactly `name: kizz`, a `description` of 1
/// to 1024 characters and `license: Apache-2.0`, each a plain scalar on one line;
/// the copyright comment follows it.
#[test]
fn the_frontmatter_is_first_and_parses() {
    let source = source();
    let rest = source
        .strip_prefix("---\n")
        .expect("the frontmatter is not first");
    let (frontmatter, body) = rest
        .split_once("\n---\n")
        .expect("the frontmatter does not end with ---");
    let mut fields = Vec::new();
    for line in frontmatter.lines() {
        let (key, value) = line
            .split_once(": ")
            .unwrap_or_else(|| panic!("not a `key: value` line: {line:?}"));
        assert!(
            !key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{line:?}"
        );
        assert!(
            !value.is_empty()
                && !value.contains(": ")
                && !value.contains(" #")
                && !value
                    .starts_with(['"', '\'', '[', '{', '>', '|', '&', '*', '!', '%', '@', '`']),
            "not a plain scalar: {line:?}"
        );
        fields.push((key, value));
    }
    let keys: Vec<&str> = fields.iter().map(|(key, _)| *key).collect();
    assert_eq!(keys, ["name", "description", "license"]);
    assert_eq!(fields[0].1, "kizz");
    assert!(fields[1].1.chars().count() <= 1024, "{}", fields[1].1);
    assert_eq!(fields[2].1, "Apache-2.0");
    assert!(
        body.strip_prefix('\n')
            .is_some_and(|body| body.starts_with(&format!("{COPYRIGHT}\n"))),
        "the copyright comment does not follow the frontmatter: {body}"
    );
}

/// The skill is at most 120 lines and 8000 bytes, and has no level-1 heading.
#[test]
fn the_skill_is_short_and_has_no_level_1_heading() {
    let skill = expected();
    assert!(
        skill.lines().count() <= MAX_LINES,
        "{} lines",
        skill.lines().count()
    );
    assert!(skill.len() <= MAX_BYTES, "{} bytes", skill.len());
    let mut fenced = false;
    for line in skill.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
        }
        assert!(fenced || !line.starts_with("# "), "level-1 heading: {line}");
    }
}
