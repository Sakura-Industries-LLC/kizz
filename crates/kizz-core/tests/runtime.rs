// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The Starlark runtime of task programs, with a fake step executor.
//!
//! Each test writes its `kizz.md` and modules into a temporary directory, parses
//! the task block, loads and runs its program, and checks the step specifications
//! the fake executor received, the lines the program printed, and the failure;
//! for equivalent forms of `run()`'s list and tuple arguments, it also checks the
//! step keys that `kizz_core::step_key` derives from the specifications.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, borrow cells, lock and print"
)]

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use kizz_core::{
    NetworkPolicy, NetworkRule, PrintSink, ProgramHash, SocketPattern, SocketsPolicy, StepError,
    StepExecutor, StepOutcome, StepSpec, TaskFailure, TaskInfo, TaskProgram, TaskRun,
    UncheckedExit, parse_tasks,
};
use kizz_trace::{AbsolutePath, AccessKind, Accesses, CaptureMode, CapturedOutput, Termination};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The script of a fake executor: the outcome of each step, from its specification.
type Script = dyn Fn(&StepSpec) -> Result<StepOutcome, StepError>;

/// A step executor that records every step and answers from a script.
struct FakeExecutor {
    /// The steps received, in order.
    steps: RefCell<Vec<StepSpec>>,
    /// The outcome of each step.
    script: Box<Script>,
}

impl FakeExecutor {
    /// An executor whose steps all exit with status 0 and write their arguments to
    /// standard output.
    fn new() -> Self {
        Self::scripted(|step| {
            Ok(outcome(
                Termination::Exited(0),
                step.capture,
                step.argv.join(" ").as_bytes(),
                b"",
            ))
        })
    }

    /// An executor that answers with `script`.
    fn scripted(script: impl Fn(&StepSpec) -> Result<StepOutcome, StepError> + 'static) -> Self {
        Self {
            steps: RefCell::new(Vec::new()),
            script: Box::new(script),
        }
    }

    /// The steps received, in order.
    fn steps(&self) -> Vec<StepSpec> {
        self.steps.borrow().clone()
    }
}

impl StepExecutor for FakeExecutor {
    fn execute(
        &self,
        step: &StepSpec,
    ) -> Result<StepOutcome, StepError> {
        self.steps.borrow_mut().push(step.clone());
        (self.script)(step)
    }
}

/// The first argument of `step`, after the program.
fn first_argument(step: &StepSpec) -> &str {
    step.argv.get(1).map_or("", String::as_str)
}

/// An outcome with the output in the shape of `capture`: `stdout` and `stderr`
/// separately, or both in order.
fn outcome(
    termination: Termination,
    capture: CaptureMode,
    stdout: &[u8],
    stderr: &[u8],
) -> StepOutcome {
    let output = match capture {
        CaptureMode::Split => {
            CapturedOutput::Split {
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            }
        },
        CaptureMode::Merged => {
            CapturedOutput::Merged {
                output: [stdout, stderr].concat(),
            }
        },
    };
    StepOutcome {
        termination,
        output,
        cached: false,
    }
}

/// Collects the lines programs print.
#[derive(Default)]
struct Printed {
    /// The lines, in order.
    lines: RefCell<Vec<String>>,
}

impl Printed {
    /// The lines printed so far.
    fn lines(&self) -> Vec<String> {
        self.lines.borrow().clone()
    }
}

impl PrintSink for Printed {
    fn print_line(
        &self,
        line: &str,
    ) {
        self.lines.borrow_mut().push(line.to_owned());
    }
}

/// A project directory with one `kizz.md`.
struct Fixture {
    /// The project directory.
    dir: TempDir,
}

impl Fixture {
    /// An empty project directory.
    fn new() -> TestResult<Self> {
        Ok(Self {
            dir: tempfile::tempdir()?,
        })
    }

    /// The project directory.
    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult<PathBuf> {
        let path = self.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Write `markdown` as the project's `kizz.md` and return its first task,
    /// selected by `ci`.
    fn task(
        &self,
        markdown: &str,
    ) -> TestResult<TaskInfo> {
        let file = self.write("kizz.md", markdown)?;
        let parsed = parse_tasks(&file, Path::new("kizz.md"), markdown);
        if !parsed.errors.is_empty() {
            return Err(format!("configuration errors: {:?}", parsed.errors).into());
        }
        let task = parsed.tasks.first().ok_or("no task in the fixture")?;
        Ok(TaskInfo::new(task, &["ci".to_owned()])?)
    }

    /// A task with the heading `Build it` and no name, tagged `ci check`, whose block
    /// is `source`.
    fn block(
        &self,
        source: &str,
    ) -> TestResult<TaskInfo> {
        self.task(&format!(
            "# Build it\n\n```starlark build-it tags=[ci,check]\n{source}```\n"
        ))
    }
}

/// Load the program of `task`, which must load.
fn load(task: TaskInfo) -> TestResult<(TaskProgram, Accesses)> {
    let load = TaskProgram::load(task, &Printed::default());
    Ok((load.program?, load.accesses))
}

/// Load and run the program of `task`, which must load, returning its result and
/// printed lines.
fn run(
    task: TaskInfo,
    executor: &FakeExecutor,
) -> TestResult<(Result<(), TaskFailure>, Vec<String>)> {
    let printed = Printed::default();
    let program = TaskProgram::load(task, &printed).program?;
    let result = program.run(&BTreeMap::new(), executor, &printed).result;
    Ok((result, printed.lines()))
}

/// The message of a program failure.
fn program_message(result: Result<(), TaskFailure>) -> TestResult<String> {
    match result {
        Err(TaskFailure::Program { message }) => Ok(message),
        other => Err(format!("expected a program failure, got {other:?}").into()),
    }
}

/// The program hash of `task`.
fn hash(task: TestResult<TaskInfo>) -> TestResult<ProgramHash> {
    Ok(load(task?)?.0.hash())
}

/// With `expect = None`, `run()` returns whatever the exit status, and the program
/// sees `rc` and `signal`.
#[test]
fn without_expect_run_always_returns() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let termination = if step.argv.first().is_some_and(|program| program == "fails") {
            Termination::Exited(3)
        } else {
            Termination::Signaled(9)
        };
        Ok(outcome(termination, step.capture, b"", b""))
    });
    let task = fixture.block(
        "a = run(\"fails\")\nprint(a.rc, a.signal)\nb = run(\"killed\", expect = None)\nprint(b.rc, \
         b.signal)\n",
    )?;
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, ["build-it: 3 None", "build-it: None 9"]);
    Ok(())
}

/// With an `expect` list, an exit code in the list returns, and the task fails on
/// any other exit code or a signal, with the command, its exit status, and its
/// captured output.
#[test]
fn expect_fails_the_task_only_on_unexpected_exit_codes() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let termination = match first_argument(step) {
            "one" => Termination::Exited(1),
            "two" => Termination::Exited(2),
            _ => Termination::Signaled(15),
        };
        Ok(outcome(
            termination,
            step.capture,
            b"partial out\n",
            b"bad \xff err\n",
        ))
    });

    let task = fixture.block("r = run(\"tool\", \"one\", expect = [0, 1])\nprint(r.rc)\n")?;
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, ["build-it: 1"]);

    let task = fixture.block(
        "run(\"tool\", \"one\", expect = [0, 1])\nrun(\"tool\", \"two\", expect = [0, \
         1])\nprint(\"not reached\")\n",
    )?;
    let (result, printed) = run(task, &executor)?;
    assert_eq!(printed, Vec::<String>::new());
    let Err(TaskFailure::UnexpectedExit { exit, message }) = result else {
        panic!("expected an unexpected exit, got {result:?}");
    };
    assert_eq!(exit.argv, ["tool", "two"]);
    assert_eq!(exit.termination, Termination::Exited(2));
    assert_eq!(exit.expect, [0, 1]);
    assert_eq!(exit.output, CapturedOutput::Split {
        stdout: b"partial out\n".to_vec(),
        stderr: b"bad \xff err\n".to_vec(),
    });
    assert!(
        message.contains("run(): command `tool two`: exit code 2, which `expect` does not accept"),
        "{message}"
    );
    let shown = TaskFailure::UnexpectedExit { exit, message }.to_string();
    let replaced = format!("--- stderr ---\nbad {} err\n", char::REPLACEMENT_CHARACTER);
    for part in [
        "command `tool two`: exit code 2, but `expect` accepts exit code 0 or 1",
        "--- stdout ---\npartial out\n",
        &replaced,
    ] {
        assert!(shown.contains(part), "{part:?} in {shown}");
    }

    let task = fixture.block("run(\"tool\", \"signal\", expect = [0, 1])\n")?;
    let (result, _) = run(task, &executor)?;
    let Err(TaskFailure::UnexpectedExit { exit, .. }) = result else {
        panic!("expected an unexpected exit, got {result:?}");
    };
    assert_eq!(exit.termination, Termination::Signaled(15));
    Ok(())
}

/// Captured output passed through arguments, `stdin`, or the environment reaches
/// the next step's specification.
#[test]
fn captured_output_reaches_the_next_step() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let stdout: &[u8] = if step.argv.first().is_some_and(|program| program == "git") {
            b"v1.2.3\n"
        } else {
            b""
        };
        Ok(outcome(Termination::Exited(0), step.capture, stdout, b""))
    });
    let task = fixture.block(
        "version = run(\"git\", \"describe\").stdout.strip()\nrun(\"echo\", version)\nrun(\"cat\", \
         stdin = version)\nrun(\"env\", env = {\"VERSION\": version})\n",
    )?;
    let (result, _) = run(task, &executor)?;
    result?;
    let steps = executor.steps();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[1].argv, ["echo", "v1.2.3"]);
    assert_eq!(
        steps[2].stdin,
        kizz_core::StepStdin::Text("v1.2.3".to_owned())
    );
    assert_eq!(
        steps[3].env,
        BTreeMap::from([("VERSION".to_owned(), "v1.2.3".to_owned())])
    );
    Ok(())
}

