// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz skill`, which run the built binary, and checks of the
//! skill's source, `crates/kizz/skill/SKILL.md`.
//!
//! Every run gets an explicit environment that holds only `KIZZ_CACHE_DIR`, set to
//! a temporary directory, and runs in another, empty temporary directory.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::string_slice,
    clippy::unwrap_used,
    reason = "test code: the tests assert, read files, scan text and fail on any error"
)]

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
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

/// The base URL of kizz's site, which the skill's links name.
const SITE: &str = "https://sakura-industries-llc.github.io/kizz/";

/// One mention of a kizz command line, with the line of the text it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mention {
    /// The 1-based line of the mention.
    line: usize,
    /// The text of the mention, from `kizz` on.
    text: String,
}

/// The inline code spans of `text` outside fenced blocks, and the lines of fenced
/// `sh` or `text` blocks, each with its 1-based line.
fn code_pieces(text: &str) -> Vec<(usize, String)> {
    let mut pieces = Vec::new();
    let mut fence: Option<(String, bool)> = None;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim_start();
        if let Some((marker, shell)) = &fence {
            if trimmed.starts_with(marker.as_str())
                && trimmed.trim_start_matches('`').trim().is_empty()
            {
                fence = None;
            } else if *shell {
                pieces.push((number, trimmed.to_owned()));
            }
            continue;
        }
        if trimmed.starts_with("```") {
            let marker: String = trimmed.chars().take_while(|c| *c == '`').collect();
            let info = trimmed[marker.len()..]
                .split_whitespace()
                .next()
                .unwrap_or("");
            fence = Some((marker, matches!(info, "sh" | "text")));
            continue;
        }
        let bytes = line.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] != b'`' {
                at += 1;
                continue;
            }
            let run = bytes[at..].iter().take_while(|b| **b == b'`').count();
            let start = at + run;
            let mut end = start;
            let mut closed = None;
            while end < bytes.len() {
                if bytes[end] == b'`' {
                    let len = bytes[end..].iter().take_while(|b| **b == b'`').count();
                    if len == run {
                        closed = Some(end);
                        break;
                    }
                    end += len;
                } else {
                    end += 1;
                }
            }
            match closed {
                Some(close) => {
                    pieces.push((number, line[start..close].trim().to_owned()));
                    at = close + run;
                },
                None => at = start,
            }
        }
    }
    pieces
}

/// Every code piece of `text` that starts with `kizz` followed by a space or the
/// end.
fn mentions(text: &str) -> Vec<Mention> {
    code_pieces(text)
        .into_iter()
        .filter(|(_, piece)| piece == "kizz" || piece.starts_with("kizz "))
        .map(|(line, text)| Mention { line, text })
        .collect()
}

/// Every code piece of `text` that is one flag alone, such as `--explain` or `-v`.
fn bare_flags(text: &str) -> Vec<(usize, String)> {
    code_pieces(text)
        .into_iter()
        .filter(|(_, piece)| is_flag(piece))
        .collect()
}

/// Whether `word` is a flag: `-x` or `--name`, without a value.
fn is_flag(word: &str) -> bool {
    let name = word
        .strip_prefix("--")
        .or_else(|| word.strip_prefix('-'))
        .unwrap_or("");
    word.starts_with('-')
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && (word.starts_with("--") || name.len() == 1)
}

/// A mention split into its global flags, its command words and the flags that
/// follow the command.
#[derive(Debug, Default, PartialEq, Eq)]
struct Parsed {
    /// The flags before the command.
    global: Vec<String>,
    /// The command, and the subcommand of `kizz cache`.
    command: Vec<String>,
    /// The flags after the command.
    flags: Vec<String>,
}

