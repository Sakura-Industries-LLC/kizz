// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Golden-output tests of the progress lines of a build ("Output of a build"):
//! the status of every reason, the first of several reasons, the status of a task,
//! times and the ` / last` rule, the task, step, fetch and `ok:` lines, the
//! example of the spec whole, the runs that have a line and the counts of a build,
//! and the final line of every outcome.
//!
//! Every test builds its results by hand, with the times it gives, and compares
//! whole lines.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::unwrap_used,
    reason = "test code: the tests assert and build fixed paths"
)]

use std::{collections::BTreeSet, path::PathBuf};

use kizz_core::{
    BuildOutcome, BuildReport, Pass, Render, StepDecision, TaskFailure, TaskInfo, TaskResult,
    UncheckedExit, UnexpectedExit, Unsettled, progress, task_id,
};
use kizz_store::{
    Capture, Change, ChangedInput, EnvChange, Explanation, FetchDecision, FetchExplanation,
    FetchKind, MachineChange, NotCachedReason, Reason, Verdict, Writer,
};
use kizz_trace::{AbsolutePath, CapturedOutput, Termination};

/// `count` milliseconds in nanoseconds.
const fn ms(count: u64) -> u64 {
    count.saturating_mul(1_000_000)
}

/// A renderer with base `/w`, the current directory of these tests.
fn render() -> Render {
    Render {
        base: PathBuf::from("/w"),
        home: None,
        verbose: false,
    }
}

/// The task of the block on line `line` of `/w/kizz.md`, the `index`th, with the
/// name `name` and the heading `heading`.
fn info(
    name: Option<&str>,
    heading: Option<&str>,
    line: usize,
    index: u32,
) -> TaskInfo {
    TaskInfo {
        dir: AbsolutePath::new("/w").unwrap(),
        file: AbsolutePath::new("/w/kizz.md").unwrap(),
        relative_file: "kizz.md".into(),
        line,
        index,
        name: name.or(heading).unwrap_or("task").to_owned(),
        heading: heading.map(str::to_owned),
        targets: vec!["ci".to_owned()],
        selected: vec!["ci".to_owned()],
        args: Vec::new(),
        cache_never: false,
        interactive: false,
        source: String::new(),
    }
}

/// The verdict of a step that ran for `reasons`.
fn ran(reasons: Vec<Reason>) -> Verdict {
    Verdict::Ran(Explanation {
        reasons,
        repeated: Vec::new(),
    })
}

/// The decision about step `position`, which runs `command`, with the verdict
/// `verdict`, the time `nanos` and the last time `last`.
fn step(
    position: u32,
    command: &str,
    verdict: Verdict,
    nanos: Option<u64>,
    last: Option<u64>,
) -> StepDecision {
    StepDecision {
        position,
        command: command.to_owned(),
        verdict,
        duration_nanos: nanos,
        previous_duration_nanos: last,
        rewritten: Vec::new(),
        interactive: false,
        denied: false,
        lookups: None,
        refusals: BTreeSet::new(),
        inline_shell_reason: None,
    }
}

/// A run of `task` that succeeded with the steps `decisions`, on which kizz spent
/// `nanos`.
fn run(
    task: TaskInfo,
    decisions: Vec<StepDecision>,
    nanos: u64,
) -> TaskResult {
    TaskResult {
        task,
        decisions,
        result: Ok(()),
        missing: Vec::new(),
        changed: Vec::new(),
        program_changed: false,
        unchecked: Vec::new(),
        fetches: Vec::new(),
        fetch_nanos: Vec::new(),
        duration_nanos: nanos,
        failed_step: None,
    }
}

/// The failure of the command `argv` that exited with `code`.
fn exit_failure(
    argv: &[&str],
    code: i32,
) -> TaskFailure {
    TaskFailure::UnexpectedExit {
        exit: Box::new(UnexpectedExit {
            argv: argv.iter().map(|word| (*word).to_owned()).collect(),
            cwd: AbsolutePath::new("/w").unwrap(),
            termination: Termination::Exited(code),
            expect: vec![0],
            output: CapturedOutput::Merged { output: Vec::new() },
        }),
        message: "error: exit code rejected".to_owned(),
    }
}

/// A program failure with `message`.
fn program_failure(message: &str) -> TaskFailure {
    TaskFailure::Program {
        message: message.to_owned(),
    }
}

/// A changed input at `path`, written by something outside kizz.
fn input(path: &str) -> ChangedInput {
    ChangedInput {
        path: PathBuf::from(path),
        change: Change::Content,
        writer: Writer::Outside,
        self_inflicted: None,
        access: Some(kizz_store::AccessBits(kizz_store::AccessBits::READ)),
    }
}

/// A changed environment variable `name`, from `old` to `new`.
fn env(
    name: &str,
    old: &str,
    new: &str,
) -> EnvChange {
    EnvChange {
        name: name.to_owned(),
        old: Some(old.to_owned()),
        new: Some(new.to_owned()),
    }
}

/// A changed machine value `value`.
fn machine(value: &str) -> MachineChange {
    MachineChange {
        value: value.to_owned(),
        old: "1".to_owned(),
        new: "2".to_owned(),
    }
}

/// A fetch of the file at `url` that wrote `written` files and removed `removed`.
fn fetch(
    url: &str,
    written: u64,
    removed: u64,
) -> FetchExplanation {
    FetchExplanation {
        url: url.to_owned(),
        kind: FetchKind::File,
        decision: FetchDecision::Changed,
        old_revision: None,
        new_revision: None,
        stale: false,
        written,
        removed,
        adopted: 0,
    }
}

/// The status of a step that ran for `reasons`.
fn status(reasons: Vec<Reason>) -> String {
    render().status(&ran(reasons))
}

/// One reason of each run option.
fn options() -> Vec<(Reason, &'static str)> {
    vec![
        (
            Reason::WorkingDirectoryChanged {
                old: PathBuf::from("/w/a"),
                new: PathBuf::from("/w/b"),
            },
            "cwd",
        ),
        (
            Reason::StdinChanged {
                old: None,
                new: Some("x".to_owned()),
                old_source: None,
                new_source: None,
            },
            "stdin",
        ),
        (
            Reason::CaptureChanged {
                old: Capture::Split,
                new: Capture::Merged,
            },
            "capture",
        ),
        (
            Reason::IgnoreChanged {
                old: Vec::new(),
                new: vec!["*.o".to_owned()],
            },
            "ignore",
        ),
        (
            Reason::TrackChanged {
                old: Vec::new(),
                new: vec!["/proc/x".to_owned()],
            },
            "track",
        ),
        (
            Reason::TimestampsChanged {
                old: false,
                new: true,
            },
            "timestamps",
        ),
        (
            Reason::MachineNamesChanged {
                old: Vec::new(),
                new: vec!["kernel".to_owned()],
            },
            "machine",
        ),
        (
            Reason::TracingChanged {
                old: false,
                new: true,
            },
            "untraced",
        ),
    ]
}

#[test]
fn a_step_that_never_ran_is_new() {
    assert_eq!(status(vec![Reason::NeverRun]), "new");
}

/// `count` changed inputs, the first `/w/target/release/libkizz_core.rlib`.
fn inputs(count: usize) -> Vec<ChangedInput> {
    (0..count)
        .map(|index| {
            if index == 0 {
                input("/w/target/release/libkizz_core.rlib")
            } else {
                input(&format!("/w/src/file{index}.rs"))
            }
        })
        .collect()
}

/// Assert that the status `status` names none of `names`.
fn assert_names_none(
    status: &str,
    names: &[&str],
) {
    for name in names {
        assert!(!status.contains(name), "{status} names {name}");
    }
    assert!(!status.contains('/'), "{status} holds a path");
    assert!(!status.contains(':'), "{status} holds a reason phrase");
}

#[test]
fn changed_inputs_show_the_kind_and_how_many_and_never_a_path() {
    assert_eq!(
        status(vec![Reason::InputsChanged {
            inputs: vec![input("/w/src/a.rs")],
        }]),
        "changed (1 read)"
    );
    let shown = status(vec![Reason::InputsChanged {
        inputs: vec![
            input("/w/crates/kizz/src/ui.rs"),
            input("/w/b"),
            input("/w/c"),
            input("/w/d"),
        ],
    }]);
    assert_eq!(shown, "changed (4 read)");
    assert_names_none(&shown, &["ui.rs", "crates"]);
    assert_eq!(
        status(vec![Reason::InputsChanged { inputs: Vec::new() }]),
        "changed"
    );
}