/// The step specification carries every `run()` parameter, `cwd` resolves against
/// the task directory, and every task starts with an empty environment.
#[test]
fn the_step_specification_carries_every_parameter() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"prog\")\nrun(\"prog\", \"a b\", \"c\", stdin = \"input\", env = {\"A\": \"1\", \
         \"B\": None}, cwd = \"sub/dir\", capture = \"merged\", stream = True, always = True, \
         ignore = [\"*.log\", \"tmp/**\"], track = [\"/proc/cpuinfo\"], timestamps = True, machine \
         = [\"memory\", \"kernel\", \"memory\"], expect = [0, 2])\nrun(\"prog\", cwd = \
         \"/elsewhere\")\n",
    )?;
    let dir = AbsolutePath::new(fixture.path())?;
    let (result, _) = run(task, &executor)?;
    result?;
    assert_eq!(executor.steps(), [
        StepSpec {
            argv: vec!["prog".to_owned()],
            stdin: kizz_core::StepStdin::None,
            env: BTreeMap::new(),
            cwd: dir.clone(),
            capture: CaptureMode::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            network: NetworkPolicy::Deny,
            sockets: SocketsPolicy::Deny,
            ignore: vec![],
            track: vec![],
            timestamps: false,
            machine: vec![],
            expect: None,
            inline_shell_reason: None,
        },
        StepSpec {
            argv: vec!["prog".to_owned(), "a b".to_owned(), "c".to_owned()],
            stdin: kizz_core::StepStdin::Text("input".to_owned()),
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            cwd: dir.join("sub/dir"),
            capture: CaptureMode::Merged,
            stream: true,
            always: true,
            untraced: false,
            interactive: false,
            network: NetworkPolicy::Deny,
            sockets: SocketsPolicy::Deny,
            ignore: vec!["*.log".to_owned(), "tmp/**".to_owned()],
            track: vec!["/proc/cpuinfo".to_owned()],
            timestamps: true,
            machine: vec!["kernel".to_owned(), "memory".to_owned()],
            expect: Some(vec![0, 2]),
            inline_shell_reason: None,
        },
        StepSpec {
            argv: vec!["prog".to_owned()],
            stdin: kizz_core::StepStdin::None,
            env: BTreeMap::new(),
            cwd: AbsolutePath::new("/elsewhere")?,
            capture: CaptureMode::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            network: NetworkPolicy::Deny,
            sockets: SocketsPolicy::Deny,
            ignore: vec![],
            track: vec![],
            timestamps: false,
            machine: vec![],
            expect: None,
            inline_shell_reason: None,
        },
    ]);
    Ok(())
}

/// `stdin` takes text, bytes, which pass unchanged, and a `file`, which resolves
/// against the task directory, not against `cwd`, and need not exist here.
#[test]
fn stdin_takes_text_bytes_or_a_file() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"cat\", stdin = \"text\")\nrun(\"cat\", stdin = b\"\\xff\\x00a\")\nrun(\"cat\", \
         stdin = fs.file(\"in.txt\"), cwd = \"sub\")\nrun(\"cat\", stdin = \
         fs.file(\"/abs/in.txt\"))\nrun(\"cat\", stdin = None)\n",
    )?;
    let dir = AbsolutePath::new(fixture.path())?;
    let (result, _) = run(task, &executor)?;
    result?;
    let given: Vec<kizz_core::StepStdin> = executor
        .steps()
        .into_iter()
        .map(|step| step.stdin)
        .collect();
    assert_eq!(given, [
        kizz_core::StepStdin::Text("text".to_owned()),
        kizz_core::StepStdin::Bytes(vec![0xFF, 0, b'a']),
        kizz_core::StepStdin::File(dir.join("in.txt")),
        kizz_core::StepStdin::File(AbsolutePath::new("/abs/in.txt")?),
        kizz_core::StepStdin::None,
    ]);
    Ok(())
}

/// A `stdin` that is no string, bytes or `file`, such as an int, a list or a
/// `run()` result, fails the task with the accepted kinds named, and the step
/// does not run.
#[test]
fn a_stdin_of_another_type_fails_with_the_accepted_kinds() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, kind) in [
        ("run(\"cat\", stdin = 1)\n", "int"),
        ("run(\"cat\", stdin = [\"a\"])\n", "list"),
        ("r = run(\"echo\")\nrun(\"cat\", stdin = r)\n", "run_result"),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        let expected = format!("run(): stdin must be a string, bytes or a file, not {kind}");
        assert!(message.contains(&expected), "{expected:?} in {message}");
        assert!(
            executor.steps().iter().all(|step| step.argv[0] != "cat"),
            "{source}"
        );
    }
    Ok(())
}

/// An `inline_shell_reason` of 20 characters after trimming is accepted and
/// reaches the step of an inline shell trimmed; no reason, `None`, or a reason on
/// a call that is not an inline shell gives none.
#[test]
fn an_inline_shell_reason_of_twenty_characters_reaches_the_step_trimmed() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"sh\", \"-c\", \"true\", inline_shell_reason = \"  twenty characters!!!\\n\")\n\
         run(\"sh\", \"-c\", \"true\", inline_shell_reason = \"\u{e9}\u{e9}\u{e9}\u{e9}\u{e9} \
         fifteen more c\")\nrun(\"true\")\nrun(\"true\", inline_shell_reason = None)\n\
         run(\"true\", inline_shell_reason = \"a reason that is not needed\")\n",
    )?;
    let (result, _) = run(task, &executor)?;
    result?;
    let given: Vec<Option<String>> = executor
        .steps()
        .into_iter()
        .map(|step| step.inline_shell_reason)
        .collect();
    assert_eq!(given, [
        Some("twenty characters!!!".to_owned()),
        Some("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9} fifteen more c".to_owned()),
        None,
        None,
        None,
    ]);
    Ok(())
}

/// An `inline_shell_reason` of 19 characters, an empty string or a string of
/// white space fails with the minimum and the length named, and an int fails with
/// the type named; the step does not run.
#[test]
fn a_short_or_mistyped_inline_shell_reason_fails() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        (
            "run(\"sh\", \"-c\", \"true\", inline_shell_reason = \" nineteen characters \")\n",
            &[
                "run(): inline_shell_reason must be at least 20 characters long after trimming \
                 white space, and it has 19",
            ][..],
        ),
        (
            "run(\"sh\", \"-c\", \"true\", inline_shell_reason = \"\")\n",
            &[
                "run(): inline_shell_reason must be at least 20 characters long after trimming \
               white space, and it has 0",
            ],
        ),
        (
            "run(\"sh\", \"-c\", \"true\", inline_shell_reason = \"    \\t\\n          \")\n",
            &[
                "run(): inline_shell_reason must be at least 20 characters long after trimming \
               white space, and it has 0",
            ],
        ),
        (
            "run(\"sh\", \"-c\", \"true\", inline_shell_reason = 1)\n",
            &[
                "Type of parameter `inline_shell_reason` doesn't match",
                "actual `int",
            ],
        ),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        for part in expected {
            assert!(message.contains(part), "{part:?} in {message}");
        }
        assert!(executor.steps().is_empty(), "{source}");
    }
    Ok(())
}

/// A shell given an inline script without `inline_shell_reason` fails the task at
/// the call, with the shell, how the script was given, the section's URL, the
/// keyword and the location; the executor receives no step. `interactive` and
/// `untraced` calls are checked too.
#[test]
fn an_inline_shell_without_a_reason_fails_before_anything_runs() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, shell, how) in [
        ("x = 1\nrun(\"sh\", \"-c\", \"true\")\n", "`sh`", "`-c`"),
        (
            "x = 1\nrun(\"sh\", stdin = \"echo hi\")\n",
            "`sh`",
            "no script file",
        ),
        (
            "x = 1\nrun(\"/bin/bash\", \"-s\", stdin = \"echo hi\")\n",
            "`bash`",
            "`-s`",
        ),
        (
            "x = 1\nrun(\"bash\", \"-ec\", \"true\", untraced = True)\n",
            "`bash`",
            "`-c`",
        ),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        for part in [
            shell,
            how,
            kizz_core::shell::INLINE_SHELL_URL,
            "inline_shell_reason=",
            // The call is on the second line of the block, line 5 of `kizz.md`.
            "kizz.md:5",
        ] {
            assert!(message.contains(part), "{part:?} in {message}");
        }
        assert_eq!(executor.steps(), [], "{source}");
    }
    let executor = FakeExecutor::new();
    let task = fixture.task(
        "# Shell\n\n```starlark shell interactive\nrun(\"zsh\", \"-c\", \"true\", interactive = \
         True)\n```\n",
    )?;
    let message = program_message(run(task, &executor)?.0)?;
    assert!(
        message.contains(kizz_core::shell::INLINE_SHELL_URL),
        "{message}"
    );
    assert!(message.contains("kizz.md:4"), "the location in {message}");
    assert_eq!(executor.steps(), []);
    Ok(())
}

/// A shell with a reason, a shell that runs a script file, and a shell whose
/// `stdin` is a file reach the executor; only the first keeps a reason.
#[test]
fn a_shell_with_a_reason_or_a_script_file_runs() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("script.sh", "echo hi\n")?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"sh\", \"-c\", \"true\", inline_shell_reason = \"12345678901234567890\")\n\
         run(\"sh\", \"script.sh\")\nrun(\"sh\", stdin = fs.file(\"script.sh\"))\n\
         run(\"sh\", \"-s\", stdin = fs.file(\"script.sh\"))\n",
    )?;
    let (result, _) = run(task, &executor)?;
    result?;
    let steps = executor.steps();
    assert_eq!(steps.len(), 4);
    let reasons: Vec<Option<String>> = steps
        .into_iter()
        .map(|step| step.inline_shell_reason)
        .collect();
    assert_eq!(reasons, [
        Some("12345678901234567890".to_owned()),
        None,
        None,
        None,
    ]);
    Ok(())
}

