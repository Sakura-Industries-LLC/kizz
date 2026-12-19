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

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::Command,
};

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

/// The stub that `kizz skill --install` writes, read from the repository.
fn stub() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("skill/stub.md");
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// What one run of `kizz` in a given working directory produced.
#[derive(Debug)]
struct Install {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output.
    stdout: String,
    /// Standard error.
    stderr: String,
}

/// Run the `kizz` binary with `args` in the working directory `work`, with an
/// empty temporary cache directory.
fn kizz_in(
    work: &Path,
    args: &[&str],
) -> Install {
    let cache = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .current_dir(work)
        .output()
        .unwrap();
    Install {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The names of the entries of `dir`, sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `--install` with a missing directory creates it and `kizz/SKILL.md` with
/// exactly the stub, prints `wrote` and the path, exits with 0, and leaves no
/// temporary file.
#[test]
fn install_creates_the_stub_in_a_missing_directory() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path().join("a/skills");
    let run = kizz_in(work.path(), &["skill", "--install", dir.to_str().unwrap()]);
    let path = dir.join("kizz/SKILL.md");
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, format!("wrote {}\n", path.display()), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), stub());
    assert_eq!(entries(&dir), ["kizz"]);
    assert_eq!(entries(&dir.join("kizz")), ["SKILL.md"]);
}

/// A relative directory is relative to the working directory.
#[test]
fn install_resolves_a_relative_directory_against_the_working_directory() {
    let work = tempfile::tempdir().unwrap();
    let run = kizz_in(work.path(), &["skill", "--install", ".agents/skills"]);
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout, "wrote .agents/skills/kizz/SKILL.md\n",
        "{run:?}"
    );
    assert_eq!(
        fs::read_to_string(work.path().join(".agents/skills/kizz/SKILL.md")).unwrap(),
        stub()
    );
}

/// A second run, with or without `--force`, finds the stub, prints the "already"
/// line, exits with 0 and leaves the file's inode and modification time alone.
#[test]
fn install_leaves_an_identical_stub_untouched() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path().join("skills");
    let dir = dir.to_str().unwrap();
    assert_eq!(
        kizz_in(work.path(), &["skill", "--install", dir]).status,
        Some(0)
    );
    let path = work.path().join("skills/kizz/SKILL.md");
    let before = fs::metadata(&path).unwrap();
    for args in [
        &["skill", "--install", dir][..],
        &["skill", "--install", dir, "--force"][..],
    ] {
        let run = kizz_in(work.path(), args);
        assert_eq!(run.status, Some(0), "{args:?}: {run:?}");
        assert_eq!(
            run.stdout,
            format!("{} is already the kizz skill stub\n", path.display()),
            "{args:?}: {run:?}"
        );
        assert_eq!(run.stderr, "", "{args:?}: {run:?}");
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.ino(), before.ino(), "{args:?}");
        assert_eq!(
            after.modified().unwrap(),
            before.modified().unwrap(),
            "{args:?}"
        );
    }
}

/// A different file is refused without `--force`: status 2, an error that names
/// the path and `--force`, nothing on standard output, and the file unchanged.
/// With `--force` it holds the stub, written in place: same inode and mode.
#[test]
fn install_refuses_a_different_file_unless_forced() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("skills/kizz/SKILL.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "my own skill\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fs::metadata(&path).unwrap();
    let run = kizz_in(work.path(), &["skill", "--install", "skills"]);
    assert_eq!(run.status, Some(2), "{run:?}");
    assert_eq!(run.stdout, "", "{run:?}");
    assert!(run.stderr.contains("skills/kizz/SKILL.md"), "{run:?}");
    assert!(run.stderr.contains("--force"), "{run:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "my own skill\n");
    let run = kizz_in(work.path(), &["skill", "--install", "skills", "--force"]);
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, "wrote skills/kizz/SKILL.md\n", "{run:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), stub());
    let after = fs::metadata(&path).unwrap();
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.mode() & 0o7777, 0o640);
}

/// Through a symbolic link, `--force` writes the link's target, and the link stays
/// a link.
#[test]
fn install_force_writes_through_a_symbolic_link() {
    let work = tempfile::tempdir().unwrap();
    let target = work.path().join("target.md");
    fs::write(&target, "other\n").unwrap();
    let path = work.path().join("skills/kizz/SKILL.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(&target, &path).unwrap();
    let refused = kizz_in(work.path(), &["skill", "--install", "skills"]);
    assert_eq!(refused.status, Some(2), "{refused:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "other\n");
    let run = kizz_in(work.path(), &["skill", "--install", "skills", "--force"]);
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), stub());
}