#[test]
fn a_changed_program_is_program_changed() {
    let shown = status(vec![Reason::ProgramChanged {
        block: true,
        modules: vec![kizz_store::ModuleChange {
            module: kizz_store::ModuleName::Local {
                path: PathBuf::from("/w/lib.star"),
            },
            kind: kizz_store::ModuleChangeKind::Added,
            old_revision: None,
            new_revision: None,
        }],
    }]);
    assert_eq!(shown, "program changed");
    assert_names_none(&shown, &["lib.star", "block"]);
}

#[test]
fn changed_arguments_are_args_changed() {
    assert_eq!(
        status(vec![Reason::ArgumentsChanged {
            old: vec!["cc".to_owned(), "-O2".to_owned()],
            new: vec!["cc".to_owned(), "-O0".to_owned(), "-g".to_owned()],
        }]),
        "args changed"
    );
}

#[test]
fn a_changed_environment_shows_how_many_and_never_a_name_or_a_value() {
    assert_eq!(
        status(vec![Reason::EnvironmentChanged {
            changes: vec![env("TOKEN", "secret-1", "secret-2")],
        }]),
        "env changed (1 variable)"
    );
    let changes = vec![env("A", "1", "2"), env("B", "1", "2"), env("C", "1", "2")];
    let shown = status(vec![Reason::EnvironmentChanged { changes }]);
    assert_eq!(shown, "env changed (3 variables)");
    assert_names_none(&shown, &["A ", "B", "C"]);
    let verbose = Render {
        verbose: true,
        ..render()
    };
    let shown = verbose.status(&ran(vec![Reason::EnvironmentChanged {
        changes: vec![env("TOKEN", "secret-1", "secret-2")],
    }]));
    assert_eq!(shown, "env changed (1 variable)");
    assert_names_none(&shown, &["TOKEN", "secret"]);
}

#[test]
fn every_changed_run_option_is_options_changed_with_how_many() {
    for (reason, name) in options() {
        let shown = status(vec![reason]);
        assert_eq!(shown, "options changed (1 option)");
        assert_names_none(&shown, &[name]);
    }
    let several: Vec<Reason> = options()
        .into_iter()
        .take(3)
        .map(|(reason, _)| reason)
        .collect();
    let shown = status(several);
    assert_eq!(shown, "options changed (3 options)");
    assert_names_none(&shown, &["cwd", "stdin", "capture"]);
}

#[test]
fn a_changed_machine_state_shows_how_many_names() {
    assert_eq!(
        status(vec![Reason::MachineChanged {
            changes: vec![machine("kernel release")],
        }]),
        "machine changed (1 name)"
    );
    let shown = status(vec![Reason::MachineChanged {
        changes: vec![machine("kernel release"), machine("CPU model")],
    }]);
    assert_eq!(shown, "machine changed (2 names)");
    assert_names_none(&shown, &["kernel", "CPU"]);
}

#[test]
fn always_cache_never_and_no_cache_are_always() {
    assert_eq!(status(vec![Reason::Always]), "always");
    assert_eq!(status(vec![Reason::TaskCacheNever]), "always");
    assert_eq!(status(vec![Reason::RunNoCache]), "always");
}

#[test]
fn an_untraced_step_is_untraced() {
    assert_eq!(status(vec![Reason::Untraced]), "untraced");
}

/// Every command of an interactive task runs every time, so its status is
/// `always`, and its reason renders as one line that says that the task is
/// interactive, so the command is untraced and runs every time, also where `kizz
/// why` lists reasons.
#[test]
fn an_interactive_step_is_always_and_says_that_it_is_untraced_and_runs_every_time() {
    assert_eq!(status(vec![Reason::Interactive]), "always");
    let render = Render {
        base: PathBuf::from("/w"),
        home: None,
        verbose: false,
    };
    let line = "the task is interactive, so the command is untraced and runs every time";
    let verdict = Verdict::Ran(Explanation {
        reasons: vec![Reason::Interactive],
        repeated: Vec::new(),
    });
    assert_eq!(render.one_line(&verdict), line);
    assert_eq!(render.reason_line(&Reason::Interactive), line);
    let details = render.reason_details(&Reason::Interactive);
    assert_eq!(details.len(), 1);
    assert_eq!(
        details.first().map(|detail| detail.reason.as_str()),
        Some(line)
    );
}

#[test]
fn a_previous_run_that_was_not_cached_is_uncacheable_with_at_most_a_count() {
    let not_cached = |why: NotCachedReason| {
        status(vec![Reason::NotCached {
            why,
            inputs: vec![input("/w/a"), input("/w/b")],
        }])
    };
    for why in [
        NotCachedReason::Signaled { signal: 9 },
        NotCachedReason::Interrupted { signal: 2 },
        NotCachedReason::InterruptedExited { code: 3 },
        NotCachedReason::Incomplete {
            detail: "lost a process".to_owned(),
        },
        NotCachedReason::StartFailed {
            message: "out of memory".to_owned(),
        },
    ] {
        assert_eq!(not_cached(why), "uncacheable");
    }
    let files = |paths: &[&str]| {
        NotCachedReason::ChangedAfterRead {
            files: paths
                .iter()
                .map(|path| {
                    kizz_store::ChangedRead {
                        path: PathBuf::from(path),
                        written: true,
                        content: None,
                    }
                })
                .collect(),
        }
    };
    assert_eq!(not_cached(files(&["/w/in.txt"])), "uncacheable (1 file)");
    let shown = not_cached(files(&["/w/a.txt", "/w/b.txt", "/w/c.txt"]));
    assert_eq!(shown, "uncacheable (3 files)");
    assert_names_none(&shown, &["a.txt", "wrote", "written"]);
    assert_eq!(
        not_cached(NotCachedReason::UnknownSystemCalls { numbers: vec![400] }),
        "uncacheable (1 system call)"
    );
    let shown = not_cached(NotCachedReason::UnknownSystemCalls {
        numbers: vec![400, 1_000_000],
    });
    assert_eq!(shown, "uncacheable (2 system calls)");
    assert_names_none(&shown, &["400"]);
}

#[test]
fn a_cached_step_is_cached_and_a_fully_cached_task_unchanged() {
    assert_eq!(render().status(&Verdict::Cached), "cached");
    let result = run(
        info(Some("lint"), None, 180, 0),
        vec![step(0, "cc", Verdict::Cached, None, None)],
        ms(3),
    );
    assert_eq!(progress::task_status(&render(), &result), "unchanged");
    assert_eq!(
        progress::unchanged_task_line(&render(), &result),
        "lint  kizz.md:180  unchanged  OK  0.0s"
    );
}

#[test]
fn a_step_with_several_reasons_shows_the_first_in_the_order_of_the_table() {
    assert_eq!(
        status(vec![
            Reason::ProgramChanged {
                block: true,
                modules: Vec::new(),
            },
            Reason::InputsChanged {
                inputs: vec![input("/w/a"), input("/w/b")],
            },
        ]),
        "changed (2 read)"
    );
    assert_eq!(
        status(vec![
            Reason::ArgumentsChanged {
                old: Vec::new(),
                new: Vec::new(),
            },
            Reason::EnvironmentChanged {
                changes: vec![env("A", "1", "2")],
            },
            Reason::Always,
        ]),
        "args changed"
    );
    assert_eq!(
        status(vec![
            Reason::MachineChanged {
                changes: vec![machine("kernel release")],
            },
            Reason::TimestampsChanged {
                old: false,
                new: true,
            },
        ]),
        "options changed (1 option)"
    );
}

#[test]
fn a_task_shows_the_status_of_its_first_step_that_ran() {
    let result = run(
        info(Some("build"), None, 3, 0),
        vec![
            step(0, "a", Verdict::Cached, None, None),
            step(
                1,
                "b",
                ran(vec![Reason::ArgumentsChanged {
                    old: Vec::new(),
                    new: Vec::new(),
                }]),
                Some(ms(2000)),
                None,
            ),
            step(2, "c", ran(vec![Reason::NeverRun]), Some(ms(1000)), None),
        ],
        ms(3100),
    );
    assert_eq!(progress::task_lines(&render(), 1, &result, false), [
        "build  kizz.md:3  args changed  OK  3.0s",
        "  step 2  b  args changed  OK  2.0s",
        "  step 3  c  new  OK  1.0s",
    ]);
}