/// The URL constant ends with the anchor of the heading of
/// `docs/content/guide/recommended-usage.md` that it names.
#[test]
fn the_inline_shell_url_names_a_heading_of_the_recommended_usage() -> TestResult {
    let guide = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/guide/recommended-usage.md"),
    )?;
    let url = kizz_core::shell::INLINE_SHELL_URL;
    let (page, anchor) = url.split_once('#').ok_or("no anchor in the URL")?;
    assert!(page.ends_with("/guide/recommended-usage/"), "{url}");
    let found = guide
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .any(|heading| {
            let slug: String = heading
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-')
                .map(|c| if c == ' ' { '-' } else { c })
                .collect();
            slug == anchor
        });
    assert!(found, "no heading with the anchor {anchor:?}");
    assert!(guide.contains("\n## Prefer steps to inline shell scripts\n"));
    Ok(())
}

/// The example of the inline-shell error in `docs/content/reference/starlark.md`
/// is the message that the constants of `kizz_core::shell` give for `sh -c`.
#[test]
fn the_reference_shows_the_inline_shell_error_as_kizz_gives_it() -> TestResult {
    let reference = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/reference/starlark.md"),
    )?;
    let argv = ["sh", "-c", "true"].map(str::to_owned);
    let shell = kizz_core::shell::inline_shell(&argv, &kizz_core::step::StepStdin::None)
        .ok_or("`sh -c` is not an inline shell")?;
    let expected = format!(
        "error: run(): this call runs {shell} and gives no inline_shell_reason. {} {}. {}",
        kizz_core::shell::INLINE_SHELL_ADVICE,
        kizz_core::shell::INLINE_SHELL_URL,
        kizz_core::shell::INLINE_SHELL_REASON_ADVICE,
    );
    assert!(
        reference.lines().any(|line| line.trim() == expected),
        "no line {expected:?} in starlark.md"
    );
    Ok(())
}

/// Invalid `run()` calls fail the task: no program, an unknown capture mode, an
/// unknown parameter, a `timestamps` value that is not a boolean, an unknown
/// `machine` part, and a step the executor cannot run.
#[test]
fn invalid_run_calls_fail_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        ("run()\n", "run() needs a program"),
        (
            "run(\"p\", capture = \"both\")\n",
            "capture must be \"split\" or \"merged\"",
        ),
        ("run(\"p\", shell = True)\n", "shell"),
        (
            "run(\"p\", timestamps = \"yes\")\n",
            "Type of parameter `timestamps` doesn't match, expected `bool`",
        ),
        (
            "run(\"p\", machine = [\"kernel\", \"cpu\"])\n",
            "run(): machine has no part \"cpu\"; the parts are kernel, limits, affinity, \
             memory, filesystem and disk",
        ),
        ("run(\"missing\")\n", "run(): no such program: missing"),
    ] {
        let executor = FakeExecutor::scripted(|step| {
            Err(StepError::new(format!(
                "no such program: {}",
                step.argv.join(" ")
            )))
        });
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
    }
    Ok(())
}

/// `timestamps = "yes"` fails the task with Starlark's argument check, which names
/// the parameter, before any step runs.
#[test]
fn a_timestamps_value_that_is_not_a_boolean_fails_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block("run(\"p\", timestamps = \"yes\")\n")?;
    let message = program_message(run(task, &executor)?.0)?;
    assert!(
        message.contains("Type of parameter `timestamps` doesn't match, expected `bool`"),
        "{message}"
    );
    assert_eq!(executor.steps(), []);
    Ok(())
}

/// An unknown `machine` part fails the task with an error that lists every part,
/// before any step runs, and so does a value that is not a list of strings.
#[test]
fn an_unknown_machine_part_fails_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        (
            "run(\"p\", machine = [\"Kernel\"])\n",
            "run(): machine has no part \"Kernel\"; the parts are kernel, limits, affinity, \
             memory, filesystem and disk",
        ),
        (
            "run(\"p\", machine = \"kernel\")\n",
            "Type of parameter `machine` doesn't match",
        ),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
        assert_eq!(executor.steps(), []);
    }
    Ok(())
}

/// `network` takes a boolean, or a list or tuple of rules, an empty one included;
/// no argument is `network=False`.
#[test]
fn network_takes_a_boolean_or_a_list_of_rules() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"p\")\nrun(\"p\", network = False)\nrun(\"p\", network = True)\nrun(\"p\", network \
         = [])\nrun(\"p\", network = [\"1.2.3.4\", \"dogs.com\", \"UDP:1.1.2.3:1234\", \
         \"TCP:[2001:db8::1]:22\"])\nrun(\"p\", network = (\"udp:8.8.8.8:53\",))\nrun(\"p\", \
         network = [\"TCP:140.82.112.0/20:22\", \"UDP:[2a0a:a440::/29]:443\", \
         \"2a0a:a440::/29\"])\n",
    )?;
    let (result, _) = run(task, &executor)?;
    result?;
    let rule = |text: &str| NetworkRule::parse(text);
    let steps = executor.steps();
    // The policy is in no step key: every step has the key of the first.
    let program = hash(fixture.block("run(\"p\")\n"))?;
    let first = steps.first().ok_or("no step")?;
    let key = kizz_core::step_key(program, first, 0)?;
    for step in &steps {
        assert_eq!(kizz_core::step_key(program, step, 0)?, key);
    }
    let policies: Vec<NetworkPolicy> = steps.into_iter().map(|step| step.network).collect();
    assert_eq!(policies, [
        NetworkPolicy::Deny,
        NetworkPolicy::Deny,
        NetworkPolicy::AllowAll,
        NetworkPolicy::Rules(vec![]),
        NetworkPolicy::Rules(vec![
            rule("ANY:1.2.3.4:443")?,
            rule("ANY:dogs.com:443")?,
            rule("UDP:1.1.2.3:1234")?,
            rule("TCP:[2001:db8::1]:22")?,
        ]),
        NetworkPolicy::Rules(vec![rule("UDP:8.8.8.8:53")?]),
        NetworkPolicy::Rules(vec![
            rule("TCP:140.82.112.0/20:22")?,
            rule("UDP:[2a0a:a440::/29]:443")?,
            rule("ANY:[2a0a:a440::/29]:443")?,
        ]),
    ]);
    Ok(())
}

/// A `network` value of another type, an element that is not a string, and an
/// invalid rule, a wildcard included, fail the task at evaluation with the file,
/// the line and the rule, before any step runs.
#[test]
fn an_invalid_network_value_fails_the_task_with_its_location() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        (
            "x = 1\nrun(\"p\", network = \"dogs.com\")\n",
            "run(): network must be True, False, or a list or tuple of rules, not string",
        ),
        (
            "x = 1\nrun(\"p\", network = None)\n",
            "run(): network must be True, False, or a list or tuple of rules, not NoneType",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"dogs.com\", 443])\n",
            "run(): network rule 2 is of type int, not a string",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"*.dogs.com\"])\n",
            "run(): network rule \"*.dogs.com\": the host \"*.dogs.com\" is a wildcard",
        ),
        (
            "x = 1\nrun(\"p\", network = (\"http:1.2.3.4:5\",))\n",
            "run(): network rule \"http:1.2.3.4:5\": unknown protocol \"http\"",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"2001:db8:::22\"])\n",
            "an IPv6 address with a port needs brackets",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"1.2.3.4:0\"])\n",
            "run(): network rule \"1.2.3.4:0\": the port is 0",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"TCP:140.82.112.1/20:22\"])\n",
            "run(): network rule \"TCP:140.82.112.1/20:22\": the block \"140.82.112.1/20\" has \
             host bits set; the block of that prefix is \"140.82.112.0/20\"",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"10.0.0.0/33\"])\n",
            "run(): network rule \"10.0.0.0/33\": the prefix \"33\" is not a number from 0 to 32",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"[2a0a::/129]:22\"])\n",
            "the prefix \"129\" is not a number from 0 to 128",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"example.com/24\"])\n",
            "run(): network rule \"example.com/24\": the host name \"example.com\" takes no prefix",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"::ffff:10.0.0.0/104\"])\n",
            "write the IPv4 block \"10.0.0.0/8\"",
        ),
        (
            "x = 1\nrun(\"p\", network = [\"*.dogs.com/24\"])\n",
            "is a wildcard",
        ),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
        // The call is on the second line of the block, line 5 of `kizz.md`.
        assert!(message.contains("kizz.md:5"), "the location in {message}");
        assert_eq!(executor.steps(), []);
    }
    Ok(())
}

/// `sockets` takes a boolean, or a list or tuple of patterns, an empty one
/// included; no argument is `sockets=False`. The policy is in no step key.
#[test]
fn sockets_takes_a_boolean_or_a_list_of_patterns() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "run(\"p\")\nrun(\"p\", sockets = False)\nrun(\"p\", sockets = True)\nrun(\"p\", sockets \
         = [])\nrun(\"p\", sockets = [\"/run/user/*/ssh-agent.socket\", \"@kizz*\", \
         \"/tmp/**\"])\nrun(\"p\", sockets = (\"/var/run/nscd/socket\",))\n",
    )?;
    let (result, _) = run(task, &executor)?;
    result?;
    let pattern = |text: &str| SocketPattern::parse(text);
    let steps = executor.steps();
    let program = hash(fixture.block("run(\"p\")\n"))?;
    let first = steps.first().ok_or("no step")?;
    let key = kizz_core::step_key(program, first, 0)?;
    for step in &steps {
        assert_eq!(kizz_core::step_key(program, step, 0)?, key);
    }
    let policies: Vec<SocketsPolicy> = steps.into_iter().map(|step| step.sockets).collect();
    assert_eq!(policies, [
        SocketsPolicy::Deny,
        SocketsPolicy::Deny,
        SocketsPolicy::AllowAll,
        SocketsPolicy::Patterns(vec![]),
        SocketsPolicy::Patterns(vec![
            pattern("/run/user/*/ssh-agent.socket")?,
            pattern("@kizz*")?,
            pattern("/tmp/**")?,
        ]),
        SocketsPolicy::Patterns(vec![pattern("/var/run/nscd/socket")?]),
    ]);
    Ok(())
}

