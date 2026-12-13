// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz list`, `kizz run <name> --help`, and `kizz build <tag>
//! --help`.
//!
//! Every run uses a temporary `KIZZ_CACHE_DIR` that must remain empty because discovery
//! and help never touch the cache.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, lock and print"
)]

use std::{fs, io, os::unix::fs::symlink, path::Path, process::Command};

/// Global options for plain, deterministic output.
const PLAIN: [&str; 2] = ["--color", "never"];

/// Output of one `kizz` invocation.
#[derive(Debug)]
struct Run {
    /// Exit code, or `None` if killed by a signal.
    status: Option<i32>,
    /// Captured stdout.
    stdout: String,
    /// Captured stderr.
    stderr: String,
}

/// Run `kizz` in `dir` with an isolated cache that must remain empty.
fn kizz(
    dir: &Path,
    args: &[&str],
) -> io::Result<Run> {
    let cache = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .current_dir(dir)
        .output()?;
    if fs::read_dir(cache.path())?.next().is_some() {
        return Err(io::Error::other(format!(
            "kizz {args:?} wrote to the cache"
        )));
    }
    Ok(Run {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Run `kizz --color never list` with `extra` arguments in `dir`.
fn list(
    dir: &Path,
    extra: &[&str],
) -> io::Result<Run> {
    let mut args = PLAIN.to_vec();
    args.push("list");
    args.extend_from_slice(extra);
    kizz(dir, &args)
}

/// Write `content` to `path` under `root`, creating parent directories.
fn write(
    root: &Path,
    path: &str,
    content: &str,
) -> io::Result<()> {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)
}

/// Fixture `kizz.md` demonstrating tags, runnable tasks, doc sections, tag docs, and
/// plain documentation code blocks.
const TOP: &str = "# Project

## Tag: ci

Runs all continuous integration checks.

## Build the library

Compiles the library crate.

```starlark build-lib tags=[ci,check]
run(\"make\")
```

## Notes

Plain example block (no warning):

```starlark
x = 1
```

Named block with neither tags nor runnable (warns):

```starlark orphan
x = 1
```

````markdown
```starlark nested tags=[ci]
nested = True
```
````

~~~starlark lint tags=[lint] runnable
run(\"lint\")
~~~
";

/// Build the multi-directory fixture tree in `root`.
fn fixture(root: &Path) -> io::Result<()> {
    write(root, "kizz.md", TOP)?;
    write(
        root,
        ".hidden/kizz.md",
        "# Hidden\n\n```starlark hidden tags=[ci]\n```\n",
    )?;
    write(root, ".git/HEAD", "ref: refs/heads/main\n")?;
    write(root, ".gitignore", "ignored/\nkizz.md\n")?;
    write(
        root,
        "ignored/kizz.md",
        "# Ignored\n\n```starlark ignored tags=[docs]\n```\n",
    )?;
    write(
        root,
        "a/kizz.md",
        "# A\n\n```starlark a tags=[check]\n```\n",
    )?;
    write(root, "a/b/kizz.md", "# B\n\n```starlark b tags=[ci]\n```\n")?;
    write(
        root,
        "real/kizz.md",
        "# Real\n\n```starlark real tags=[release]\n```\n",
    )?;
    write(root, "README.md", "```starlark readme tags=[ci]\n```\n")?;
    symlink("real", root.join("alias"))?;
    symlink("a/b", root.join("zz"))?;
    fs::create_dir(root.join("b"))?;
    symlink("../a/kizz.md", root.join("b/kizz.md"))?;
    symlink("..", root.join("a/up"))?;
    symlink("missing", root.join("dangling"))
}

/// `kizz list --raw` lists every discovered task in deterministic default order, with
/// warnings for recursive links and unreachable named blocks.
#[test]
fn raw_lists_every_task_with_warnings() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).unwrap();

    let run = list(dir.path(), &["--raw"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        "\
kizz.md:11 (Build the library) [ci, check]
kizz.md:35 (Notes) [lint] runnable; runnable, not interactive
.hidden/kizz.md:3 (Hidden) [ci]
a/kizz.md:3 (A) [check]
a/b/kizz.md:3 (B) [ci]
alias/kizz.md:3 (Real) [release]
ignored/kizz.md:3 (Ignored) [docs]
7 tasks in 6 kizz.md files.
",
        "{run:?}"
    );
    assert!(
        run.stderr.contains("skipped the symbolic link a/up"),
        "{run:?}"
    );
    assert!(
        run.stderr
            .contains("this named starlark block has neither tags nor `runnable`"),
        "{run:?}"
    );

    // Default `kizz list` shows runnable tasks and build tags with tag docs.
    let overview = list(dir.path(), &[]).unwrap();
    assert_eq!(overview.status, Some(0), "{overview:?}");
    assert!(overview.stdout.contains("Runnable tasks:"), "{overview:?}");
    assert!(overview.stdout.contains("Build tags:"), "{overview:?}");
    assert!(
        overview
            .stdout
            .contains("Runs all continuous integration checks."),
        "{overview:?}"
    );
}

/// `kizz list` filters by multiple space-separated tags (case-insensitively).
#[test]
fn lists_the_tasks_selected_by_multiple_tags() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).unwrap();

    let run = list(dir.path(), &["--raw", "LINT", "docs"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains("kizz.md:35 (Notes) [lint]"), "{run:?}");
    assert!(
        run.stdout.contains("ignored/kizz.md:3 (Ignored) [docs]"),
        "{run:?}"
    );
    assert!(
        run.stdout.contains("2 of 7 tasks selected by `lint docs`."),
        "{run:?}"
    );
}

/// `kizz list` in a subdirectory discovers only tasks at or below that directory.
#[test]
fn lists_only_the_current_directory_and_below() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).unwrap();

    let run = list(&dir.path().join("a/b"), &["--raw"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains("kizz.md:3 (B) [ci]"), "{run:?}");
    assert!(run.stdout.contains("1 task in 1 kizz.md file."), "{run:?}");
}