#[test]
fn a_task_that_fails_again_from_the_cache_is_failed_before() {
    let result = TaskResult {
        result: Err(exit_failure(&["sh", "-c", "exit 3"], 3)),
        failed_step: Some(0),
        ..run(
            info(Some("lint"), None, 180, 0),
            vec![step(0, "sh -c exit 3", Verdict::Cached, None, None)],
            ms(2),
        )
    };
    assert_eq!(progress::task_lines(&render(), 1, &result, false), [
        "lint  kizz.md:180  failed before  FAIL  0.0s"
    ]);
    assert_eq!(progress::task_lines(&render(), 1, &result, true), [
        "lint  kizz.md:180  failed before  FAIL  0.0s",
        "  step 1  sh -c exit 3  cached  FAIL",
    ]);
}

#[test]
fn a_program_that_changes_a_file_or_fails_outside_a_command_is_program_changed() {
    let wrote = TaskResult {
        changed: vec![AbsolutePath::new("/w/out.txt").unwrap()],
        program_changed: true,
        ..run(info(Some("gen"), None, 9, 0), Vec::new(), 0)
    };
    assert_eq!(
        progress::task_line(&render(), 1, &wrote),
        "gen  kizz.md:9  program changed  OK  0.0s"
    );
    let failed = TaskResult {
        result: Err(program_failure("fail: no config")),
        ..run(info(Some("gen"), None, 9, 0), Vec::new(), 0)
    };
    assert_eq!(
        progress::task_line(&render(), 2, &failed),
        "gen  kizz.md:9  pass 2  program changed  FAIL  0.0s"
    );
    let failed_before_start = TaskResult {
        result: Err(program_failure("run: no PATH")),
        failed_step: Some(0),
        ..run(info(Some("gen"), None, 9, 0), Vec::new(), 0)
    };
    assert_eq!(
        progress::task_line(&render(), 1, &failed_before_start),
        "gen  kizz.md:9  program changed  FAIL  0.0s"
    );
}

#[test]
fn a_task_whose_fetch_alone_changed_files_shows_the_fetch() {
    let result = TaskResult {
        fetches: vec![
            fetch("https://h/same.txt", 0, 0),
            fetch("https://h/a.txt", 2, 1),
        ],
        fetch_nanos: vec![ms(300), ms(1500)],
        ..run(info(Some("vendor"), None, 12, 0), Vec::new(), ms(1900))
    };
    assert_eq!(progress::task_lines(&render(), 1, &result, false), [
        "vendor  kizz.md:12  changed (3 files)  OK  1.5s",
        "  fetch  file `https://h/a.txt`  changed 3 files (2 written, 1 removed)  OK  1.5s",
    ]);
    let written = TaskResult {
        changed: vec![
            AbsolutePath::new("/w/a.txt").unwrap(),
            AbsolutePath::new("/w/b.txt").unwrap(),
        ],
        ..result.clone()
    };
    assert_eq!(
        progress::task_line(&render(), 1, &written),
        "vendor  kizz.md:12  changed (3 files)  OK  1.5s"
    );
    let both = TaskResult {
        program_changed: true,
        ..written
    };
    assert_eq!(
        progress::task_line(&render(), 1, &both),
        "vendor  kizz.md:12  program changed  OK  1.5s"
    );
}

#[test]
fn times_read_in_tenths_minutes_or_hours() {
    assert_eq!(progress::time(ms(400)), "0.4s");
    assert_eq!(progress::time(ms(41_200)), "41.2s");
    assert_eq!(progress::time(ms(72_000)), "1m12s");
    assert_eq!(progress::time(ms(3_720_000)), "1h02m");
    assert_eq!(progress::time(0), "0.0s");
    assert_eq!(progress::time(ms(59_960)), "1m00s");
}

#[test]
fn a_step_under_a_tenth_of_a_second_has_no_time_field() {
    let line = progress::step_line(
        &render(),
        &step(0, "cc", ran(vec![Reason::NeverRun]), Some(ms(90)), None),
        None,
    );
    assert_eq!(line, "  step 1  cc  new  OK");
    let line = progress::step_line(
        &render(),
        &step(0, "cc", ran(vec![Reason::NeverRun]), Some(ms(100)), None),
        None,
    );
    assert_eq!(line, "  step 1  cc  new  OK  0.1s");
}

#[test]
fn the_last_time_shows_only_when_it_differs_by_a_fifth_and_a_second() {
    assert_eq!(
        progress::time_field(ms(41_200), Some(ms(72_000))),
        "41.2s / 1m12s"
    );
    assert_eq!(progress::time_field(ms(10_000), Some(ms(10_900))), "10.0s");
    assert_eq!(
        progress::time_field(ms(100_000), Some(ms(110_000))),
        "1m40s"
    );
    assert_eq!(progress::time_field(ms(41_200), None), "41.2s");
    let line = progress::step_line(
        &render(),
        &step(
            0,
            "cc",
            ran(vec![Reason::NeverRun]),
            Some(ms(41_200)),
            Some(ms(72_000)),
        ),
        None,
    );
    assert_eq!(line, "  step 1  cc  new  OK  41.2s / 1m12s");
}

#[test]
fn a_task_line_names_the_task_and_shows_the_pass_from_pass_two() {
    let decisions = || {
        vec![step(
            0,
            "cc",
            ran(vec![Reason::NeverRun]),
            Some(ms(1200)),
            None,
        )]
    };
    let named = run(info(Some("build"), Some("Build"), 7, 0), decisions(), 0);
    assert_eq!(
        progress::task_line(&render(), 1, &named),
        "build  kizz.md:7  new  OK  1.2s"
    );
    assert_eq!(
        progress::task_line(&render(), 2, &named),
        "build  kizz.md:7  pass 2  new  OK  1.2s"
    );
    let headed = run(info(None, Some("Build"), 7, 0), decisions(), 0);
    assert_eq!(
        progress::task_line(&render(), 1, &headed),
        "Build  kizz.md:7  new  OK  1.2s"
    );
    let bare = run(info(Some("bare"), None, 7, 0), decisions(), 0);
    assert_eq!(
        progress::task_line(&render(), 3, &bare),
        "bare  kizz.md:7  pass 3  new  OK  1.2s"
    );
}

#[test]
fn a_command_is_one_escaped_line_cut_in_its_middle_at_72_characters() {
    assert_eq!(progress::command_text("printf a\nb\tc"), "printf a\\nb\\tc");
    let long = format!("{}{}{}", "a".repeat(40), "x".repeat(30), "z".repeat(40));
    let cut = progress::command_text(&long);
    assert_eq!(cut, format!("{}…{}", "a".repeat(36), "z".repeat(35)));
    assert_eq!(cut.chars().count(), 72);
    let exact = "y".repeat(72);
    assert_eq!(progress::command_text(&exact), exact);
    let longer = "y".repeat(73);
    assert_eq!(
        progress::command_text(&longer),
        format!("{}…{}", "y".repeat(36), "y".repeat(35))
    );
    let line = progress::step_line(
        &render(),
        &step(0, "sh -c 'a\nb'", ran(vec![Reason::NeverRun]), None, None),
        None,
    );
    assert_eq!(line, "  step 1  sh -c 'a\\nb'  new  OK");
}

#[test]
fn a_long_command_keeps_its_program_and_its_last_arguments() {
    let command = "cargo build --release --workspace --all-features --locked --target \
                   x86_64-unknown-linux-gnu --message-format short --bin kizz";
    let cut = progress::command_text(command);
    assert_eq!(cut.chars().count(), 72);
    assert!(
        cut.starts_with("cargo build --release --workspace --"),
        "{cut}"
    );
    assert!(cut.ends_with("--message-format short --bin kizz"), "{cut}");
    assert_eq!(cut.matches('…').count(), 1, "{cut}");
    let line = progress::step_line(
        &render(),
        &step(0, command, ran(vec![Reason::NeverRun]), None, None),
        None,
    );
    assert_eq!(line, format!("  step 1  {cut}  new  OK"));
}