/// A `sockets` value of another type, an element that is not a string, and an
/// invalid pattern fail the task at evaluation with the file, the line and the
/// pattern, before any step runs.
#[test]
fn an_invalid_sockets_value_fails_the_task_with_its_location() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        (
            "x = 1\nrun(\"p\", sockets = 1)\n",
            "run(): sockets must be True, False, or a list or tuple of patterns, not int",
        ),
        (
            "x = 1\nrun(\"p\", sockets = \"/tmp/x\")\n",
            "run(): sockets must be True, False, or a list or tuple of patterns, not string",
        ),
        (
            "x = 1\nrun(\"p\", sockets = [\"/a\", 2])\n",
            "run(): sockets pattern 2 is of type int, not a string",
        ),
        (
            "x = 1\nrun(\"p\", sockets = [\"relative\"])\n",
            "run(): sockets pattern \"relative\": a pattern must be an absolute path",
        ),
        (
            "x = 1\nrun(\"p\", sockets = [\"\"])\n",
            "run(): sockets pattern \"\": the pattern is empty",
        ),
        (
            "x = 1\nrun(\"p\", sockets = (\"@\",))\n",
            "run(): sockets pattern \"@\": an abstract socket pattern needs a name after `@`",
        ),
        (
            "x = 1\nrun(\"p\", sockets = [\"/tmp/[ab\"])\n",
            "run(): sockets pattern \"/tmp/[ab\": ",
        ),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
        // The call is on the second line of the block, line 5 of `kizz.md`.
        assert!(message.contains("kizz.md:5"), "the location in {message}");
        assert_eq!(executor.steps(), []);
    }
    Ok(())
}

/// The result has `stdout` and `stderr` only with `split`, `output` only with
/// `merged`, and `cached`; output is decoded as UTF-8 with invalid bytes replaced.
#[test]
fn result_attributes_follow_the_capture_mode() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let mut outcome = outcome(
            Termination::Exited(0),
            step.capture,
            b"ok \xff\xfe\n",
            b"warn\n",
        );
        outcome.cached = step.argv.first().is_some_and(|program| program == "cached");
        Ok(outcome)
    });
    let task = fixture.block(
        "s = run(\"cached\")\nprint(hasattr(s, \"stdout\"), hasattr(s, \"stderr\"), hasattr(s, \
         \"output\"), s.cached)\nprint(s.stdout.replace(\"\\n\", \"|\"), s.stderr.replace(\"\\n\", \
         \"|\"))\nm = run(\"fresh\", capture = \"merged\")\nprint(hasattr(m, \"stdout\"), \
         hasattr(m, \"stderr\"), hasattr(m, \"output\"), m.cached)\nprint(m.output.replace(\"\\n\", \
         \"|\"))\n",
    )?;
    let (result, printed) = run(task, &executor)?;
    result?;
    let invalid = char::REPLACEMENT_CHARACTER.to_string().repeat(2);
    assert_eq!(printed, [
        "build-it: True True False True".to_owned(),
        format!("build-it: ok {invalid}| warn|"),
        "build-it: False False True False".to_owned(),
        format!("build-it: ok {invalid}|warn|"),
    ]);
    Ok(())
}

/// The raw captured output is `stdout_bytes` and `stderr_bytes` with `split` and
/// `output_bytes` with `merged`, of the type `bytes`, unchanged where it is not
/// UTF-8, from a run and from the cache alike; `dir()`, `hasattr` and `getattr`
/// know them, a name of the other mode is an error, and `str()`, equality and
/// `json.encode` stay as they were without them.
#[test]
fn bytes_attributes_hold_the_raw_output() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let mut outcome = outcome(
            Termination::Exited(0),
            step.capture,
            b"ok \xff\xfe\n",
            b"\x00\xc3",
        );
        outcome.cached = step.argv.first().is_some_and(|program| program == "cached");
        Ok(outcome)
    });
    let task = fixture.block(
        "for program in [\"cached\", \"fresh\"]:\n    s = run(program)\n    print(dir(s), \
         hasattr(s, \"stdout_bytes\"), hasattr(s, \"stderr_bytes\"), hasattr(s, \
         \"output_bytes\"))\n    print(type(s.stdout_bytes), s.stdout_bytes == b\"ok \\xff\\xfe\\n\", \
         getattr(s, \"stderr_bytes\") == b\"\\x00\\xc3\", s.cached)\n    print(str(s))\n    \
         print(json.encode(s))\n    m = run(program, capture = \"merged\")\n    print(dir(m), \
         hasattr(m, \"stdout_bytes\"), hasattr(m, \"output_bytes\"))\n    \
         print(type(m.output_bytes), m.output_bytes == b\"ok \\xff\\xfe\\n\\x00\\xc3\")\n    \
         print(json.encode(m))\nprint(run(\"fresh\") == run(\"fresh\"))\n",
    )?;
    let (result, printed) = run(task, &executor)?;
    result?;
    let ok = format!(
        "ok {}\\n",
        char::REPLACEMENT_CHARACTER.to_string().repeat(2)
    );
    let err = format!("\\u0000{}", char::REPLACEMENT_CHARACTER);
    let err_debug = format!("\\0{}", char::REPLACEMENT_CHARACTER);
    let mut expected = Vec::new();
    for cached in [true, false] {
        let flag = if cached { "True" } else { "False" };
        let json = if cached { "true" } else { "false" };
        expected.extend([
            "build-it: [\"cached\", \"rc\", \"signal\", \"stderr\", \"stderr_bytes\", \"stdout\", \
             \"stdout_bytes\"] True True False"
                .to_owned(),
            format!("build-it: bytes True True {flag}"),
            format!(
                "build-it: run_result(rc=0, signal=None, stdout=\"{ok}\", stderr=\"{err_debug}\", \
                 cached={flag})"
            ),
            format!(
                "build-it: {{\"rc\":0,\"signal\":null,\"stdout\":\"{ok}\",\"stderr\":\"{err}\",\
                 \"cached\":{json}}}"
            ),
            "build-it: [\"cached\", \"output\", \"output_bytes\", \"rc\", \"signal\"] False True"
                .to_owned(),
            "build-it: bytes True".to_owned(),
            format!(
                "build-it: {{\"rc\":0,\"signal\":null,\"output\":\"{ok}{err}\",\"cached\":{json}}}"
            ),
        ]);
    }
    expected.push("build-it: True".to_owned());
    assert_eq!(printed, expected);

    for (source, name) in [
        ("s = run(\"fresh\")\nx = s.output_bytes\n", "output_bytes"),
        (
            "m = run(\"fresh\", capture = \"merged\")\nx = m.stdout_bytes\n",
            "stdout_bytes",
        ),
        (
            "m = run(\"fresh\", capture = \"merged\")\nx = m.stderr_bytes\n",
            "stderr_bytes",
        ),
    ] {
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(name), "{name} in {message}");
    }
    Ok(())
}

/// Top-level `if` and `for` work, `json.encode` and `json.decode` are available,
/// and `print` output is prefixed with the task's heading when it has no name, or
/// with its location when it has neither, one line at a time.
#[test]
fn extended_dialect_json_and_prefixed_print() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::new();
    let task = fixture.block(
        "for name in [\"a\", \"b\"]:\n    if name == \"b\":\n        print(\"got\", \
         name)\nprint(json.encode({\"k\": [1, True]}))\nprint(json.decode('{\"x\": \
         2}')[\"x\"])\nprint(\"two\\nlines\")\n",
    )?;
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, [
        "build-it: got b",
        "build-it: {\"k\":[1,true]}",
        "build-it: 2",
        "build-it: two",
        "build-it: lines",
    ]);

    let task = fixture.task("```starlark task-2 tags=[ci]\nprint(\"no heading\")\n```\n")?;
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, ["task-2: no heading"]);
    Ok(())
}

/// `fail()` fails the task with its message and the Starlark stack.
#[test]
fn fail_fails_the_task_with_message_and_stack() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block(
        "def check(size):\n    if size > 1:\n        fail(\"too big: \" + str(size))\n\ncheck(2)\n",
    )?;
    let message = program_message(run(task, &FakeExecutor::new())?.0)?;
    for part in ["too big: 2", "Traceback", "in check", "kizz.md:8"] {
        assert!(message.contains(part), "{part:?} in {message}");
    }
    Ok(())
}

/// A Starlark error fails the task with its message and the Starlark stack, with
/// line numbers of the `kizz.md`.
#[test]
fn starlark_errors_fail_the_task_with_message_and_stack() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block("def pick(items):\n    return items[3]\n\npick([1])\n")?;
    let message = program_message(run(task, &FakeExecutor::new())?.0)?;
    for part in [
        "out of bound",
        "Traceback",
        "in <module>",
        "return items[3]",
        "kizz.md:5",
        "kizz.md:7",
    ] {
        assert!(message.contains(part), "{part:?} in {message}");
    }
    Ok(())
}

/// `task` describes the running task, in the block and in module functions: a task
/// without `name=` has the name `None` and its heading as `task.heading`, and
/// `task.args` is an empty list under a build.
#[test]
fn task_values_match_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("lib/info.star", "def heading():\n    return task.heading\n")?;
    let task = fixture.block(
        "load(\"lib/info.star\", \"heading\")\nprint(task.dir)\nprint(task.file)\nprint(task.line, \
         task.name, task.heading, heading())\nprint(task.tags, task.selected, task.args)\n",
    )?;
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    let dir = fixture.path().display().to_string();
    assert_eq!(printed, [
        format!("build-it: {dir}"),
        format!("build-it: {dir}/kizz.md"),
        "build-it: 3 build-it Build it Build it".to_owned(),
        "build-it: [\"ci\", \"check\"] [\"ci\"] []".to_owned(),
    ]);

    let task =
        fixture.task("```starlark task-3 tags=[ci]\nprint(task.name, task.heading)\n```\n")?;
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, ["task-3: task-3 None"]);
    Ok(())
}