/// Split a mention into words, stopping at `--`, a redirection or a placeholder.
fn parse(mention: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut positionals = 0;
    for word in mention.split_whitespace().skip(1) {
        if word == "--"
            || word.starts_with('<')
            || word.starts_with('>')
            || word.starts_with('|')
            || word.starts_with('&')
            || word.starts_with("2>")
        {
            break;
        }
        if word.starts_with('-') {
            let flag = word.split('=').next().unwrap_or(word).to_owned();
            if parsed.command.is_empty() {
                parsed.global.push(flag);
            } else {
                parsed.flags.push(flag);
            }
            continue;
        }
        let takes_subcommand = parsed.command.first().is_some_and(|c| c == "cache");
        if parsed.command.is_empty() || (takes_subcommand && positionals == 0) {
            if !parsed.command.is_empty() {
                positionals += 1;
            }
            parsed.command.push(word.to_owned());
        } else {
            positionals += 1;
        }
    }
    parsed
}

/// The help of `kizz`'s commands, run once each.
#[derive(Default)]
struct Helps {
    /// The exit status and standard output of `kizz <words> --help`.
    runs: HashMap<Vec<String>, (Option<i32>, String)>,
}

impl Helps {
    /// The exit status and standard output of `kizz <words> --help`.
    fn help(
        &mut self,
        words: &[String],
    ) -> &(Option<i32>, String) {
        self.runs.entry(words.to_vec()).or_insert_with(|| {
            let mut args: Vec<&str> = words.iter().map(String::as_str).collect();
            args.push("--help");
            let run = kizz(&args);
            (
                run.status,
                String::from_utf8_lossy(&run.stdout).into_owned(),
            )
        })
    }

    /// Whether `words` name a command that `kizz` knows and lists: each word is the
    /// first word of a line of its parent's help, and its own help exits with 0.
    fn knows(
        &mut self,
        words: &[String],
    ) -> bool {
        (1..=words.len()).all(|len| {
            let parent = self.help(&words[..len - 1]).1.clone();
            let listed = parent
                .lines()
                .any(|line| line.split_whitespace().next() == Some(words[len - 1].as_str()));
            listed && self.help(&words[..len]).0 == Some(0)
        })
    }

    /// Whether the help of `words` lists `flag`.
    fn lists(
        &mut self,
        words: &[String],
        flag: &str,
    ) -> bool {
        self.help(words)
            .1
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| word == flag)
    }

    /// The help of every command that `kizz --help` and `kizz cache --help` list.
    fn every_command(&mut self) -> Vec<Vec<String>> {
        let mut commands = Vec::new();
        for parent in [vec![], vec!["cache".to_owned()]] {
            let listed: Vec<String> = self
                .help(&parent)
                .1
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .filter(|word| word.chars().all(|c| c.is_ascii_lowercase()))
                .map(str::to_owned)
                .collect();
            for word in listed {
                let mut words = parent.clone();
                words.push(word);
                if self.knows(&words) {
                    commands.push(words);
                }
            }
        }
        commands
    }
}

/// The problems of the mentions and bare flags of `text`, each with its line.
fn mention_problems(
    text: &str,
    helps: &mut Helps,
) -> Vec<String> {
    let mut problems = Vec::new();
    let global: Vec<String> = Vec::new();
    for mention in mentions(text) {
        let parsed = parse(&mention.text);
        let line = mention.line;
        for flag in &parsed.global {
            if !helps.lists(&global, flag) {
                problems.push(format!("line {line}: `{}`: no global {flag}", mention.text));
            }
        }
        if parsed.command.is_empty() {
            continue;
        }
        if !helps.knows(&parsed.command) {
            problems.push(format!(
                "line {line}: `{}`: no command `kizz {}`",
                mention.text,
                parsed.command.join(" ")
            ));
            continue;
        }
        for flag in &parsed.flags {
            if !helps.lists(&parsed.command, flag) && !helps.lists(&global, flag) {
                problems.push(format!("line {line}: `{}`: no option {flag}", mention.text));
            }
        }
    }
    let flags = bare_flags(text);
    if !flags.is_empty() {
        let commands = helps.every_command();
        for (line, flag) in flags {
            let known = helps.lists(&global, &flag)
                || commands.iter().any(|command| helps.lists(command, &flag));
            if !known {
                problems.push(format!("line {line}: `{flag}`: no command has this option"));
            }
        }
    }
    problems
}