#[test]
fn a_cut_never_splits_a_character_of_several_bytes() {
    // Two-byte characters at both ends and three-byte ones in the middle, so a cut
    // by bytes would split one.
    let command = format!("{} {} {}", "é".repeat(5), "€".repeat(80), "ü".repeat(7));
    assert!(command.len() > command.chars().count());
    let cut = progress::command_text(&command);
    assert_eq!(cut.chars().count(), 72);
    let head: String = command.chars().take(36).collect();
    let tail: String = command
        .chars()
        .skip(command.chars().count().saturating_sub(35))
        .collect();
    assert_eq!(cut, format!("{head}…{tail}"));
    assert_eq!(
        cut,
        format!(
            "{} {}…{} {}",
            "é".repeat(5),
            "€".repeat(30),
            "€".repeat(27),
            "ü".repeat(7)
        )
    );
}

#[test]
fn a_fetch_has_a_step_line_when_it_changed_files_or_failed() {
    assert_eq!(
        progress::fetch_step_line(&fetch("https://h/a.txt", 1, 0), None, ms(1500)).as_deref(),
        Some("  fetch  file `https://h/a.txt`  changed 1 file (1 written, 0 removed)  OK  1.5s")
    );
    assert_eq!(
        progress::fetch_step_line(
            &fetch("https://h/b.txt", 0, 0),
            Some("upstream answered 404"),
            ms(20)
        )
        .as_deref(),
        Some("  fetch  file `https://h/b.txt`  upstream answered 404  FAIL")
    );
    assert_eq!(
        progress::fetch_step_line(&fetch("https://h/c.txt", 0, 0), None, ms(1500)),
        None
    );
}

#[test]
fn the_ok_line_counts_the_fully_cached_tasks() {
    assert_eq!(
        progress::ok_line(1, ms(300)).as_deref(),
        Some("ok: 1 task unchanged  0.3s")
    );
    assert_eq!(
        progress::ok_line(14, ms(300)).as_deref(),
        Some("ok: 14 tasks unchanged  0.3s")
    );
    assert_eq!(progress::ok_line(0, ms(300)), None);
}

/// The runs of `lint` in the spec's example: cached and passing in pass 1, failing
/// at its second step in pass 2, and failing again from the cache in pass 3.
fn example_lint() -> [TaskResult; 3] {
    let lint = || info(Some("lint"), None, 180, 1);
    let cached_ok = run(
        lint(),
        vec![step(
            0,
            "cargo clippy --workspace",
            Verdict::Cached,
            None,
            None,
        )],
        ms(10),
    );
    let failure = exit_failure(&["sh", "-c", "exit 3"], 3);
    let failed = TaskResult {
        result: Err(failure.clone()),
        failed_step: Some(1),
        ..run(
            lint(),
            vec![
                step(
                    0,
                    "cargo clippy --workspace",
                    ran(vec![Reason::NeverRun]),
                    Some(ms(3300)),
                    None,
                ),
                step(
                    1,
                    "sh -c exit 3",
                    ran(vec![Reason::NeverRun]),
                    Some(ms(50)),
                    None,
                ),
            ],
            ms(3400),
        )
    };
    let failed_again = TaskResult {
        result: Err(failure),
        failed_step: Some(1),
        ..run(
            lint(),
            vec![
                step(0, "cargo clippy --workspace", Verdict::Cached, None, None),
                step(1, "sh -c exit 3", Verdict::Cached, None, None),
            ],
            ms(10),
        )
    };
    [cached_ok, failed, failed_again]
}

/// The build of the spec's example: `test` runs in pass 1, `lint` fails in pass 2
/// and again from the cache in pass 3, and 14 tasks are cached in every pass.
fn example() -> BuildReport {
    let test = || info(Some("test"), None, 258, 0);
    let cached = |index: u32| {
        run(
            info(None, Some("Other"), 300, index),
            vec![step(0, "true", Verdict::Cached, None, None)],
            7_142_857,
        )
    };
    let inputs = vec![
        input("/w/crates/kizz/src/ui.rs"),
        input("/w/crates/kizz/src/cli.rs"),
        input("/w/crates/kizz/src/run.rs"),
        input("/w/crates/kizz/src/build.rs"),
    ];
    let test_ran = run(
        test(),
        vec![step(
            0,
            "cargo test --workspace --all-features",
            ran(vec![Reason::InputsChanged { inputs }]),
            Some(ms(41_200)),
            Some(ms(72_000)),
        )],
        ms(41_300),
    );
    let test_cached = run(
        test(),
        vec![step(
            0,
            "cargo test --workspace --all-features",
            Verdict::Cached,
            None,
            None,
        )],
        ms(10),
    );
    let pass = |number: usize, test: TaskResult, lint: TaskResult| {
        let mut tasks = vec![test, lint];
        tasks.extend((2..16).map(cached));
        Pass { number, tasks }
    };
    let [lint_cached_ok, lint_failed, lint_failed_again] = example_lint();
    let passes = vec![
        pass(1, test_ran, lint_cached_ok),
        pass(2, test_cached.clone(), lint_failed),
        pass(3, test_cached, lint_failed_again),
    ];
    BuildReport {
        order: passes
            .first()
            .unwrap()
            .tasks
            .iter()
            .map(|result| task_id(&result.task))
            .collect(),
        outcome: BuildOutcome::Failed {
            failures: Vec::new(),
        },
        passes,
    }
}

#[test]
fn the_example_of_the_spec_reads_whole() {
    let report = example();
    let render = render();
    let mut lines: Vec<String> = progress::progress_runs(&report)
        .into_iter()
        .flat_map(|(pass, result)| progress::task_lines(&render, pass, result, false))
        .collect();
    let counts = progress::BuildCounts::of(&report);
    lines.extend(progress::ok_line(counts.cached, counts.cached_nanos));
    lines.push(progress::final_line(&report.outcome, &counts, ms(44_900)));
    assert_eq!(
        lines.join("\n"),
        [
            "test  kizz.md:258  changed (4 read)  OK  41.2s / 1m12s",
            "  step 1  cargo test --workspace --all-features  OK  41.2s / 1m12s",
            "lint  kizz.md:180  pass 2  new  FAIL  3.4s",
            "  step 1  cargo clippy --workspace  new  OK  3.3s",
            "  step 2  sh -c exit 3  new  FAIL",
            "ok: 14 tasks unchanged  0.3s",
            "build failed: 16 tasks, 1 failed, 2 ran, 14 cached  44.9s",
        ]
        .join("\n")
    );
}

/// A report of the passes `passes`, with every task of the first pass selected,
/// that ended as `outcome`.
fn report(
    passes: Vec<Vec<TaskResult>>,
    outcome: BuildOutcome,
) -> BuildReport {
    let passes: Vec<Pass> = passes
        .into_iter()
        .zip(1_usize..)
        .map(|(tasks, number)| Pass { number, tasks })
        .collect();
    BuildReport {
        order: passes
            .first()
            .unwrap()
            .tasks
            .iter()
            .map(|result| task_id(&result.task))
            .collect(),
        passes,
        outcome,
    }
}

/// A run of task `index` with one step: ran when `ran`, and failed with `failure`.
fn one_step(
    index: u32,
    ran_step: bool,
    failure: Option<TaskFailure>,
) -> TaskResult {
    let verdict = if ran_step {
        ran(vec![Reason::NeverRun])
    } else {
        Verdict::Cached
    };
    TaskResult {
        failed_step: failure.as_ref().map(|_| 0),
        result: failure.map_or(Ok(()), Err),
        ..run(
            info(None, None, 3, index),
            vec![step(0, "cc", verdict, Some(ms(1)), None)],
            ms(5),
        )
    }
}

/// Assert that `counts` has T = R + C.
fn assert_total(counts: &progress::BuildCounts) {
    assert_eq!(counts.tasks, counts.ran.saturating_add(counts.cached));
}

#[test]
fn a_task_that_fails_then_passes_is_an_intermediate_failure() {
    let failure = || Some(exit_failure(&["cc"], 1));
    let report = report(
        vec![
            vec![one_step(0, true, failure())],
            vec![one_step(0, true, None)],
            vec![one_step(0, false, None)],
        ],
        BuildOutcome::Succeeded,
    );
    let counts = progress::BuildCounts::of(&report);
    assert_eq!(counts.failed, 0);
    assert_eq!(counts.intermediate_failures, 1);
    assert_eq!(counts.ran, 1);
    assert_eq!(counts.cached, 0);
    assert_total(&counts);
    assert_eq!(
        progress::final_line(&report.outcome, &counts, ms(1200)),
        "build succeeded: 1 task, 0 failed, 1 ran, 0 cached; intermediate failures: 1  1.2s"
    );
}