/// `task.name` is the name that `name=` gives, in the block and in module
/// functions, and `print` output is prefixed with the name, not the heading; a
/// named task without a heading has the heading `None`.
#[test]
fn task_names_come_from_the_name_option() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("lib/info.star", "def name():\n    return task.name\n")?;
    let task = fixture.task(
        "# Lint everything\n\n```starlark lint tags=[ci] runnable cache=never\nload(\"lib/info.star\", \
         \"name\")\nprint(task.name, name(), task.heading)\nprint(task.tags, task.args)\n```\n",
    )?;
    assert_eq!(task.name, "lint");
    assert_eq!(task.heading.as_deref(), Some("Lint everything"));
    assert!(task.cache_never);
    assert!(!task.interactive);
    assert_eq!(task.args, Vec::<String>::new());
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, [
        "lint: lint lint Lint everything",
        "lint: [\"ci\"] []",
    ]);

    let task =
        fixture.task("```starlark deploy runnable\nprint(task.name, task.heading)\n```\n")?;
    assert!(!task.interactive);
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, ["deploy: deploy None"]);

    let task = fixture.task("```starlark greet interactive\nprint(task.name)\n```\n")?;
    assert!(task.interactive);
    Ok(())
}

/// `task.args` is a list of strings that a program can read like any list, and
/// is empty under a build, which runs a task with no arguments.
#[test]
fn task_args_are_an_empty_list_under_a_build() -> TestResult {
    let fixture = Fixture::new()?;
    let task =
        fixture.block("print(type(task.args), len(task.args))\nrun(\"tool\", *task.args)\n")?;
    assert_eq!(task.args, Vec::<String>::new());
    let executor = FakeExecutor::new();
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, ["build-it: list 0"]);
    let argv: Vec<Vec<String>> = executor.steps().into_iter().map(|step| step.argv).collect();
    assert_eq!(argv, [vec!["tool".to_owned()]]);
    Ok(())
}

/// Task options and arguments are not part of the task program, so adding `name=`
/// or `cache=never` to a block, or giving it arguments, keeps its program hash.
#[test]
fn task_options_and_arguments_keep_the_program_hash() -> TestResult {
    let fixture = Fixture::new()?;
    let source = "run(\"tool\")\n";
    let plain = hash(fixture.task(&format!(
        "# T\n\n```starlark task-4 tags=[ci]\n{source}```\n"
    )))?;
    for info in [
        "tool tags=[ci] runnable",
        "tool tags=[ci] cache=never",
        "tool runnable cache=never",
        "x cache=never tags=[ci] runnable",
    ] {
        let options = hash(fixture.task(&format!("# T\n\n```starlark {info}\n{source}```\n")))?;
        assert_eq!(options, plain, "{info}");
    }
    let mut task = fixture.task(&format!(
        "# T\n\n```starlark task-5 tags=[ci]\n{source}```\n"
    ))?;
    task.args = vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(hash(Ok(task))?, plain);
    Ok(())
}

/// `load` takes paths relative to the loading file, absolute paths, and nested
/// loads, and every module read is recorded as an access of the task.
#[test]
fn relative_absolute_and_nested_loads() -> TestResult {
    let fixture = Fixture::new()?;
    let outside = tempfile::tempdir()?;
    let absolute = outside.path().join("abs.star");
    fs::write(&absolute, "greeting = \"hello\"\n")?;
    let a = fixture.write(
        "lib/a.star",
        "load(\"../shared/b.star\", \"b\")\nload(\"c.star\", \"c\")\na = b + c\n",
    )?;
    fixture.write("shared/b.star", "b = 40\n")?;
    let c = fixture.write("lib/c.star", "c = 2\n")?;
    let task = fixture.block(&format!(
        "load(\"lib/a.star\", \"a\")\nload(\"{}\", \"greeting\")\nprint(greeting, a)\n",
        absolute.display()
    ))?;
    let printed = Printed::default();
    let load = TaskProgram::load(task, &printed);
    load.program?
        .run(&BTreeMap::new(), &FakeExecutor::new(), &printed)
        .result?;
    assert_eq!(printed.lines(), ["build-it: hello 42"]);
    let read: Vec<(PathBuf, String)> = load
        .accesses
        .iter()
        .map(|(path, kinds)| (path.as_path().to_path_buf(), kinds.to_string()))
        .collect();
    let lib = fixture.path().join("lib");
    let mut expected = vec![
        (a, AccessKind::Read.name().to_owned()),
        (
            lib.join("../shared/b.star"),
            AccessKind::Read.name().to_owned(),
        ),
        (c, AccessKind::Read.name().to_owned()),
        (absolute, AccessKind::Read.name().to_owned()),
    ];
    expected.sort();
    assert_eq!(read, expected);
    Ok(())
}

/// A module that is missing fails the task, and its path is recorded as a probe;
/// a module that loads itself fails the task too.
#[test]
fn missing_and_cyclic_modules_fail_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block("load(\"lib/missing.star\", \"x\")\n")?;
    let load = TaskProgram::load(task, &Printed::default());
    let Err(failure) = load.program else {
        panic!("a missing module must fail the task");
    };
    assert!(
        failure.to_string().contains("lib/missing.star"),
        "{failure}"
    );
    let missing = AbsolutePath::new(fixture.path().join("lib/missing.star"))?;
    assert_eq!(
        load.accesses.get(&missing).map(|kinds| kinds.to_string()),
        Some(AccessKind::Probe.name().to_owned())
    );

    fixture.write("one.star", "load(\"two.star\", \"two\")\none = 1\n")?;
    fixture.write("two.star", "load(\"one.star\", \"one\")\ntwo = 2\n")?;
    let task = fixture.block("load(\"one.star\", \"one\")\n")?;
    let Err(failure) = TaskProgram::load(task, &Printed::default()).program else {
        panic!("a load cycle must fail the task");
    };
    assert!(failure.to_string().contains("loads itself"), "{failure}");
    Ok(())
}

/// The same sources always give the same program hash, and editing the block, a
/// loaded module, or a module that module loads changes it.
#[test]
fn the_program_hash_covers_the_block_and_every_loaded_module() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("lib/a.star", "load(\"b.star\", \"b\")\na = b\n")?;
    fixture.write("lib/b.star", "b = 1\n")?;
    let source = "load(\"lib/a.star\", \"a\")\nprint(a)\n";

    let first = hash(fixture.block(source))?;
    assert_eq!(hash(fixture.block(source))?, first);

    assert_eq!(
        hash(Fixture::new()?.block("print(1)\n"))?,
        hash(Fixture::new()?.block("print(1)\n"))?,
        "a block without modules hashes the same in any directory"
    );

    assert_ne!(
        hash(fixture.block("load(\"lib/a.star\", \"a\")\nprint(a, a)\n"))?,
        first
    );

    fixture.write("lib/a.star", "load(\"b.star\", \"b\")\na = b + 0\n")?;
    let edited_module = hash(fixture.block(source))?;
    assert_ne!(edited_module, first);

    fixture.write("lib/b.star", "b = 2\n")?;
    let edited_nested = hash(fixture.block(source))?;
    assert_ne!(edited_nested, edited_module);
    assert_ne!(edited_nested, first);

    assert_eq!(first.to_string().len(), 64);
    assert_eq!(first.as_bytes().len(), 32);
    Ok(())
}

/// Calling `run()` while a module loads is an error, and no step runs; functions
/// from modules that call `run()` act on the task that calls them.
#[test]
fn run_while_a_module_loads_is_an_error() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("lib/eager.star", "run(\"too\", \"early\")\n")?;
    let executor = FakeExecutor::new();
    let task = fixture.block("load(\"lib/eager.star\", \"x\")\n")?;
    let Err(failure) = TaskProgram::load(task, &Printed::default()).program else {
        panic!("run() while a module loads must fail the task");
    };
    let message = failure.to_string();
    assert!(
        message.contains("run() cannot be called while the module")
            && message.contains("lib/eager.star is being loaded, outside any task"),
        "{message}"
    );
    assert_eq!(executor.steps(), Vec::<StepSpec>::new());

    fixture.write(
        "lib/build.star",
        "def build(target):\n    return run(\"make\", target, cwd = \"out\", expect = [0])\n",
    )?;
    let task =
        fixture.block("load(\"lib/build.star\", \"build\")\nprint(build(\"all\").stdout)\n")?;
    let (result, printed) = run(task, &executor)?;
    result?;
    assert_eq!(printed, ["build-it: make all"]);
    let steps = executor.steps();
    assert_eq!(steps.len(), 1);
    assert_eq!(
        steps[0].cwd,
        AbsolutePath::new(fixture.path().join("out"))?,
        "cwd resolves against the task directory, not the module's"
    );
    Ok(())
}

/// An executor whose steps end by their program: `fails` exits with code 3,
/// `killed` is killed by signal 9, `cached` exits with code 2 from the cache, and
/// every other program exits with code 0. Each step writes `out` to standard
/// output and `err` to standard error.
fn exits() -> FakeExecutor {
    FakeExecutor::scripted(|step| {
        let program = step.argv.first().map_or("", String::as_str);
        let termination = match program {
            "fails" => Termination::Exited(3),
            "killed" => Termination::Signaled(9),
            "cached" => Termination::Exited(2),
            _ => Termination::Exited(0),
        };
        let mut outcome = outcome(termination, step.capture, b"out\n", b"err\n");
        outcome.cached = program == "cached";
        Ok(outcome)
    })
}

/// Load and run the program of `task`, which must load, returning the whole run
/// and the printed lines.
fn run_whole(
    task: TaskInfo,
    executor: &FakeExecutor,
) -> TestResult<(TaskRun, Vec<String>)> {
    let printed = Printed::default();
    let program = TaskProgram::load(task, &printed).program?;
    let run = program.run(&BTreeMap::new(), executor, &printed);
    Ok((run, printed.lines()))
}

