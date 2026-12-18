// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the rule that the `.kizz.json` of the directory where kizz
//! runs is never a dependency ("Never a dependency" in the architecture): a step
//! that lists that directory, probes the file, or reads it stays cached when the
//! file appears, changes, or disappears; a command's write of it makes no last
//! writer and no learned-order edge; a task program's write of it fails the task
//! at once and writes nothing; and its accesses are counted as ignored. A
//! `.kizz.json` in any other directory is an ordinary file.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an explicit environment that holds only
//! `KIZZ_CACHE_DIR` and `PATH`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    path::PathBuf,
    process::{Command, Stdio},
};

use kizz_store::{LastWriter, LearnedOrder, Store};
use serde_json::Value;
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` every run of `kizz` gets.
const PATH: &str = "/usr/bin:/bin";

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

/// A project and a cache, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

impl Project {
    /// A project with an empty cache and no file.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        })
    }

    /// Write the `kizz.md` of the directory `dir` with one task of target `ci` for
    /// each name and arguments of `tasks`: the arguments are the Starlark text of the
    /// task's one `run()` call.
    fn kizz_md(
        &self,
        dir: &str,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for &(name, arguments) in tasks {
            write!(
                content,
                "# {name}\n\n```starlark {name} tags=[ci] runnable\nenv.inherit(\"PATH\")\nrun({arguments})\n```\n\n"
            )?;
        }
        self.write(&format!("{dir}/kizz.md"), &content)
    }

    /// Write the `kizz.md` of the project's top directory with one task of target
    /// `ci` whose program is `source`.
    fn program(
        &self,
        source: &str,
    ) -> TestResult {
        self.write(
            "kizz.md",
            &format!("# Program\n\n```starlark task-1 tags=[ci]\n{source}```\n"),
        )
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.root.join(relative.trim_start_matches('/'));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Remove `relative` from the project.
    fn remove(
        &self,
        relative: &str,
    ) -> TestResult {
        fs::remove_file(self.root.join(relative))?;
        Ok(())
    }

    /// Run `kizz --color never --no-banner` with `args` in the directory `dir` of the
    /// project, with the project's cache, `PATH`, and no other environment.
    fn run(
        &self,
        dir: &str,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner"])
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .current_dir(self.root.join(dir))
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Build `ci` in the directory `dir`, assert that it succeeds, and return its
    /// final line.
    fn build(
        &self,
        dir: &str,
    ) -> TestResult<String> {
        let run = self.run(dir, &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        Ok(support::final_line(&run.stdout))
    }
}

/// The final line of a successful build of `tasks` tasks of which `ran` ran.
fn succeeded(
    tasks: usize,
    ran: usize,
) -> String {
    let noun = if tasks == 1 { "task" } else { "tasks" };
    format!(
        "build succeeded: {tasks} {noun}, 0 failed, {ran} ran, {} cached",
        tasks.saturating_sub(ran)
    )
}

/// The Starlark arguments of a `run()` call of `sh -c` with `script`, the writer
/// a test needs, with its reason.
fn shell(script: &str) -> String {
    format!(
        "\"sh\", \"-c\", {script:?}, inline_shell_reason = \"never-a-dependency test: the shell script is the step \
         under test or the simplest stand-in for one\""
    )
}

/// The tasks that list the directory where kizz runs, probe its `.kizz.json`, and
/// read it.
const TOUCHING: [(&str, &str); 3] = [
    ("list", r#""ls", "-a""#),
    ("probe", r#""test", "-e", ".kizz.json", expect = [0, 1]"#),
    ("read", r#""cat", ".kizz.json", expect = [0, 1]"#),
];

/// A step that lists the directory where kizz runs, one that probes its
/// `.kizz.json`, and one that reads it stay cached when the file appears, changes,
/// and disappears; the probe and the read count their access to it as ignored.
#[test]
fn touching_the_run_directory_file_stays_cached() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &TOUCHING)?;
    assert_eq!(project.build("")?, succeeded(3, 3));
    let why = project.run("", &["why"])?;
    assert_eq!(why.status, Some(0), "{why:?}");
    let ignored: Vec<&str> = why
        .stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ignored accesses: "))
        .collect();
    assert_eq!(ignored, ["0", "1", "1"], "{why:?}");

    for change in ["appears", "changes", "disappears"] {
        match change {
            "appears" => project.write(".kizz.json", "{\"$format\": 1}")?,
            "changes" => project.write(".kizz.json", "{\"$format\": 1, \"other\": true}")?,
            _ => project.remove(".kizz.json")?,
        }
        assert_eq!(project.build("")?, succeeded(3, 0), "the file {change}");
    }
    Ok(())
}

/// A build right after one that created `.kizz.json`, by learning an order, runs
/// nothing again, although a task lists the directory where kizz runs.
#[test]
fn the_build_after_the_file_is_created_runs_nothing() -> TestResult {
    let project = Project::new()?;
    let generate = shell("echo made > out.txt");
    project.kizz_md("", &[
        ("test", r#""cat", "out.txt""#),
        ("generate", &generate),
        ("list", r#""ls", "-a""#),
    ])?;
    project.build("")?;
    assert!(project.root.join(".kizz.json").exists());
    assert_eq!(project.build("")?, succeeded(3, 0));
    Ok(())
}

/// The greatest pass of the `task` records of `stdout`, the output of `kizz build
/// --json`: the last pass in which a task ran.
fn last_pass_that_ran(stdout: &str) -> TestResult<u64> {
    let mut last = 0;
    for record in support::untimed_records(stdout)? {
        if record.get("type") == Some(&Value::from("task")) {
            let pass = record
                .get("pass")
                .and_then(Value::as_u64)
                .ok_or("a task record without a pass")?;
            last = last.max(pass);
        }
    }
    Ok(last)
}

/// A task that writes the file of the directory where kizz runs is no last writer
/// of it, and a task that reads it before gets no learned-order edge, so the build
/// takes one pass, and the next one runs nothing.
#[test]
fn a_write_of_the_file_makes_no_last_writer_and_no_edge() -> TestResult {
    let project = Project::new()?;
    let write = shell("echo '{\"$format\": 1}' > .kizz.json");
    project.kizz_md("", &[
        ("read", r#""cat", ".kizz.json", expect = [0, 1]"#),
        ("write", &write),
    ])?;
    let first = project.run("", &["build", "--json", "ci"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(last_pass_that_ran(&first.stdout)?, 1, "{first:?}");

    let store = Store::open(project.cache.path())?;
    {
        let txn = store.read()?;
        let writers: Vec<PathBuf> = txn
            .scan::<LastWriter>(&[])?
            .into_iter()
            .map(|(key, _)| key.0)
            .collect();
        assert!(
            !writers.contains(&project.root.join(".kizz.json")),
            "{writers:?}"
        );
        for (task, order) in txn.scan::<LearnedOrder>(&[])? {
            assert!(order.producers.is_empty(), "{task:?}: {order:?}");
        }
    }
    store.close()?;
    assert_eq!(project.build("")?, succeeded(2, 0));
    Ok(())
}

/// A step that reads `sub/.kizz.json` depends on it, and a step that lists `sub/`
/// sees it appear and disappear: both run again.
#[test]
fn a_subdirectory_file_is_an_ordinary_file() -> TestResult {
    let project = Project::new()?;
    project.write("sub/keep", "")?;
    project.kizz_md("", &[(
        "read",
        r#""cat", "sub/.kizz.json", expect = [0, 1]"#,
    )])?;
    project.write("sub/.kizz.json", "one")?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    project.write("sub/.kizz.json", "two")?;
    assert_eq!(project.build("")?, succeeded(1, 1));

    project.kizz_md("", &[("list", r#""ls", "-a", "sub""#)])?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    project.remove("sub/.kizz.json")?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    project.write("sub/.kizz.json", "three")?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    assert_eq!(project.build("")?, succeeded(1, 0));
    Ok(())
}

/// With kizz run in `sub/`, `sub/.kizz.json` is the file that is never a
/// dependency, and the `.kizz.json` of the directory above is an ordinary file.
#[test]
fn the_run_directory_decides_which_file_is_ignored() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("sub", &[
        ("list", r#""ls", "-a""#),
        ("parent", r#""cat", "../.kizz.json", expect = [0, 1]"#),
    ])?;
    assert_eq!(project.build("sub")?, succeeded(2, 2));
    project.write("sub/.kizz.json", "{\"$format\": 1}")?;
    assert_eq!(project.build("sub")?, succeeded(2, 0));
    project.write(".kizz.json", "{\"$format\": 1}")?;
    assert_eq!(project.build("sub")?, succeeded(2, 1));
    assert_eq!(project.build("sub")?, succeeded(2, 0));
    Ok(())
}

/// The sorted entries of the project's top directory.
fn entries(project: &Project) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(&project.root)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Run `args` in the project's top directory, assert that the task failed with
/// the error of a write of `path`, which kizz owns, and that the top directory
/// holds what it held before.
fn fails_owned(
    project: &Project,
    args: &[&str],
    path: &str,
) -> TestResult {
    let before = entries(project)?;
    let run = project.run("", args)?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(
        output.contains(&format!("cannot write {path}: kizz owns this file")),
        "{output}"
    );
    assert_eq!(entries(project)?, before, "{output}");
    Ok(())
}

/// `fs.write()` and `fs.write_json()` of the run directory's `.kizz.json`, by its
/// name, with `./` and by its absolute path, fail the task at the call, with an
/// error that names the file and says that kizz owns it, and write nothing: an
/// absent file stays absent, and a present one, which already holds exactly the
/// text, stays byte for byte. No temporary file is left, and the statement after
/// the write never runs.
#[test]
fn a_task_program_write_of_the_file_fails_the_task() -> TestResult {
    let project = Project::new()?;
    let owned = project.root.join(".kizz.json");
    let absolute = owned.display().to_string();
    for present in [false, true] {
        if present {
            project.write(".kizz.json", "{}\n")?;
        }
        for spelling in [".kizz.json", "./.kizz.json", absolute.as_str()] {
            for call in [
                format!("fs.write({spelling:?}, \"{{}}\\n\")"),
                format!("fs.write_json({spelling:?}, {{}})"),
            ] {
                project.program(&format!("{call}\nfs.write(\"after.txt\", \"y\")\n"))?;
                fails_owned(&project, &["build", "--no-save-preload", "ci"], &absolute)?;
                if present {
                    assert_eq!(fs::read_to_string(&owned)?, "{}\n", "{call}");
                } else {
                    assert!(!owned.exists(), "{call}");
                }
            }
        }
    }

    project.write(
        "kizz.md",
        "# Write\n\n```starlark write runnable\nfs.write(\".kizz.json\", \"x\")\n```\n",
    )?;
    fails_owned(&project, &["run", "write"], &absolute)?;
    assert_eq!(fs::read_to_string(&owned)?, "{}\n");
    Ok(())
}

/// `fs.write()` and `fs.write_json()` of `sub/.kizz.json` write it, as any file.
#[test]
fn a_task_program_writes_a_subdirectory_file() -> TestResult {
    let project = Project::new()?;
    project.program("fs.write(\"sub/.kizz.json\", \"x\")\n")?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    assert_eq!(
        fs::read_to_string(project.root.join("sub/.kizz.json"))?,
        "x"
    );
    project.program("fs.write_json(\"sub/.kizz.json\", {\"a\": 1})\n")?;
    assert_eq!(project.build("")?, succeeded(1, 1));
    assert_eq!(
        fs::read_to_string(project.root.join("sub/.kizz.json"))?,
        "{\n  \"a\": 1\n}\n"
    );
    Ok(())
}