#[test]
fn a_task_that_fails_in_every_pass_is_one_failure_shown_once() {
    let failure = || Some(exit_failure(&["cc"], 1));
    let report = report(
        vec![
            vec![one_step(0, true, failure()), one_step(1, false, None)],
            vec![one_step(0, false, failure()), one_step(1, false, None)],
        ],
        BuildOutcome::Failed {
            failures: Vec::new(),
        },
    );
    let counts = progress::BuildCounts::of(&report);
    assert_eq!(counts.failed, 1);
    assert_eq!(counts.intermediate_failures, 0);
    assert_eq!(counts.ran, 1);
    assert_eq!(counts.cached, 1);
    assert_total(&counts);
    let shown: Vec<(usize, u32)> = progress::progress_runs(&report)
        .into_iter()
        .map(|(pass, result)| (pass, result.task.index))
        .collect();
    assert_eq!(shown, [(1, 0)]);
}

#[test]
fn a_failure_from_the_cache_shows_once_and_a_new_failure_shows_again() {
    let report = report(
        vec![
            vec![one_step(0, false, Some(program_failure("a")))],
            vec![one_step(0, false, Some(program_failure("a")))],
            vec![one_step(0, false, Some(program_failure("b")))],
        ],
        BuildOutcome::Failed {
            failures: Vec::new(),
        },
    );
    let shown: Vec<usize> = progress::progress_runs(&report)
        .into_iter()
        .map(|(pass, _)| pass)
        .collect();
    assert_eq!(shown, [1, 3]);
    let counts = progress::BuildCounts::of(&report);
    assert_eq!((counts.ran, counts.cached, counts.failed), (1, 0, 1));
    assert_total(&counts);
}

#[test]
fn a_task_that_runs_then_is_cached_counts_as_ran() {
    let report = report(
        vec![
            vec![one_step(0, true, None), one_step(1, false, None)],
            vec![one_step(0, false, None), one_step(1, false, None)],
        ],
        BuildOutcome::Succeeded,
    );
    let counts = progress::BuildCounts::of(&report);
    assert_eq!(counts.ran, 1);
    assert_eq!(counts.cached, 1);
    assert_eq!(counts.failed, 0);
    assert_eq!(counts.cached_nanos, ms(10));
    assert_total(&counts);
}

#[test]
fn the_final_line_of_every_outcome_reads_whole() {
    let counts = progress::BuildCounts {
        tasks: 16,
        failed: 1,
        ran: 2,
        cached: 14,
        intermediate_failures: 0,
        cached_nanos: 0,
    };
    let with_intermediate = progress::BuildCounts {
        intermediate_failures: 2,
        ..counts
    };
    let succeeded = progress::BuildCounts {
        failed: 0,
        ..counts
    };
    let outcomes = [
        (BuildOutcome::Succeeded, "build succeeded"),
        (
            BuildOutcome::Failed {
                failures: Vec::new(),
            },
            "build failed",
        ),
        (
            BuildOutcome::NotSettled {
                stop: Unsettled::Limit { limit: 17 },
                changing: Vec::new(),
                written: Vec::new(),
                worked: Vec::new(),
            },
            "build did not settle",
        ),
        (
            BuildOutcome::NotSettled {
                stop: Unsettled::Same {
                    pass: 3,
                    previous: 2,
                },
                changing: Vec::new(),
                written: Vec::new(),
                worked: Vec::new(),
            },
            "build did not settle",
        ),
        (BuildOutcome::Interrupted, "build interrupted"),
    ];
    for (outcome, verdict) in &outcomes {
        assert_eq!(
            progress::final_line(outcome, &succeeded, ms(44_900)),
            format!("{verdict}: 16 tasks, 0 failed, 2 ran, 14 cached  44.9s")
        );
        assert_eq!(
            progress::final_line(outcome, &counts, ms(44_900)),
            format!("{verdict}: 16 tasks, 1 failed, 2 ran, 14 cached  44.9s")
        );
        assert_eq!(
            progress::final_line(outcome, &with_intermediate, ms(72_000)),
            format!(
                "{verdict}: 16 tasks, 1 failed, 2 ran, 14 cached; intermediate failures: 2  1m12s"
            )
        );
    }
}

/// The bytes of the lines `line 1` to `line N`, each ended with a newline.
fn numbered(count: usize) -> Vec<u8> {
    (1..=count)
        .flat_map(|number| format!("line {number}\n").into_bytes())
        .collect()
}

/// The block lines of the output lines `line FIRST` to `line LAST`, indented.
fn numbered_lines(
    first: usize,
    last: usize,
) -> Vec<String> {
    (first..=last)
        .map(|number| format!("  line {number}"))
        .collect()
}

/// The rejected exit of `argv` in `cwd`, which ended as `termination`, under an
/// `expect` of `expect`, with the output `output` and the Starlark message
/// `message`.
fn rejected(
    argv: &[&str],
    cwd: &str,
    termination: Termination,
    expect: Vec<i32>,
    output: CapturedOutput,
) -> TaskFailure {
    TaskFailure::UnexpectedExit {
        exit: Box::new(UnexpectedExit {
            argv: argv.iter().map(|word| (*word).to_owned()).collect(),
            cwd: AbsolutePath::new(cwd).unwrap(),
            termination,
            expect,
            output,
        }),
        message: "Traceback (most recent call last):\n  * kizz.md:5, in <module>\nerror: run(): \
                  rejected\n"
            .to_owned(),
    }
}

/// The run of the task `lint`, on line 180, that failed with `failure` at step
/// `failed_step`, whose second step ran, looking for the missing paths `missing`.
fn failed_lint(
    failure: TaskFailure,
    failed_step: Option<u32>,
    missing: &[&str],
) -> TaskResult {
    TaskResult {
        result: Err(failure),
        failed_step,
        missing: missing.iter().map(PathBuf::from).collect(),
        ..run(
            info(Some("lint"), None, 180, 0),
            vec![
                step(0, "cargo clippy", Verdict::Cached, None, None),
                step(
                    1,
                    "sh -c exit 3",
                    ran(vec![Reason::NeverRun]),
                    Some(ms(5)),
                    None,
                ),
            ],
            ms(9),
        )
    }
}

/// The block of `result`, failing since pass `pass`, with the `print()` lines
/// `prints`, whose steps' output is stored when `stored`.
fn block(
    result: &TaskResult,
    pass: usize,
    prints: &[&str],
    stored: bool,
) -> Vec<String> {
    let prints: Vec<String> = prints.iter().map(|line| (*line).to_owned()).collect();
    progress::failure_block(
        &render(),
        progress::HeldFailure { pass, result },
        &prints,
        &|_| stored,
    )
}

/// The lines `lines`, owned.
fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// A rejected exit's block, as the spec shows it: the header with the pass and
/// the step, the command, `cwd`, the exit with what `expect` accepts, the missing
/// paths, the `print()` lines, the last 40 of 45 lines of output under the pointer
/// to `kizz why`, and the Starlark error, its later lines indented.
#[test]
fn a_rejected_exit_has_the_block_of_the_spec() {
    let result = failed_lint(
        rejected(
            &["sh", "-c", "exit 3"],
            "/w",
            Termination::Exited(3),
            vec![0],
            CapturedOutput::Merged {
                output: numbered(45),
            },
        ),
        Some(1),
        &["/w/target/x", "/w/Cargo.toml.orig"],
    );
    let mut expected = owned(&[
        "━━ FAIL lint  kizz.md:180  pass 2  step 2 ━━",
        "command: sh -c exit 3",
        "cwd: .",
        "exit: 3 (expect accepts 0)",
        "looked for and did not find:",
        "  `target/x`",
        "  `Cargo.toml.orig`",
        "print: lint: starting",
        "output:",
        "  … last 40 of 45 lines; full output: kizz why kizz.md:180",
    ]);
    expected.extend(numbered_lines(6, 45));
    expected.extend(owned(&[
        "error: run(): rejected",
        "  Traceback (most recent call last):",
        "    * kizz.md:5, in <module>",
    ]));
    assert_eq!(block(&result, 2, &["lint: starting"], true), expected);

    // Without a stored record, the `…` line says that the output was not stored;
    // in pass 1 the header has no pass.
    let not_stored = block(&result, 1, &[], false);
    assert_eq!(
        not_stored.first().unwrap(),
        "━━ FAIL lint  kizz.md:180  step 2 ━━"
    );
    assert!(
        not_stored.contains(&"  … last 40 of 45 lines; the full output was not stored".to_owned()),
        "{not_stored:?}"
    );
}