/// The position, command, and termination of each unchecked step of `run`.
fn unchecked(run: &TaskRun) -> Vec<(u32, String, Termination)> {
    run.unchecked
        .iter()
        .map(|exit| (exit.position, exit.command(), exit.termination))
        .collect()
}

/// A non-zero exit whose result the program ignores is unchecked, and so is a
/// command killed by a signal; a zero exit never is. Each unchecked step keeps its
/// position, command, termination, and raw output, and the run still succeeds.
#[test]
fn ignored_non_zero_exits_and_signals_are_unchecked() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block(
        "a = run(\"fails\", \"one\")\nb = run(\"killed\", capture = \"merged\")\nc = \
         run(\"ok\")\n",
    )?;
    let cwd = task.dir.clone();
    let (run, _) = run_whole(task, &exits())?;
    run.result?;
    assert_eq!(run.unchecked, [
        UncheckedExit {
            position: 0,
            argv: vec!["fails".to_owned(), "one".to_owned()],
            cwd: cwd.clone(),
            termination: Termination::Exited(3),
            output: CapturedOutput::Split {
                stdout: b"out\n".to_vec(),
                stderr: b"err\n".to_vec(),
            },
            cached: false,
        },
        UncheckedExit {
            position: 1,
            argv: vec!["killed".to_owned()],
            cwd,
            termination: Termination::Signaled(9),
            output: CapturedOutput::Merged {
                output: b"out\nerr\n".to_vec(),
            },
            cached: false,
        },
    ]);
    Ok(())
}

/// Reading `rc`, `signal`, `getattr(result, "rc")` or `getattr(result, "signal")`
/// checks a result; reading only `stdout`, `stderr`, `output` or `cached`, or
/// their bytes, asking `hasattr`, listing `dir()`, or printing the result does not.
#[test]
fn reading_rc_or_signal_checks_and_reading_output_does_not() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block(
        "a = run(\"fails\", \"rc\")\nb = run(\"killed\", \"signal\")\nc = run(\"fails\", \
         \"getattr\")\nd = run(\"killed\", \"getattr-signal\")\nread = [a.rc, b.signal, \
         getattr(c, \"rc\"), getattr(d, \"signal\")]\nprint(read)\ne = run(\"fails\", \
         \"stdout\")\nprint(e.stdout.strip(), e.stderr.strip(), e.cached, hasattr(e, \"rc\"), \
         hasattr(e, \"signal\"), dir(e))\nprint(str(e).startswith(\"run_result(\"))\nf = \
         run(\"fails\", \"merged\", capture = \"merged\")\nprint(f.output.strip())\ng = \
         run(\"fails\", \"bytes\")\nprint(len(g.stdout_bytes), len(getattr(g, \
         \"stderr_bytes\")))\nh = run(\"fails\", \"merged-bytes\", capture = \
         \"merged\")\nprint(len(h.output_bytes))\n",
    )?;
    let (run, printed) = run_whole(task, &exits())?;
    run.result.clone()?;
    assert_eq!(printed, [
        "build-it: [3, 9, 3, 9]",
        "build-it: out err False True True [\"cached\", \"rc\", \"signal\", \"stderr\", \
         \"stderr_bytes\", \"stdout\", \"stdout_bytes\"]",
        "build-it: True",
        "build-it: out",
        "build-it: err",
        "build-it: 4 4",
        "build-it: 8",
    ]);
    assert_eq!(unchecked(&run), [
        (4, "fails stdout".to_owned(), Termination::Exited(3)),
        (5, "fails merged".to_owned(), Termination::Exited(3)),
        (6, "fails bytes".to_owned(), Termination::Exited(3)),
        (7, "fails merged-bytes".to_owned(), Termination::Exited(3)),
    ]);
    Ok(())
}

/// With `expect = [0, 1]`, nothing is unchecked, whatever the exit: an accepted
/// code returns, and any other code or a signal fails the task as an unexpected
/// exit, never as an unchecked one.
#[test]
fn expect_leaves_nothing_unchecked() -> TestResult {
    let fixture = Fixture::new()?;
    let executor = FakeExecutor::scripted(|step| {
        let termination = match first_argument(step) {
            "one" => Termination::Exited(1),
            "three" => Termination::Exited(3),
            "killed" => Termination::Signaled(15),
            _ => Termination::Exited(0),
        };
        Ok(outcome(termination, step.capture, b"", b""))
    });
    let accepted = fixture.block(
        "run(\"tool\", \"zero\", expect = [0, 1])\nrun(\"tool\", \"one\", expect = [0, 1])\n",
    )?;
    let (run, _) = run_whole(accepted, &executor)?;
    run.result?;
    assert!(run.unchecked.is_empty(), "{:?}", run.unchecked);
    for argument in ["three", "killed"] {
        let task = fixture.block(&format!("run(\"tool\", \"{argument}\", expect = [0, 1])\n"))?;
        let (run, _) = run_whole(task, &executor)?;
        assert!(
            matches!(run.result, Err(TaskFailure::UnexpectedExit { .. })),
            "{argument}: {:?}",
            run.result
        );
        assert!(run.unchecked.is_empty(), "{argument}: {:?}", run.unchecked);
    }
    Ok(())
}

/// A module function that returns a result to its caller, which reads `rc`,
/// checks it; the same function whose caller reads only the output leaves it
/// unchecked.
#[test]
fn a_result_returned_by_a_module_function_is_checked_where_it_is_read() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "lib/tools.star",
        "def tool(name):\n    return run(\"fails\", name)\n",
    )?;
    let task = fixture.block(
        "load(\"lib/tools.star\", \"tool\")\nif tool(\"checked\").rc != 3:\n    fail(\"rc\")\nprint(tool(\"ignored\").stdout.strip())\n",
    )?;
    let (run, printed) = run_whole(task, &exits())?;
    run.result.clone()?;
    assert_eq!(printed, ["build-it: out"]);
    assert_eq!(unchecked(&run), [(
        1,
        "fails ignored".to_owned(),
        Termination::Exited(3)
    )]);
    Ok(())
}

/// A result from the cache counts like any other, and a program that fails still
/// reports what it left unchecked before it failed.
#[test]
fn cached_results_and_failed_programs_report_unchecked_steps() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block("a = run(\"cached\")\nfail(\"stop\")\n")?;
    let (run, _) = run_whole(task, &exits())?;
    let message = program_message(run.result.clone())?;
    assert!(message.contains("stop"), "{message}");
    assert_eq!(run.unchecked.len(), 1, "{:?}", run.unchecked);
    let exit = &run.unchecked[0];
    assert_eq!(exit.termination, Termination::Exited(2));
    assert!(exit.cached);
    Ok(())
}

/// An unchecked step and the failure of `kizz build --fail-unchecked` show each
/// command, its exit status, and its captured output, as an unexpected exit does;
/// the failure's first line names the command that was given `--fail-unchecked`,
/// `kizz build` or `kizz run`, and only its first line depends on it.
#[test]
fn unchecked_failures_show_each_command_status_and_output() -> TestResult {
    let cwd = AbsolutePath::new("/work")?;
    let exits = vec![
        UncheckedExit {
            position: 0,
            argv: vec!["false".to_owned()],
            cwd: cwd.clone(),
            termination: Termination::Exited(1),
            output: CapturedOutput::Split {
                stdout: b"out".to_vec(),
                stderr: Vec::new(),
            },
            cached: false,
        },
        UncheckedExit {
            position: 2,
            argv: vec!["sleep".to_owned(), "9".to_owned()],
            cwd,
            termination: Termination::Signaled(9),
            output: CapturedOutput::Merged {
                output: b"partial\n".to_vec(),
            },
            cached: true,
        },
    ];
    let steps = "command `false`: exit code 1, which the task program never checked: its `run()` \
                 has no `expect`, and the program never read the result's `rc` or \
                 `signal`\n--- stdout ---\nout\n--- stderr ---\ncommand `sleep 9`: killed by \
                 signal 9, which the task program never checked: its `run()` has no `expect`, \
                 and the program never read the result's `rc` or `signal`\n--- output \
                 ---\npartial\n";
    let shown = TaskFailure::Unchecked {
        exits: exits.clone(),
        invoked: "kizz build",
    }
    .to_string();
    assert_eq!(
        shown,
        format!(
            "the task program left 2 non-zero exits unchecked, and `kizz build --fail-unchecked` \
             makes that fail the task\n{steps}"
        )
    );
    let shown = TaskFailure::Unchecked {
        exits,
        invoked: "kizz run",
    }
    .to_string();
    assert_eq!(
        shown,
        format!(
            "the task program left 2 non-zero exits unchecked, and `kizz run --fail-unchecked` \
             makes that fail the task\n{steps}"
        )
    );
    Ok(())
}

/// An executor for the encoding tests, by the step's first argument: `one` exits
/// with code 1 and writes `out` to standard output, `killed` is killed by signal 9
/// after writing `out` and `err`, and `hit` exits with code 0 from the cache after
/// writing `hit` and `warn`.
fn encoded() -> FakeExecutor {
    FakeExecutor::scripted(|step| {
        let (termination, stdout, stderr): (Termination, &[u8], &[u8]) = match first_argument(step)
        {
            "one" => (Termination::Exited(1), b"out\n", b""),
            "killed" => (Termination::Signaled(9), b"out\n", b"err\n"),
            _ => (Termination::Exited(0), b"hit\n", b"warn\n"),
        };
        let mut outcome = outcome(termination, step.capture, stdout, stderr);
        outcome.cached = first_argument(step) == "hit";
        Ok(outcome)
    })
}