/// An empty directory succeeds with 0 tasks.
#[test]
fn an_empty_directory_lists_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let run = list(dir.path(), &["--raw"]).unwrap();
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, "0 tasks in 0 kizz.md files.\n");
    assert_eq!(run.stderr, "");
}

/// Configuration errors (invalid tag, invalid option, interactive with tags) exit 2.
#[test]
fn configuration_errors_exit_with_status_2() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "kizz.md",
        "# Bad\n\n```starlark a tags=[bad!]\n```\n\n\
         ```starlark b tags=[ci] interactive\n```\n\n\
         ```starlark c color=red runnable\n```\n",
    )
    .unwrap();
    let run = list(dir.path(), &[]).unwrap();
    assert_eq!(run.status, Some(2), "{run:?}");
    assert!(run.stderr.contains("bad!"), "{run:?}");
    assert!(
        run.stderr.contains("cannot be combined with `tags=`"),
        "{run:?}"
    );
    assert!(
        run.stderr.contains("unknown task attribute `color=red`"),
        "{run:?}"
    );
}

/// Invalid tag expressions on the CLI exit with status 2.
#[test]
fn malformed_expressions_are_usage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let run = list(dir.path(), &["ci+check"]).unwrap();
    assert_eq!(run.status, Some(2), "{run:?}");
    assert!(run.stderr.contains("invalid tag expression"), "{run:?}");
}

/// `kizz run <name> --help` and `kizz build <tag> --help` render Markdown documentation.
#[test]
fn contextual_help_renders_task_and_tag_markdown() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "kizz.md",
        "# Demo\n\n## Tag: ci\n\nRuns all **CI** checks.\n\n\
         ## Install tools\n\nInstalls pinned tools with `mise`.\n\n\
         ```starlark install-tools runnable cache=never\nrun(\"mise\", \"install\")\n```\n\n\
         ## Lint\n\nRuns Clippy.\n\n\
         ```starlark clippy tags=[ci] runnable doc=\"Lint\"\nrun(\"cargo\", \"clippy\")\n```\n",
    )
    .unwrap();

    let task_help = kizz(dir.path(), &[
        "--color",
        "never",
        "run",
        "install-tools",
        "--help",
    ])
    .unwrap();
    assert_eq!(task_help.status, Some(0), "{task_help:?}");
    assert!(task_help.stdout.contains("install-tools"), "{task_help:?}");
    assert!(task_help.stdout.contains("Install tools"), "{task_help:?}");
    assert!(
        task_help
            .stdout
            .contains("Installs pinned tools with mise."),
        "{task_help:?}"
    );

    let tag_help = kizz(dir.path(), &["--color", "never", "build", "CI", "--help"]).unwrap();
    assert_eq!(tag_help.status, Some(0), "{tag_help:?}");
    assert!(tag_help.stdout.contains("Tag: ci"), "{tag_help:?}");
    assert!(
        tag_help.stdout.contains("Runs all CI checks."),
        "{tag_help:?}"
    );
    assert!(tag_help.stdout.contains("clippy"), "{tag_help:?}");

    // Bare `kizz run` lists runnable tasks.
    let bare_run = kizz(dir.path(), &["--color", "never", "run"]).unwrap();
    assert_eq!(bare_run.status, Some(0), "{bare_run:?}");
    assert!(bare_run.stdout.contains("install-tools"), "{bare_run:?}");
    assert!(bare_run.stdout.contains("clippy"), "{bare_run:?}");
}