/// Every URL of `text` under [`SITE`], with its line.
fn site_links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let mut rest = line;
        while let Some(start) = rest.find(SITE) {
            let tail = &rest[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | '`' | '"' | '\''))
                .unwrap_or(tail.len());
            links.push((index + 1, tail[..end].to_owned()));
            rest = &tail[end..];
        }
    }
    links
}

/// The Zola anchor of a heading's text.
fn zola_anchor(heading: &str) -> String {
    let heading = heading.trim();
    if let Some(open) = heading.rfind("{#")
        && let Some(id) = heading[open + 2..].strip_suffix('}')
    {
        return id.to_owned();
    }
    heading
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// The pages of `docs/content/` that the repository's `.gitignore` excludes because a
/// script generates them, such as `docs/content/skill`.
fn generated_pages(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join(".gitignore"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            line.trim()
                .trim_start_matches('/')
                .strip_prefix("docs/content/")
        })
        .map(|page| page.trim_end_matches('/').to_owned())
        .collect()
}

/// The problems of the links of `text` under [`SITE`], checked against the pages of
/// `root/docs/content/`.
fn link_problems(
    text: &str,
    root: &Path,
) -> Vec<String> {
    let generated = generated_pages(root);
    let content = root.join("docs/content");
    let mut problems = Vec::new();
    for (line, url) in site_links(text) {
        let rest = &url[SITE.len()..];
        let (path, anchor) = match rest.split_once('#') {
            Some((path, anchor)) => (path, Some(anchor)),
            None => (rest, None),
        };
        let path = path.trim_end_matches('/');
        if generated
            .iter()
            .any(|page| path == page || path.starts_with(&format!("{page}/")))
        {
            problems.push(format!("line {line}: {url}: a generated page"));
            continue;
        }
        let candidates: Vec<PathBuf> = if path.is_empty() {
            vec![content.join("_index.md")]
        } else {
            vec![
                content.join(format!("{path}.md")),
                content.join(path).join("_index.md"),
            ]
        };
        let Some(page) = candidates.into_iter().find(|page| page.is_file()) else {
            problems.push(format!("line {line}: {url}: no page under docs/content/"));
            continue;
        };
        if let Some(anchor) = anchor {
            let source = fs::read_to_string(&page).unwrap();
            let found = source
                .lines()
                .filter_map(|text| {
                    let hashes = text.chars().take_while(|c| *c == '#').count();
                    (hashes > 0)
                        .then(|| text[hashes..].strip_prefix(' '))
                        .flatten()
                })
                .any(|heading| zola_anchor(heading) == anchor);
            if !found {
                problems.push(format!(
                    "line {line}: {url}: no heading of {} has the anchor",
                    page.display()
                ));
            }
        }
    }
    problems
}