/// Output of 40 lines is shown whole without the `…` line; split capture has a
/// `stdout:` and a `stderr:` section, each with its own rule, and an empty stream
/// reads `none`; a signal is named in place of the exit code; `cwd` is relative,
/// and several accepted codes read `0 or 1`.
#[test]
fn output_sections_signals_and_working_directories() {
    let whole = failed_lint(
        rejected(
            &["seq", "40"],
            "/w/sub",
            Termination::Signaled(9),
            vec![0, 1],
            CapturedOutput::Merged {
                output: numbered(40),
            },
        ),
        Some(1),
        &[],
    );
    let mut expected = owned(&[
        "━━ FAIL lint  kizz.md:180  step 2 ━━",
        "command: seq 40",
        "cwd: sub",
        "signal: SIGKILL (expect accepts 0 or 1)",
        "output:",
    ]);
    expected.extend(numbered_lines(1, 40));
    expected.extend(owned(&[
        "error: run(): rejected",
        "  Traceback (most recent call last):",
        "    * kizz.md:5, in <module>",
    ]));
    assert_eq!(block(&whole, 1, &[], true), expected);

    let split = failed_lint(
        rejected(
            &["tool"],
            "/w",
            Termination::Exited(2),
            vec![0],
            CapturedOutput::Split {
                stdout: numbered(41),
                stderr: Vec::new(),
            },
        ),
        Some(1),
        &[],
    );
    let mut expected = owned(&[
        "━━ FAIL lint  kizz.md:180  step 2 ━━",
        "command: tool",
        "cwd: .",
        "exit: 2 (expect accepts 0)",
        "stdout:",
        "  … last 40 of 41 lines; full output: kizz why kizz.md:180",
    ]);
    expected.extend(numbered_lines(2, 41));
    expected.extend(owned(&[
        "stderr: none",
        "error: run(): rejected",
        "  Traceback (most recent call last):",
        "    * kizz.md:5, in <module>",
    ]));
    assert_eq!(block(&split, 1, &[], true), expected);
}

/// A failure without a command has only its missing paths, its `print()` lines
/// and its error: no `command:`, `cwd:`, `exit:` or `output:` line, and no step
/// in the header. Six missing paths are counted, not listed.
#[test]
fn a_failure_without_a_command_has_only_its_error() {
    let missing = ["/w/a", "/w/b", "/w/c", "/w/d", "/w/e", "/w/f"];
    let result = failed_lint(
        program_failure("error: fail: no\n --> kizz.md:4:1\n"),
        None,
        &missing,
    );
    assert_eq!(
        block(&result, 1, &["lint: here"], true),
        owned(&[
            "━━ FAIL lint  kizz.md:180 ━━",
            "looked for and did not find: 6 paths",
            "print: lint: here",
            "error: fail: no",
            "   --> kizz.md:4:1",
        ])
    );
    let five = failed_lint(program_failure("no"), None, missing.get(..5).unwrap());
    assert_eq!(
        block(&five, 1, &[], true),
        owned(&[
            "━━ FAIL lint  kizz.md:180 ━━",
            "looked for and did not find:",
            "  `a`",
            "  `b`",
            "  `c`",
            "  `d`",
            "  `e`",
            "error: no",
        ])
    );
}

/// With `--fail-unchecked`, the block lists each unchecked command with its
/// working directory, its exit and its own output section, then the error that
/// names the option.
#[test]
fn unchecked_commands_are_listed_with_their_output() {
    let exit = |position: u32, argv: &str, code: i32, output: Vec<u8>| {
        UncheckedExit {
            position,
            argv: vec![argv.to_owned()],
            cwd: AbsolutePath::new("/w").unwrap(),
            termination: Termination::Exited(code),
            output: CapturedOutput::Merged { output },
            cached: false,
        }
    };
    let result = failed_lint(
        TaskFailure::Unchecked {
            exits: vec![
                exit(0, "false", 1, Vec::new()),
                exit(1, "noisy", 3, numbered(2)),
            ],
            invoked: "kizz build",
        },
        None,
        &[],
    );
    assert_eq!(
        block(&result, 1, &[], true),
        owned(&[
            "━━ FAIL lint  kizz.md:180 ━━",
            "command: false",
            "cwd: .",
            "exit: 1 (unchecked)",
            "output: none",
            "command: noisy",
            "cwd: .",
            "exit: 3 (unchecked)",
            "output:",
            "  line 1",
            "  line 2",
            "error: the task program left 2 non-zero exits unchecked, and `kizz build \
             --fail-unchecked` makes that fail the task",
        ])
    );
}

/// Only tasks failing when the build ends have a block, in the order they failed
/// in the last pass, each with the pass in which it first failed as it fails now;
/// a task that failed and passed later has none. A run that did not fail has an
/// empty block.
#[test]
fn held_failures_are_the_tasks_failing_at_the_end_in_failure_order() {
    let fails = |index: u32, ran_step: bool, message: &str| {
        one_step(index, ran_step, Some(program_failure(message)))
    };
    let report = report(
        vec![
            vec![
                fails(0, true, "a"),
                one_step(1, true, None),
                fails(2, true, "c"),
            ],
            vec![
                fails(1, true, "b"),
                fails(0, false, "a"),
                one_step(2, true, None),
            ],
        ],
        BuildOutcome::Failed {
            failures: Vec::new(),
        },
    );
    let held: Vec<(u32, usize)> = progress::held_failures(&report)
        .into_iter()
        .map(|held| (held.result.task.index, held.pass))
        .collect();
    assert_eq!(held, [(1, 2), (0, 1)]);
    let passed = one_step(0, true, None);
    assert_eq!(block(&passed, 1, &[], true), Vec::<String>::new());
}

/// The reason of a previous run in which `count` files changed after the command
/// read them, all written by the command, the first
/// `/w/target/release/libkizz_core.rlib`.
fn changed_reads(count: usize) -> NotCachedReason {
    NotCachedReason::ChangedAfterRead {
        files: (0..count)
            .map(|index| {
                kizz_store::ChangedRead {
                    path: if index == 0 {
                        PathBuf::from("/w/target/release/libkizz_core.rlib")
                    } else {
                        PathBuf::from(format!("/w/target/release/deps/f{index:02}.rlib"))
                    },
                    written: true,
                    content: None,
                }
            })
            .collect(),
    }
}

/// The entry line of each file of [`changed_reads`] of `count`, indented by
/// `indent`.
fn changed_read_lines(
    count: usize,
    indent: &str,
) -> Vec<String> {
    (0..count)
        .map(|index| {
            let path = if index == 0 {
                "target/release/libkizz_core.rlib".to_owned()
            } else {
                format!("target/release/deps/f{index:02}.rlib")
            };
            format!("{indent}`{path}`: written by this command")
        })
        .collect()
}

/// The run of the user's example: `build-release`, whose one step,
/// `cargo build --release`, ran because its previous run could not be cached, as
/// `count` files changed after the command read them.
fn build_release(count: usize) -> TaskResult {
    run(
        info(Some("build-release"), None, 12, 0),
        vec![step(
            0,
            "cargo build --release",
            ran(vec![Reason::NotCached {
                why: changed_reads(count),
                inputs: Vec::new(),
            }]),
            Some(ms(41_200)),
            None,
        )],
        ms(41_300),
    )
}

#[test]
fn the_users_example_prints_its_short_status_once_and_no_path() {
    let result = build_release(14);
    let lines = progress::task_lines(&render(), 1, &result, false);
    assert_eq!(lines, [
        "build-release  kizz.md:12  uncacheable (14 files)  OK  41.2s",
        "  step 1  cargo build --release  OK  41.2s",
    ]);
    let text = lines.join("\n");
    assert_eq!(text.matches("uncacheable").count(), 1, "{text}");
    assert!(!text.contains("target/"), "{text}");
    assert!(!text.contains("rlib"), "{text}");
    assert!(!text.contains("written"), "{text}");
}