/// The encoding rule's first regression: `json.encode` of a result is exactly the
/// text that the struct `run()` returned before encoded to for the same values,
/// an object of `rc`, `signal`, `stdout` and `stderr` or `output`, and `cached`, in
/// that order, for both capture modes, an exit code and a signal, and a run and a
/// cache hit; `fs.write_json` writes the same members with the same values.
#[test]
fn json_encode_gives_the_text_of_the_former_struct() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block(
        "a = run(\"tool\", \"one\")\nb = run(\"tool\", \"killed\", capture = \"merged\")\nc = \
         run(\"tool\", \"hit\")\nd = run(\"tool\", \"killed\")\nfor r in [a, b, c, d]:\n    \
         print(json.encode(r))\nfs.write_json(\"a.json\", a)\nfs.write_json(\"b.json\", \
         b)\nfs.write_json(\"c.json\", c)\n",
    )?;
    let (run, printed) = run_whole(task, &encoded())?;
    run.result.clone()?;
    assert_eq!(printed, [
        r#"build-it: {"rc":1,"signal":null,"stdout":"out\n","stderr":"","cached":false}"#,
        r#"build-it: {"rc":null,"signal":9,"output":"out\nerr\n","cached":false}"#,
        r#"build-it: {"rc":0,"signal":null,"stdout":"hit\n","stderr":"warn\n","cached":true}"#,
        r#"build-it: {"rc":null,"signal":9,"stdout":"out\n","stderr":"err\n","cached":false}"#,
    ]);
    let written = |name: &str| -> TestResult<serde_json::Value> {
        Ok(serde_json::from_str(&fs::read_to_string(
            fixture.path().join(name),
        )?)?)
    };
    assert_eq!(
        written("a.json")?,
        serde_json::json!({
            "rc": 1,
            "signal": null,
            "stdout": "out\n",
            "stderr": "",
            "cached": false
        })
    );
    assert_eq!(
        written("b.json")?,
        serde_json::json!({
            "rc": null,
            "signal": 9,
            "output": "out\nerr\n",
            "cached": false
        })
    );
    assert_eq!(
        written("c.json")?,
        serde_json::json!({
            "rc": 0,
            "signal": null,
            "stdout": "hit\n",
            "stderr": "warn\n",
            "cached": true
        })
    );
    assert!(run.unchecked.is_empty(), "{:?}", run.unchecked);
    Ok(())
}

/// The encoding rule's second regression: a non-zero exit, and a signal, whose
/// result the program only encodes, with `json.encode`, also inside a list or a
/// dict, or with `fs.write_json`, also inside a dict, is checked, while the same
/// program without the encoding leaves it unchecked.
#[test]
fn encoding_a_result_checks_it() -> TestResult {
    let fixture = Fixture::new()?;
    let encodings = [
        "json.encode(r)",
        "json.encode([r])",
        "json.encode({\"result\": r})",
        "fs.write_json(\"r.json\", r)",
        "fs.write_json(\"r.json\", {\"all\": [r]})",
    ];
    for program in ["fails", "killed"] {
        for encoding in encodings {
            let task = fixture.block(&format!("r = run(\"{program}\")\n{encoding}\n"))?;
            let (run, _) = run_whole(task, &exits())?;
            run.result?;
            assert!(
                run.unchecked.is_empty(),
                "{program}, {encoding}: {:?}",
                run.unchecked
            );
        }
        let task = fixture.block(&format!(
            "r = run(\"{program}\")\nkept = [r]\nprint(len(kept), r.stdout.strip())\n"
        ))?;
        let (run, printed) = run_whole(task, &exits())?;
        run.result?;
        assert_eq!(printed, ["build-it: 1 out"]);
        assert_eq!(run.unchecked.len(), 1, "{program}: {:?}", run.unchecked);
    }
    Ok(())
}

/// The commands of the steps `executor` received, in order.
fn commands(executor: &FakeExecutor) -> Vec<Vec<String>> {
    executor.steps().into_iter().map(|step| step.argv).collect()
}

/// `words` as an owned command.
fn command(words: &[&str]) -> Vec<String> {
    words.iter().map(|&word| word.to_owned()).collect()
}

/// Lists and tuples among `run()`'s positional arguments expand in place, first,
/// last, in the middle, nested, as the whole command, held in a variable, and as
/// frozen values loaded from a module; empty ones add nothing, each string stays
/// one argument, and the same list used twice adds its strings twice.
#[test]
fn lists_and_tuples_in_run_expand_into_the_command() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "lib/flags.star",
        "FLAGS = [\"--locked\", (\"--jobs\", \"2\")]\nEMPTY = ()\n",
    )?;
    let task = fixture.block(
        "load(\"lib/flags.star\", \"FLAGS\", \"EMPTY\")\nrun(\"echo\", [\"this\", \"is\", \
         \"test\"])\nrun([\"echo\", \"this\"], \"is\", \"test\")\nrun(\"echo\", [\"this\"], \
         \"is\", (\"test\",))\nrun(\"echo\", [[\"this\"], (\"is\", [])], \"test\")\nrun([\"echo\", \
         \"this\", \"is\", \"test\"])\nrun((\"printf\",), [], (), [[]], \"a b\", \"\")\nverbose = \
         []\nrun(\"tool\", verbose, \"x\")\nverbose = [\"-v\"]\nrun(\"tool\", verbose, \"x\", \
         verbose)\nrun(\"cargo\", \"build\", FLAGS, EMPTY)\n",
    )?;
    let executor = FakeExecutor::new();
    let (result, _) = run(task, &executor)?;
    result?;
    let this_is_test = command(&["echo", "this", "is", "test"]);
    assert_eq!(commands(&executor), [
        this_is_test.clone(),
        this_is_test.clone(),
        this_is_test.clone(),
        this_is_test.clone(),
        this_is_test,
        command(&["printf", "a b", ""]),
        command(&["tool", "x"]),
        command(&["tool", "-v", "x", "-v"]),
        command(&["cargo", "build", "--locked", "--jobs", "2"]),
    ]);
    Ok(())
}

/// `run("cargo", "test", task.args)` passes the task's arguments through, each as
/// one argument, and adds nothing when `task.args` is empty, as under a build.
#[test]
fn task_args_pass_through_as_one_list() -> TestResult {
    let fixture = Fixture::new()?;
    let source = "run(\"cargo\", \"test\", task.args)\n";
    let mut task = fixture.block(source)?;
    task.args = vec!["--release".to_owned(), "a b".to_owned()];
    let executor = FakeExecutor::new();
    let (result, _) = run(task, &executor)?;
    result?;
    assert_eq!(commands(&executor), [command(&[
        "cargo",
        "test",
        "--release",
        "a b"
    ])]);

    let executor = FakeExecutor::new();
    let (result, _) = run(fixture.block(source)?, &executor)?;
    result?;
    assert_eq!(commands(&executor), [command(&["cargo", "test"])]);
    Ok(())
}

/// Each error of the expansion fails the task with its exact message, and the
/// failing call starts no step: a wrong type at the top and nested, for `int`,
/// `bool`, `NoneType`, `dict`, `range` and `run_result`, a list or tuple that
/// contains itself, and more than a million values; a call whose arguments hold no
/// string at all fails as a call without a program.
#[test]
fn invalid_run_arguments_fail_the_task_and_start_no_step() -> TestResult {
    let fixture = Fixture::new()?;
    let no_program = "run() needs a program: run(\"program\", \"argument\", ...)";
    for (source, message) in [
        (
            "run(\"p\", \"a\", 5)\n",
            "run(): argument 3 is of type int, not a string, list or tuple",
        ),
        (
            "run(\"p\", [True])\n",
            "run(): argument 2 at [0] is of type bool, not a string, list or tuple",
        ),
        (
            "run(\"p\", [\"a\", [None]])\n",
            "run(): argument 2 at [1][0] is of type NoneType, not a string, list or tuple",
        ),
        (
            "run({\"p\": 1})\n",
            "run(): argument 1 is of type dict, not a string, list or tuple",
        ),
        (
            "run(\"p\", (\"a\", range(3)))\n",
            "run(): argument 2 at [1] is of type range, not a string, list or tuple",
        ),
        (
            "run([], 5)\n",
            "run(): argument 2 is of type int, not a string, list or tuple",
        ),
        (
            "a = [\"x\"]\na.append(a)\nrun(\"p\", a)\n",
            "run(): argument 2 at [1] is a list that contains itself",
        ),
        (
            "a = []\nb = [a]\na.append(b)\nrun(\"p\", a)\n",
            "run(): argument 2 at [0][0] is a list that contains itself",
        ),
        (
            "l = []\nt = (\"a\", l)\nl.append(t)\nrun(\"p\", t)\n",
            "run(): argument 2 at [1][0] is a tuple that contains itself",
        ),
        (
            "a = [\"x\"]\nfor _ in range(21):\n    a = [a, a]\nrun(\"p\", a)\n",
            "run(): the arguments expand to more than 1000000 strings, lists and tuples",
        ),
        ("run([])\n", no_program),
        ("run([], ())\n", no_program),
        ("run([[]])\n", no_program),
    ] {
        let executor = FakeExecutor::new();
        let message_seen = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(
            message_seen.contains(message),
            "{message:?} in {message_seen}"
        );
        assert_eq!(executor.steps(), [], "{source}");
    }

    let executor = FakeExecutor::new();
    let task = fixture.block("r = run(\"first\")\nrun(\"p\", [r])\n")?;
    let message = program_message(run(task, &executor)?.0)?;
    assert!(
        message.contains(
            "run(): argument 2 at [0] is of type run_result, not a string, list or tuple"
        ),
        "{message}"
    );
    assert_eq!(commands(&executor), [command(&["first"])]);
    Ok(())
}