/// The root of the repository.
fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every command, option and bare flag that the full skill and the stub mention
/// exists in `kizz`'s help, and the mentions include the commands of the
/// workflow, so a broken extraction cannot pass by finding nothing.
#[test]
fn the_skill_mentions_only_commands_and_flags_that_exist() {
    let mut helps = Helps::default();
    let skill = expected();
    let stub = stub();
    let mut problems = Vec::new();
    for (name, text) in [("SKILL.md", &skill), ("stub.md", &stub)] {
        for problem in mention_problems(text, &mut helps) {
            problems.push(format!("{name}: {problem}"));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");

    let found: BTreeSet<String> = mentions(&skill)
        .into_iter()
        .chain(mentions(&stub))
        .map(|mention| mention.text)
        .collect();
    let commands: BTreeSet<String> = found
        .iter()
        .map(|text| parse(text).command.join(" "))
        .collect();
    for command in ["build", "run", "why", "execute", "skill"] {
        assert!(
            commands.contains(command),
            "no `kizz {command}` in {found:#?}"
        );
    }
    assert!(found.contains("kizz build fix ci"), "{found:#?}");
    let flags: BTreeSet<String> = found
        .iter()
        .flat_map(|text| {
            let parsed = parse(text);
            parsed.global.into_iter().chain(parsed.flags)
        })
        .chain(bare_flags(&skill).into_iter().map(|(_, flag)| flag))
        .collect();
    for flag in ["-v", "--explain"] {
        assert!(flags.contains(flag), "no {flag} in {flags:#?}");
    }
}

/// Every link of the full skill and the stub to kizz's site names a tracked page
/// under `docs/content/`, and a heading of it when it has a fragment.
#[test]
fn the_skill_links_only_to_tracked_pages_and_headings() {
    let root = repository();
    let skill = expected();
    assert!(!site_links(&skill).is_empty(), "no link in the skill");
    let mut problems = Vec::new();
    for (name, text) in [("SKILL.md", &skill), ("stub.md", &stub())] {
        for problem in link_problems(text, &root) {
            problems.push(format!("{name}: {problem}"));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The checks report a wrong command, a wrong option, a wrong bare flag, a link to
/// a missing or generated page and a link with a missing anchor, each with its
/// line, and pass a text with only valid mentions and links.
#[test]
fn the_mention_and_link_checks_report_wrong_mentions() {
    let mut helps = Helps::default();
    let root = repository();

    let valid = "Run `kizz build fix ci`, then `kizz -v why <name>`.\n\
                 Use `--explain` or `-v`, and `kizz cache clean`.\n\
                 ```sh\n\
                 kizz execute --compact --output=deps.txt -- sh -c 'x --bogus'\n\
                 ```\n\
                 See <https://sakura-industries-llc.github.io/kizz/guide/run/>,\n\
                 [this](https://sakura-industries-llc.github.io/kizz/guide/recommended-usage/#prefer-steps-to-inline-shell-scripts)\n\
                 and [the reference](https://sakura-industries-llc.github.io/kizz/reference/).\n";
    assert_eq!(mention_problems(valid, &mut helps), Vec::<String>::new());
    assert_eq!(link_problems(valid, &root), Vec::<String>::new());
    assert_eq!(mentions(valid).len(), 4, "{:?}", mentions(valid));

    let wrong = "\n`kizz frobnicate`\n`kizz build --no-such-flag fix`\n`--no-such-bare-flag`\n\
                 `kizz graph`\n`kizz cache frobnicate`\n";
    let problems = mention_problems(wrong, &mut helps);
    assert_eq!(problems.len(), 5, "{problems:#?}");
    assert!(
        problems[0].starts_with("line 2: `kizz frobnicate`"),
        "{problems:#?}"
    );
    assert!(
        problems[1].starts_with("line 3: `kizz build --no-such-flag fix`"),
        "{problems:#?}"
    );
    assert!(problems[1].contains("--no-such-flag"), "{problems:#?}");
    assert!(
        problems[2].starts_with("line 5: `kizz graph`"),
        "{problems:#?}"
    );
    assert!(
        problems[3].starts_with("line 6: `kizz cache frobnicate`"),
        "{problems:#?}"
    );
    assert!(
        problems[4].starts_with("line 4: `--no-such-bare-flag`"),
        "{problems:#?}"
    );

    let links = "https://sakura-industries-llc.github.io/kizz/guide/no-such-page/\n\
                 https://sakura-industries-llc.github.io/kizz/guide/run/#no-such-heading\n\
                 https://sakura-industries-llc.github.io/kizz/skill/\n";
    let problems = link_problems(links, &root);
    assert_eq!(problems.len(), 3, "{problems:#?}");
    assert!(
        problems[0].starts_with("line 1:") && problems[0].contains("no page"),
        "{problems:#?}"
    );
    assert!(
        problems[1].starts_with("line 2:") && problems[1].contains("anchor"),
        "{problems:#?}"
    );
    assert!(
        problems[2].starts_with("line 3:") && problems[2].contains("generated"),
        "{problems:#?}"
    );
}