#[test]
fn under_verbose_the_users_example_prints_its_detail_once_one_path_to_a_line() {
    let result = build_release(14);
    let mut expected = vec![
        "build-release  kizz.md:12  uncacheable (14 files)  OK  41.2s".to_owned(),
        "  ran because:".to_owned(),
        "    the previous run could not be cached: 14 files changed after the command read \
         them:"
            .to_owned(),
    ];
    expected.extend(changed_read_lines(14, "      "));
    expected.push("  step 1  cargo build --release  OK  41.2s".to_owned());
    let lines = progress::task_lines(&render(), 1, &result, true);
    assert_eq!(lines, expected);
    let text = lines.join("\n");
    assert_eq!(text.matches("uncacheable").count(), 1, "{text}");
    assert_eq!(text.matches("could not be cached").count(), 1, "{text}");
    for line in &lines {
        assert!(line.matches("rlib").count() <= 1, "two paths on {line}");
        assert!(!line.contains(", "), "a joined list on {line}");
    }
}

#[test]
fn under_verbose_a_list_of_25_shows_20_and_how_many_more() {
    let result = build_release(25);
    let lines = progress::task_lines(&render(), 1, &result, true);
    let mut expected = vec![
        "build-release  kizz.md:12  uncacheable (25 files)  OK  41.2s".to_owned(),
        "  ran because:".to_owned(),
        "    the previous run could not be cached: 25 files changed after the command read \
         them:"
            .to_owned(),
    ];
    expected.extend(changed_read_lines(20, "      "));
    expected.push("      … and 5 more".to_owned());
    expected.push("  step 1  cargo build --release  OK  41.2s".to_owned());
    assert_eq!(lines, expected);
}

#[test]
fn explain_and_why_show_every_entry_of_a_list_of_25() {
    let result = build_release(25);
    let verdict = &result.decisions.first().unwrap().verdict;
    let mut expected = vec![
        "ran because:".to_owned(),
        "  the previous run could not be cached: 25 files changed after the command read them:"
            .to_owned(),
    ];
    expected.extend(changed_read_lines(25, "    "));
    assert_eq!(render().full(verdict), expected);
    assert_eq!(render().detail(verdict, None), expected);
}

#[test]
fn a_list_of_exactly_20_has_no_line_of_how_many_more() {
    let result = build_release(20);
    let lines = progress::task_lines(&render(), 1, &result, true);
    let mut expected = vec![
        "build-release  kizz.md:12  uncacheable (20 files)  OK  41.2s".to_owned(),
        "  ran because:".to_owned(),
        "    the previous run could not be cached: 20 files changed after the command read \
         them:"
            .to_owned(),
    ];
    expected.extend(changed_read_lines(20, "      "));
    expected.push("  step 1  cargo build --release  OK  41.2s".to_owned());
    assert_eq!(lines, expected);
    assert!(!lines.iter().any(|line| line.contains("more")));
}

#[test]
fn a_task_with_two_step_lines_keeps_every_status_and_details_each_under_its_step() {
    let result = run(
        info(Some("build"), None, 3, 0),
        vec![
            step(
                0,
                "cc a.c",
                ran(vec![Reason::InputsChanged { inputs: inputs(2) }]),
                Some(ms(1000)),
                None,
            ),
            step(
                1,
                "cc b.c",
                ran(vec![Reason::NeverRun]),
                Some(ms(1000)),
                None,
            ),
        ],
        ms(2100),
    );
    assert_eq!(progress::task_lines(&render(), 1, &result, false), [
        "build  kizz.md:3  changed (2 read)  OK  2.0s",
        "  step 1  cc a.c  changed (2 read)  OK  1.0s",
        "  step 2  cc b.c  new  OK  1.0s",
    ]);
    assert_eq!(progress::bare_step(&render(), &result, false), None);
    assert_eq!(progress::task_lines(&render(), 1, &result, true), [
        "build  kizz.md:3  changed (2 read)  OK  2.0s",
        "  step 1  cc a.c  changed (2 read)  OK  1.0s",
        "    ran because:",
        "      2 inputs changed:",
        "        read  `target/release/libkizz_core.rlib`: content changed (hash differs); last \
         written by something outside kizz",
        "        read  `src/file1.rs`: content changed (hash differs); last written by something \
         outside kizz",
        "  step 2  cc b.c  new  OK  1.0s",
        "    ran because:",
        "      never run: there is no record for this step",
    ]);
}

#[test]
fn a_task_whose_one_step_line_has_another_status_keeps_it() {
    let failed = TaskResult {
        result: Err(exit_failure(&["sh", "-c", "exit 3"], 3)),
        failed_step: Some(0),
        ..run(
            info(Some("lint"), None, 180, 0),
            vec![step(0, "sh -c exit 3", Verdict::Cached, None, None)],
            ms(2),
        )
    };
    assert_eq!(progress::bare_step(&render(), &failed, true), None);
    assert_eq!(progress::task_lines(&render(), 1, &failed, true), [
        "lint  kizz.md:180  failed before  FAIL  0.0s",
        "  step 1  sh -c exit 3  cached  FAIL",
    ]);
    let fetched = TaskResult {
        fetches: vec![fetch("https://h/a.txt", 2, 0)],
        fetch_nanos: vec![ms(1500)],
        ..run(
            info(Some("vendor"), None, 12, 0),
            vec![step(
                0,
                "cc",
                ran(vec![Reason::NeverRun]),
                Some(ms(1000)),
                None,
            )],
            ms(2600),
        )
    };
    assert_eq!(progress::bare_step(&render(), &fetched, false), None);
    assert_eq!(progress::task_lines(&render(), 1, &fetched, false), [
        "vendor  kizz.md:12  new  OK  2.5s",
        "  fetch  file `https://h/a.txt`  changed 2 files (2 written, 0 removed)  OK  1.5s",
        "  step 1  cc  new  OK  1.0s",
    ]);
}

#[test]
fn a_task_whose_one_step_line_has_its_status_prints_the_step_without_it() {
    let result = run(
        info(Some("build"), None, 3, 0),
        vec![
            step(0, "a", Verdict::Cached, None, None),
            step(1, "b", ran(vec![Reason::NeverRun]), Some(ms(1000)), None),
        ],
        ms(1100),
    );
    assert_eq!(progress::bare_step(&render(), &result, false), Some(1));
    assert_eq!(progress::task_lines(&render(), 1, &result, false), [
        "build  kizz.md:3  new  OK  1.0s",
        "  step 2  b  OK  1.0s",
    ]);
    // With `--verbose` the cached step has its line too, so each keeps its status.
    assert_eq!(progress::bare_step(&render(), &result, true), None);
    assert_eq!(progress::task_lines(&render(), 1, &result, true), [
        "build  kizz.md:3  new  OK  1.0s",
        "  step 1  a  cached  OK",
        "  step 2  b  new  OK  1.0s",
        "    ran because:",
        "      never run: there is no record for this step",
    ]);
}

/// The full reasons of a step that ran for `reasons`, as `--explain` and
/// `kizz why` print them, with a renderer that is verbose when `verbose`.
fn full(
    reasons: Vec<Reason>,
    verbose: bool,
) -> Vec<String> {
    Render {
        verbose,
        ..render()
    }
    .full(&ran(reasons))
}

/// Assert that no line of `lines` joins a list with commas.
fn assert_no_joined_list(lines: &[String]) {
    for line in lines {
        assert!(
            !line.contains(", "),
            "a joined list on {line:?} of {lines:#?}"
        );
    }
}

#[test]
fn changed_inputs_are_detailed_one_to_a_line() {
    let lines = full(vec![Reason::InputsChanged { inputs: inputs(3) }], false);
    assert_eq!(lines, [
        "ran because:",
        "  3 inputs changed:",
        "    read  `target/release/libkizz_core.rlib`: content changed (hash differs); last \
         written by something outside kizz",
        "    read  `src/file1.rs`: content changed (hash differs); last written by something \
         outside kizz",
        "    read  `src/file2.rs`: content changed (hash differs); last written by something \
         outside kizz",
    ]);
    assert_no_joined_list(&lines);
}

#[test]
fn changed_environment_variables_are_detailed_one_to_a_line() {
    let changes = vec![env("A", "1", "2"), env("B", "x", "y")];
    let lines = full(
        vec![Reason::EnvironmentChanged {
            changes: changes.clone(),
        }],
        false,
    );
    assert_eq!(lines, [
        "ran because:",
        "  the environment changed:",
        "    changed A",
        "    changed B",
    ]);
    assert_no_joined_list(&lines);
    let verbose = full(vec![Reason::EnvironmentChanged { changes }], true);
    assert_eq!(verbose, [
        "ran because:",
        "  the environment changed:",
        "    changed A from `1` to `2`",
        "    changed B from `x` to `y`",
    ]);
}