/// `run("echo", ["this", "is", "test"])`, `run(["echo", "this"], "is", "test")`,
/// `run(("echo",), [["this"], ("is", [])], "test")` and
/// `run("echo", "this", "is", "test")` give equal step specifications, so one
/// program hash and occurrence give them one step key.
#[test]
fn equivalent_forms_give_one_step_specification_and_key() -> TestResult {
    let fixture = Fixture::new()?;
    let mut specs = Vec::new();
    for source in [
        "run(\"echo\", [\"this\", \"is\", \"test\"])\n",
        "run([\"echo\", \"this\"], \"is\", \"test\")\n",
        "run((\"echo\",), [[\"this\"], (\"is\", [])], \"test\")\n",
        "run(\"echo\", \"this\", \"is\", \"test\")\n",
    ] {
        let executor = FakeExecutor::new();
        let (result, _) = run(fixture.block(source)?, &executor)?;
        result?;
        let [spec] = <[StepSpec; 1]>::try_from(executor.steps())
            .map_err(|steps| format!("one step, not {steps:?}"))?;
        specs.push(spec);
    }
    let program = hash(fixture.block("run(\"echo\", \"this\", \"is\", \"test\")\n"))?;
    let first = specs.first().ok_or("no specification")?;
    assert_eq!(first.argv, command(&["echo", "this", "is", "test"]));
    let key = kizz_core::step_key(program, first, 0)?;
    for spec in &specs {
        assert_eq!(spec, first);
        assert_eq!(kizz_core::step_key(program, spec, 0)?, key);
    }
    Ok(())
}

/// Collects the plain `print()` lines and, apart, the `print(..., debug=True)`
/// lines, each with its task, file and line.
#[derive(Default)]
struct Debugged {
    /// The plain lines, in order.
    lines: RefCell<Vec<String>>,
    /// The debug lines, in order: task, file, line and text.
    debug: RefCell<Vec<(String, PathBuf, usize, String)>>,
}

impl PrintSink for Debugged {
    fn print_line(
        &self,
        line: &str,
    ) {
        self.lines.borrow_mut().push(line.to_owned());
    }

    fn debug_line(
        &self,
        task: &str,
        file: &Path,
        line: usize,
        text: &str,
    ) {
        self.debug
            .borrow_mut()
            .push((task.to_owned(), file.to_path_buf(), line, text.to_owned()));
    }
}

/// `print(..., debug=True)` gives the sink a debug line for each line of its text,
/// with the task and where the call is: the `kizz.md` and the line of the call in
/// the block, or the module's file and line; it is not a plain `print()` line too.
/// A plain `print()` line stays a plain line.
#[test]
fn print_with_debug_names_where_the_call_is() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "lib.star",
        "def hello():\n    print(\"from lib\", debug = True)\n",
    )?;
    let task = fixture.block(
        "load(\"lib.star\", \"hello\")\nprint(\"held\")\nprint(\"a\\nb\", debug = True)\nhello()\n",
    )?;
    let file = task.file.as_path().to_path_buf();
    let sink = Debugged::default();
    let program = TaskProgram::load(task, &sink).program?;
    program
        .run(&BTreeMap::new(), &FakeExecutor::new(), &sink)
        .result?;
    assert_eq!(sink.lines.borrow().clone(), ["build-it: held"]);
    let module = fixture.path().join("lib.star");
    assert_eq!(sink.debug.borrow().clone(), [
        ("build-it".to_owned(), file.clone(), 6, "a".to_owned()),
        ("build-it".to_owned(), file, 6, "b".to_owned()),
        ("build-it".to_owned(), module, 2, "from lib".to_owned()),
    ]);
    Ok(())
}

/// `debug` of `print()` takes only a bool, by keyword: `debug = 1` is a script
/// error that names `debug`, and a positional `True` is one more value to print,
/// on a plain line.
#[test]
fn print_debug_is_a_keyword_only_bool() -> TestResult {
    let fixture = Fixture::new()?;
    let (result, printed) = run(
        fixture.block("print(\"x\", debug = 1)\n")?,
        &FakeExecutor::new(),
    )?;
    let message = program_message(result)?;
    assert!(message.contains("debug"), "{message}");
    assert_eq!(printed, Vec::<String>::new());

    let sink = Debugged::default();
    let program = TaskProgram::load(fixture.block("print(\"x\", True)\n")?, &sink).program?;
    program
        .run(&BTreeMap::new(), &FakeExecutor::new(), &sink)
        .result?;
    assert_eq!(sink.lines.borrow().clone(), ["build-it: x True"]);
    assert!(sink.debug.borrow().is_empty());
    Ok(())
}

/// `debug` of `print()` is in no step specification, so with the same program
/// hash, the step keys of a task are the same with `debug = True` and `debug =
/// False`.
#[test]
fn print_debug_is_in_no_step_key() -> TestResult {
    let fixture = Fixture::new()?;
    let mut specs = Vec::new();
    for debug in ["True", "False"] {
        let executor = FakeExecutor::new();
        let source = format!("print(\"x\", debug = {debug})\nrun(\"tool\", \"one\")\n");
        let (result, _) = run(fixture.block(&source)?, &executor)?;
        result?;
        let [spec] = <[StepSpec; 1]>::try_from(executor.steps())
            .map_err(|steps| format!("one step, not {steps:?}"))?;
        specs.push(spec);
    }
    let program = ProgramHash::from_bytes([1; 32]);
    let first = specs.first().ok_or("no specification")?;
    for spec in &specs {
        assert_eq!(spec, first);
        assert_eq!(
            kizz_core::step_key(program, spec, 0)?,
            kizz_core::step_key(program, first, 0)?
        );
    }
    Ok(())
}

/// `gethostname()` returns the trimmed hostname from `/proc/sys/kernel/hostname`
/// and works both at module load time and inside a task.
#[test]
fn gethostname_returns_local_hostname() -> TestResult {
    let expected = fs::read_to_string("/proc/sys/kernel/hostname")?
        .trim()
        .to_owned();
    let fixture = Fixture::new()?;
    fixture.write("lib.star", "HOST = gethostname()\n")?;
    let task = fixture.block("load(\"lib.star\", \"HOST\")\nprint(HOST, gethostname())\n")?;
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, vec![format!("build-it: {expected} {expected}")]);
    Ok(())
}

/// `fs.file()` gives a value of the type `file` whose `path`, `str()` and `repr()`
/// show the path as written; two files are equal when their paths are, and a file
/// is a dict key.
#[test]
fn fs_file_is_a_file_value() -> TestResult {
    let fixture = Fixture::new()?;
    let task = fixture.block(
        "a = fs.file(\"dir/a.txt\")\nprint(type(a), a.path, str(a), repr(a))\nprint(a == \
         fs.file(\"dir/a.txt\"), a == fs.file(\"b\"), a == \"dir/a.txt\")\nkeys = {a: 1, \
         fs.file(\"b\"): 2}\nprint(keys[fs.file(\"dir/a.txt\")], keys[fs.file(\"b\")], \
         len(keys), dir(a))\nprint(json.encode([a]))\n",
    )?;
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, [
        "build-it: file dir/a.txt dir/a.txt fs.file(\"dir/a.txt\")",
        "build-it: True False False",
        "build-it: 1 2 2 [\"path\"]",
        "build-it: [\"dir/a.txt\"]",
    ]);
    Ok(())
}

/// `fs.file()` with no argument, two arguments or a path that is neither a string
/// nor a `file` fails the task with a message that names `fs.file()`.
#[test]
fn invalid_fs_file_calls_fail_the_task() -> TestResult {
    let fixture = Fixture::new()?;
    for (source, expected) in [
        ("fs.file()\n", "fs.file() takes one path, not 0 arguments"),
        (
            "fs.file(\"a\", \"b\")\n",
            "fs.file() takes one path, not 2 arguments",
        ),
        (
            "fs.file(1)\n",
            "fs.file(): path must be a string or a file, not int",
        ),
    ] {
        let message = program_message(run(fixture.block(source)?, &FakeExecutor::new())?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
    }
    Ok(())
}

/// `fs.file()` works in a module while it loads, and a file whose path does not
/// exist is created without recording any access.
#[test]
fn fs_file_works_in_modules_and_records_no_access() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("lib.star", "INPUT = fs.file(\"input.txt\")\n")?;
    let task = fixture.block("load(\"lib.star\", \"INPUT\")\nprint(INPUT.path)\n")?;
    let (result, printed) = run(task, &FakeExecutor::new())?;
    result?;
    assert_eq!(printed, ["build-it: input.txt"]);

    let task = fixture.block("print(fs.file(\"missing\"))\n")?;
    let printed = Printed::default();
    let load = TaskProgram::load(task, &printed);
    assert!(load.accesses.is_empty(), "{:?}", load.accesses);
    let run = load
        .program?
        .run(&BTreeMap::new(), &FakeExecutor::new(), &printed);
    run.result?;
    assert_eq!(printed.lines(), ["build-it: missing"]);
    assert!(run.accesses.is_empty(), "{:?}", run.accesses);
    Ok(())
}

/// `run(cwd=...)` takes a `file` as it takes the equal path string: the same step
/// specification and the same step key. Another type names `run()` and says "a
/// string or a file", and a `file` among the arguments of `run()` stays an error.
#[test]
fn run_cwd_accepts_a_file() -> TestResult {
    let fixture = Fixture::new()?;
    let mut specs = Vec::new();
    for cwd in ["\"sub/dir\"", "fs.file(\"sub/dir\")"] {
        let executor = FakeExecutor::new();
        let source = format!("run(\"tool\", \"one\", cwd = {cwd})\n");
        let (result, _) = run(fixture.block(&source)?, &executor)?;
        result?;
        let [spec] = <[StepSpec; 1]>::try_from(executor.steps())
            .map_err(|steps| format!("one step, not {steps:?}"))?;
        specs.push(spec);
    }
    let [text, file] = <[StepSpec; 2]>::try_from(specs).map_err(|_| "two specifications")?;
    assert_eq!(text, file);
    let program = ProgramHash::from_bytes([1; 32]);
    assert_eq!(
        kizz_core::step_key(program, &text, 0)?,
        kizz_core::step_key(program, &file, 0)?
    );

    for (source, expected) in [
        (
            "run(\"tool\", cwd = 1)\n",
            "run(): cwd must be a string or a file, not int",
        ),
        ("run(\"tool\", fs.file(\"a\"))\n", "file"),
    ] {
        let executor = FakeExecutor::new();
        let message = program_message(run(fixture.block(source)?, &executor)?.0)?;
        assert!(message.contains(expected), "{expected:?} in {message}");
        assert!(executor.steps().is_empty(), "{source}");
    }
    Ok(())
}