/// `<dir>/kizz` as a regular file, and `<dir>/kizz/SKILL.md` as a directory: status
/// 2 and an error that names the path, with and without `--force`.
#[test]
fn install_fails_on_paths_of_the_wrong_kind() {
    let work = tempfile::tempdir().unwrap();
    fs::create_dir(work.path().join("files")).unwrap();
    fs::write(work.path().join("files/kizz"), "a file\n").unwrap();
    fs::create_dir_all(work.path().join("dirs/kizz/SKILL.md")).unwrap();
    for (dir, named) in [("files", "files/kizz"), ("dirs", "dirs/kizz/SKILL.md")] {
        for force in [false, true] {
            let mut args = vec!["skill", "--install", dir];
            if force {
                args.push("--force");
            }
            let run = kizz_in(work.path(), &args);
            assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
            assert_eq!(run.stdout, "", "{args:?}: {run:?}");
            assert!(run.stderr.contains(named), "{args:?}: {run:?}");
        }
    }
    assert_eq!(
        fs::read_to_string(work.path().join("files/kizz")).unwrap(),
        "a file\n"
    );
    assert_eq!(entries(&work.path().join("dirs/kizz/SKILL.md")).len(), 0);
}

/// `--force` without `--install` is a usage error, and prints no skill.
#[test]
fn force_without_install_is_a_usage_error() {
    let run = kizz(&["skill", "--force"]);
    assert_eq!(run.status, Some(2));
    assert!(
        run.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert!(String::from_utf8_lossy(&run.stderr).contains("--install"));
    assert!(!run.left_files);
}

/// The stub's frontmatter and copyright comment are the full skill's, byte for
/// byte; its body names `kizz skill` and holds no placeholder, no version and no
/// `run(`.
#[test]
fn the_stub_shares_the_frontmatter_and_states_no_rule() {
    let stub = stub();
    let source = source();
    let (stub_head, stub_body) = stub.split_once(&format!("{COPYRIGHT}\n")).unwrap();
    let (source_head, _) = source.split_once(&format!("{COPYRIGHT}\n")).unwrap();
    assert!(stub_head.starts_with("---\n"));
    assert_eq!(stub_head, source_head);
    assert!(stub_body.contains("`kizz skill`"), "{stub}");
    assert!(!stub.contains("{{"), "{stub}");
    assert!(!stub_body.contains("run("), "{stub}");
    assert!(
        !stub_body
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .any(|word| word.contains('.') && word.chars().any(|c| c.is_ascii_digit())),
        "a version number: {stub}"
    );
}

/// The page of the site that `build/gen_skill_docs.py` generates starts with the
/// Zola front matter and the generated comment, and ends with exactly what
/// `kizz skill` prints without its frontmatter. The generator runs with
/// `python3 -I`, an environment that holds only `PATH`, and `--out` in a
/// temporary directory, so it writes nothing into the worktree.
#[test]
fn the_generated_page_ends_with_the_printed_skill_body() {
    let run = kizz(&["skill"]);
    assert_eq!(run.status, Some(0));
    let printed = String::from_utf8(run.stdout).unwrap();
    let after_open = printed
        .strip_prefix("---\n")
        .expect("the frontmatter is first");
    let (_, body) = after_open
        .split_once("\n---\n")
        .expect("the frontmatter ends");

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/gen_skill_docs.py");
    let work = tempfile::tempdir().unwrap();
    let out = work.path().join("skill");
    let mut command = Command::new("python3");
    command.arg("-I").arg(&script).arg("--out").arg(&out);
    command.env_clear().current_dir(work.path());
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let output = command.output().expect("run python3");
    assert!(
        output.status.success(),
        "{}: {}",
        script.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(entries(&out), ["_index.md"]);
    let page = fs::read_to_string(out.join("_index.md")).unwrap();
    assert!(
        page.starts_with("+++\ntitle = \"Agent skill\"\nweight = 6\n+++\n"),
        "{page}"
    );
    assert!(
        page.contains(
            "<!-- Generated from crates/kizz/skill/SKILL.md by build/gen_skill_docs.py. \
             Do not edit by hand. -->"
        ),
        "{page}"
    );
    assert!(
        page.ends_with(body),
        "the page does not end with the skill's body:\n{page}"
    );
    assert!(!page.contains(VERSION_PLACEHOLDER), "{page}");
}

/// The repository's own `.agents/skills/kizz/SKILL.md` is, byte for byte, what
/// `kizz skill --install` writes into a temporary directory.
#[test]
fn the_repository_skill_is_the_installed_stub() {
    let work = tempfile::tempdir().unwrap();
    let run = kizz_in(work.path(), &["skill", "--install", "skills"]);
    assert_eq!(run.status, Some(0), "{run:?}");
    let installed = fs::read(work.path().join("skills/kizz/SKILL.md")).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.agents/skills/kizz/SKILL.md");
    let committed = fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert!(
        installed == committed,
        "{} differs from the stub that `kizz skill --install` writes; \
         run `kizz skill --install .agents/skills --force` at the repository root",
        path.display()
    );
}