#[test]
fn machine_names_and_machine_values_are_detailed_one_to_a_line() {
    let lines = full(
        vec![
            Reason::MachineNamesChanged {
                old: Vec::new(),
                new: vec!["kernel".to_owned(), "limits".to_owned()],
            },
            Reason::MachineChanged {
                changes: vec![machine("kernel release"), machine("CPU model")],
            },
        ],
        false,
    );
    assert_eq!(lines, [
        "ran because:",
        "  the `machine` names changed:",
        "    old: none",
        "    new: `kernel`",
        "    new: `limits`",
        "  the machine state changed:",
        "    kernel release from 1 to 2",
        "    CPU model from 1 to 2",
    ]);
    assert_no_joined_list(&lines);
}

#[test]
fn changed_options_are_detailed_one_pattern_to_a_line() {
    let lines = full(
        vec![
            Reason::IgnoreChanged {
                old: vec!["*.o".to_owned()],
                new: vec!["*.o".to_owned(), "*.a".to_owned()],
            },
            Reason::TrackChanged {
                old: vec!["/proc/a".to_owned(), "/proc/b".to_owned()],
                new: Vec::new(),
            },
        ],
        false,
    );
    assert_eq!(lines, [
        "ran because:",
        "  the ignore patterns changed:",
        "    old: `*.o`",
        "    new: `*.o`",
        "    new: `*.a`",
        "  the `track` patterns changed:",
        "    old: `/proc/a`",
        "    old: `/proc/b`",
        "    new: none",
    ]);
    assert_no_joined_list(&lines);
}

#[test]
fn a_changed_program_and_changed_arguments_are_detailed_one_to_a_line() {
    let lines = full(
        vec![
            Reason::ProgramChanged {
                block: true,
                modules: vec![kizz_store::ModuleChange {
                    module: kizz_store::ModuleName::Local {
                        path: PathBuf::from("/w/lib.star"),
                    },
                    kind: kizz_store::ModuleChangeKind::Added,
                    old_revision: None,
                    new_revision: None,
                }],
            },
            Reason::ArgumentsChanged {
                old: vec!["cc".to_owned(), "-O2".to_owned()],
                new: vec!["cc".to_owned(), "-O0".to_owned(), "-g".to_owned()],
            },
        ],
        false,
    );
    assert_eq!(lines, [
        "ran because:",
        "  the task program changed:",
        "    its block",
        "    module `lib.star`: which it now loads",
        "  the arguments changed:",
        "    old: cc -O2",
        "    new: cc -O0 -g",
        "    word 2: `-O2` became `-O0`",
        "    word 3 added: `-g`",
    ]);
    assert_no_joined_list(&lines);
}

#[test]
fn every_uncacheable_reason_with_a_list_is_detailed_one_to_a_line() {
    let files = NotCachedReason::ChangedAfterRead {
        files: vec![
            kizz_store::ChangedRead {
                path: PathBuf::from("/w/a.txt"),
                written: true,
                content: None,
            },
            kizz_store::ChangedRead {
                path: PathBuf::from("/w/c.txt"),
                written: false,
                content: None,
            },
        ],
    };
    let lines = full(
        vec![Reason::NotCached {
            why: files,
            inputs: vec![input("/w/a.txt")],
        }],
        false,
    );
    assert_eq!(lines, [
        "ran because:",
        "  the previous run could not be cached: 2 files changed after the command read them:",
        "    `a.txt`: written by this command",
        "    `c.txt`: changed by something else while the command ran",
        "  1 input changed since:",
        "    read  `a.txt`: content changed (hash differs); last written by something outside \
         kizz",
    ]);
    assert_no_joined_list(&lines);
    let calls = full(
        vec![Reason::NotCached {
            why: NotCachedReason::UnknownSystemCalls {
                numbers: vec![400, 1_000_000],
            },
            inputs: Vec::new(),
        }],
        false,
    );
    assert_eq!(calls, [
        "ran because:",
        "  the previous run could not be cached: the command made 2 system calls that the \
         tracer does not know:",
        "    system call 400",
        "    system call 1000000",
    ]);
    assert_no_joined_list(&calls);
    let single = full(
        vec![Reason::NotCached {
            why: NotCachedReason::Signaled { signal: 9 },
            inputs: Vec::new(),
        }],
        false,
    );
    assert_eq!(single, [
        "ran because:",
        "  the previous run could not be cached: killed by signal 9",
    ]);
}

#[test]
fn a_detail_is_a_reason_line_then_one_indented_line_for_each_entry() {
    let detail = kizz_core::Detail {
        reason: "3 things".to_owned(),
        entries: vec![
            kizz_core::Entry::noted("`a`", "its note"),
            kizz_core::Entry::plain("b"),
            kizz_core::Entry {
                more: vec!["more about c".to_owned()],
                ..kizz_core::Entry::plain("c")
            },
        ],
    };
    assert_eq!(kizz_core::detail_lines(&detail, None), [
        "3 things:",
        "  `a`: its note",
        "  b",
        "  c",
        "    more about c",
    ]);
    assert_eq!(kizz_core::detail_lines(&detail, Some(1)), [
        "3 things:",
        "  `a`: its note",
        "  … and 2 more",
    ]);
    assert_eq!(
        kizz_core::detail_lines(&kizz_core::Detail::line("one reason"), Some(0)),
        ["one reason"]
    );
}

/// The lines that `--verbose` prints for a step that ran: each name looked up
/// with its note as `kizz why` writes it, the line of the lookups past the cap
/// only when there are any, then each soft refusal; a step from the cache, and a
/// step that looked nothing up, has none.
#[test]
fn the_lookup_lines_of_a_step_name_each_name_then_the_overflow_then_the_refusals() {
    use kizz_store::{LookupAddress, LookupRefusal, LookupsRecord, NameLookup};
    use kizz_trace::{Connection, Protocol, RefusalKind, SoftRefusal};

    let lookups = |omitted| {
        LookupsRecord {
            names: vec![
                NameLookup {
                    name: "a.example".to_owned(),
                    count: 1,
                    addresses: vec![
                        LookupAddress("192.0.2.1".parse().unwrap()),
                        LookupAddress("2001:db8::1".parse().unwrap()),
                    ],
                    refused: None,
                },
                NameLookup {
                    name: "b.example".to_owned(),
                    count: 3,
                    addresses: Vec::new(),
                    refused: Some(LookupRefusal::NetworkFalse),
                },
                NameLookup {
                    name: "c.example".to_owned(),
                    count: 2,
                    addresses: Vec::new(),
                    refused: None,
                },
            ],
            omitted,
        }
    };
    let mut decision = step(0, "tool", ran(vec![Reason::NeverRun]), Some(ms(1)), None);
    assert_eq!(progress::lookup_lines(&decision), Vec::<String>::new());
    decision.lookups = Some(lookups(0));
    let names = [
        "looked up a.example: 192.0.2.1, 2001:db8::1",
        "looked up b.example: refused, network=False (3 lookups)",
        "looked up c.example: no address (2 lookups)",
    ];
    assert_eq!(progress::lookup_lines(&decision), names);
    decision.lookups = Some(lookups(1));
    decision.refusals = BTreeSet::from([SoftRefusal {
        kind: RefusalKind::EncryptedDns,
        target: Connection::Ip("192.0.2.1:853".parse().unwrap(), Some(Protocol::Tcp)),
    }]);
    let mut all: Vec<&str> = names.to_vec();
    all.extend([
        "+1 more lookup of names past the first 1024",
        "refused softly: ip TCP 192.0.2.1:853: encrypted DNS",
    ]);
    assert_eq!(progress::lookup_lines(&decision), all);
    decision.verdict = Verdict::Cached;
    assert_eq!(progress::lookup_lines(&decision), Vec::<String>::new());
}

/// A step that ran with an `inline_shell_reason` has the reason line first, before
/// its lookups; a step from the cache has none.
#[test]
fn the_inline_shell_reason_comes_first_under_a_step_that_ran() {
    let mut decision = step(0, "sh -c x", ran(vec![Reason::NeverRun]), Some(ms(1)), None);
    decision.inline_shell_reason = Some("the reason, at least twenty".to_owned());
    assert_eq!(progress::lookup_lines(&decision), [
        "inline shell reason: the reason, at least twenty"
    ]);
    decision.verdict = Verdict::Cached;
    assert_eq!(progress::lookup_lines(&decision), Vec::<String>::new());
}
