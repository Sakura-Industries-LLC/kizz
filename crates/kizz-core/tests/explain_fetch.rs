// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Golden-output tests of the explanations of fetches ("Explaining decisions"),
//! beside the explanation tests of commands in `explain.rs`: each task's fetches,
//! remote modules included, are recorded with the task and shown by `kizz why`, one
//! test for each way kizz decides, for a file, for a mirrored tree with the files
//! written, removed and adopted, and for a remote module; the one-line output and
//! `--explain`; the failure policies `"reuse"` and `"warn"`; the report of
//! `kizz run --output`; and that no credential or header value is ever recorded or
//! shown.
//!
//! Each test writes its project into a temporary directory and opens a store in
//! another, and builds engines, one per build, whose registry serves every scheme
//! with the fake fetcher of `kizz-fetch` and whose wall clock the test sets. No test
//! opens a socket, and no test runs a command.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and borrow cells"
)]

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    BuildReport, Engine, NoEvents, PrintSink, Render, Report, ReportMode, TaskInfo, WallClock,
    WorkerPool, build, combine_fetches, parse_tasks, why,
};
use kizz_fetch::{
    FetchProblem, Fetcher, Scheme, Source,
    fake::{FakeEntry, FakeFetcher},
};
use kizz_store::{FetchDecision, FetchExplanation, FetchKind, Store, TaskId, TaskRecord};
use kizz_trace::{
    Accesses, Cancellation, CapturedOutput, EchoSink, ExtendedAttributes, FirstReads, MachineState,
    OutputStream, RunRequest, RunResult, Termination, TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The time of the first build of each test, in seconds since the Unix epoch.
const START: u64 = 1_800_000_000;

/// The file that most tests fetch.
const FILE: &str = "https://h/a.txt";

/// The SHA-256 hash of `abc`.
const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// A tracer that runs nothing; no test runs a command.
struct FakeTracer;

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Ok(RunResult {
            termination: Termination::Exited(0),
            output: CapturedOutput::empty(request.capture),
            tree: None,
            accesses: Accesses::new(),
            incomplete: None,
            first_reads: FirstReads::new(),
            unknown_system_calls: BTreeSet::new(),
            connections: BTreeSet::new(),
            denial: None,
            refusals: BTreeSet::new(),
        })
    }

    fn extended_attributes(
        &self,
        _path: &Path,
        _follow: bool,
    ) -> io::Result<ExtendedAttributes> {
        Ok(ExtendedAttributes::new())
    }

    fn machine_state(
        &self,
        _cwd: &Path,
    ) -> MachineState {
        MachineState::default()
    }
}

/// Echoes nothing.
struct NoEcho;

impl EchoSink for NoEcho {
    fn echo(
        &self,
        _stream: OutputStream,
        _bytes: &[u8],
    ) -> io::Result<()> {
        Ok(())
    }
}

/// Keeps the lines that programs print.
#[derive(Default)]
struct Printed {
    /// The printed lines, in order.
    lines: RefCell<Vec<String>>,
}

impl PrintSink for Printed {
    fn print_line(
        &self,
        line: &str,
    ) {
        self.lines.borrow_mut().push(line.to_owned());
    }
}

/// A wall clock that the test sets, in whole seconds.
#[derive(Debug)]
struct TestClock(AtomicU64);

impl WallClock for TestClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(self.0.load(Ordering::SeqCst)))
            .unwrap_or(UNIX_EPOCH)
    }
}

/// A project and a store, each in a temporary directory, the fake fetcher, the
/// clock and a worker pool.
struct Harness {
    /// The project directory.
    project: TempDir,
    /// The cache directory, removed when the test ends.
    _cache: TempDir,
    /// The store in the cache.
    store: Store,
    /// The fake fetcher that serves every scheme.
    fake: Arc<FakeFetcher>,
    /// The wall clock of every engine.
    clock: Arc<TestClock>,
    /// The worker pool of every engine.
    pool: WorkerPool,
}

/// What one build did: its report, the lines its programs printed, and the
/// warnings of the `"warn"` failure policy.
struct Built {
    /// The build's report.
    report: BuildReport,
    /// The lines that the programs printed.
    printed: Vec<String>,
    /// The warnings of the `"warn"` failure policy, as the build would print them.
    warnings: Vec<String>,
}

impl Built {
    /// The fetches of the task's run in the last pass of the build.
    fn last_fetches(&self) -> Vec<FetchExplanation> {
        self.report
            .passes
            .last()
            .and_then(|pass| pass.tasks.first())
            .map_or_default(|task| task.fetches.clone())
    }

    /// The fetches of the task's run in the first pass of the build.
    fn first_fetches(&self) -> Vec<FetchExplanation> {
        self.report
            .passes
            .first()
            .and_then(|pass| pass.tasks.first())
            .map_or_default(|task| task.fetches.clone())
    }
}

impl Harness {
    /// A new harness, whose clock reads [`START`].
    fn new() -> TestResult<Self> {
        let cache = tempfile::tempdir()?;
        let store = Store::open(cache.path())?;
        Ok(Self {
            project: tempfile::tempdir()?,
            _cache: cache,
            store,
            fake: Arc::new(FakeFetcher::new()),
            clock: Arc::new(TestClock(AtomicU64::new(START))),
            pool: WorkerPool::new()?,
        })
    }

    /// The absolute path of `relative` in the project.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        self.project.path().join(relative)
    }

    /// Write `content` to `relative` in the project, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        Ok(())
    }

    /// Set the clock to `seconds` after [`START`].
    fn at(
        &self,
        seconds: u64,
    ) {
        self.clock
            .0
            .store(START.saturating_add(seconds), Ordering::SeqCst);
    }

    /// Build the task whose block is `block`, under the heading `Fetch`, in a new
    /// build, online or `offline`.
    fn build_with(
        &self,
        block: &str,
        offline: bool,
    ) -> TestResult<Built> {
        self.write(
            "kizz.md",
            &format!("# Fetch\n\n```starlark task-1 tags=[ci]\n{block}```\n"),
        )?;
        let file = self.path("kizz.md");
        let parsed = parse_tasks(&file, Path::new("kizz.md"), &fs::read_to_string(&file)?);
        let tasks: Vec<TaskInfo> = parsed
            .tasks
            .iter()
            .map(|task| TaskInfo::new(task, &["ci".to_owned()]))
            .collect::<Result<_, _>>()?;
        let tracer = FakeTracer;
        let clock: Arc<dyn WallClock> = self.clock.clone();
        let fetcher: Arc<dyn Fetcher> = self.fake.clone();
        let engine = Engine::new(
            &tracer,
            &self.store,
            &NoEcho,
            Cancellation::new(),
            None,
            &self.pool,
        )
        .with_fetchers(kizz_fetch::Registry::from_pairs(
            Scheme::ALL
                .into_iter()
                .map(|scheme| (scheme, Arc::clone(&fetcher))),
        ))
        .with_wall_clock(clock)
        .with_offline(offline);
        let printed = Printed::default();
        let report = build(
            &engine,
            &tasks,
            &[],
            None,
            &BTreeMap::new(),
            &printed,
            &NoEvents,
        )?;
        assert!(report.succeeded(), "{:?}", report.outcome);
        let warnings = engine
            .fetch_warnings()?
            .iter()
            .map(ToString::to_string)
            .collect();
        Ok(Built {
            report,
            printed: printed.lines.take(),
            warnings,
        })
    }

    /// Build the task whose block is `block` in a new build, online.
    fn build(
        &self,
        block: &str,
    ) -> TestResult<Built> {
        self.build_with(block, false)
    }

    /// The report of `kizz why` for the project, as text.
    fn why(&self) -> TestResult<String> {
        let render = Render {
            base: self.project.path().to_path_buf(),
            home: None,
            verbose: false,
        };
        Ok(render.why(&why(&self.store, self.project.path())?))
    }

    /// The fetches that the task record of the project's task holds.
    fn recorded(&self) -> TestResult<Vec<FetchExplanation>> {
        let record = self
            .store
            .read()?
            .get::<TaskRecord>(&TaskId {
                file: self.path("kizz.md"),
                index: 0,
            })?
            .ok_or("no task record")?;
        Ok(record.fetches)
    }
}

/// The report of `kizz why` for one task, `kizz.md:3 (Fetch) [ci]`, that ran no
/// command and made the fetches whose lines are `fetches`.
fn why_golden(fetches: &[&str]) -> String {
    let mut lines = vec![
        "The most recent build ran 1 task under `.`.".to_owned(),
        String::new(),
        "kizz.md:3 (Fetch) [ci]".to_owned(),
        "  no commands ran".to_owned(),
    ];
    lines.extend(fetches.iter().map(|line| (*line).to_owned()));
    lines.push(String::new());
    lines.join("\n")
}

/// The block that fetches [`FILE`] to `a.txt` with the extra arguments `extra`.
fn file_block(extra: &str) -> String {
    format!("fetch(\"{FILE}\", \"a.txt\"{extra})\n")
}

/// D14.1, checked and changed: the first fetch has no old revision and writes the
/// file; after upstream changes, the next build shows the old and the new revision
/// and the file written again. Each build took two passes, because the fetch
/// changed a file, and the record still says how the first pass decided.
#[test]
fn a_checked_and_changed_file_shows_both_revisions() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    let first = harness.build(&file_block(""))?;
    assert_eq!(first.report.passes.len(), 2);
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    checked upstream: changed",
            &format!("    revision: none before, `{v1}` now"),
            "    files: 1 written, 0 removed, 0 adopted",
        ])
    );

    let next = harness.fake.set_file(FILE, "two")?;
    harness.build(&file_block(""))?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    checked upstream: changed",
            &format!("    revision: `{v1}` before, `{next}` now"),
            "    files: 1 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1, checked and unchanged: a build after nothing changed upstream checks
/// the source, writes nothing and shows the same revision before and after.
#[test]
fn a_checked_and_unchanged_file_writes_nothing() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    harness.build(&file_block(""))?;
    let second = harness.build(&file_block(""))?;
    assert_eq!(second.report.passes.len(), 1);
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    checked upstream: unchanged",
            &format!("    revision: `{v1}` before, `{v1}` now"),
            "    files: 0 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1, fresh by `ttl`: a build 100 seconds after the check, with a `ttl` of an
/// hour, does not check, and says how old the last check is.
#[test]
fn a_fresh_file_shows_the_age_of_its_check() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    harness.build(&file_block(", ttl=3600"))?;
    harness.at(100);
    harness.build(&file_block(", ttl=3600"))?;
    let recorded = harness.recorded()?;
    assert_eq!(
        recorded.first().map(|fetch| &fetch.decision),
        Some(&FetchDecision::Fresh { age_seconds: 100 })
    );
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    fresh by `ttl`: the last successful check is 100 seconds old, so upstream was \
             not checked",
            &format!("    revision: `{v1}` before, `{v1}` now"),
            "    files: 0 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1, reused from this build: the second fetch of a source in one build reuses
/// the first one's check. In the build's second pass both reuse it, and the record
/// keeps how the first pass decided each, with the files each wrote.
#[test]
fn a_second_fetch_reuses_the_check_of_the_build() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    let block = format!("fetch(\"{FILE}\", \"a.txt\")\nfetch(\"{FILE}\", \"b.txt\")\n");
    let built = harness.build(&block)?;
    let decisions = |fetches: Vec<FetchExplanation>| -> Vec<FetchDecision> {
        fetches.into_iter().map(|fetch| fetch.decision).collect()
    };
    assert_eq!(decisions(built.first_fetches()), [
        FetchDecision::Changed,
        FetchDecision::Reused
    ]);
    assert_eq!(decisions(built.last_fetches()), [
        FetchDecision::Reused,
        FetchDecision::Reused
    ]);
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    checked upstream: changed",
            &format!("    revision: none before, `{v1}` now"),
            "    files: 1 written, 0 removed, 0 adopted",
            "  fetch 2: file `https://h/a.txt`",
            "    reused from this build: upstream was checked earlier in the build",
            &format!("    revision: `{v1}` before, `{v1}` now"),
            "    files: 1 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1, immutable: a file pinned by `sha256` and already stored is never
/// checked again.
#[test]
fn a_pinned_file_is_immutable() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "abc")?;
    let block = file_block(&format!(", sha256=\"{ABC_SHA256}\""));
    harness.build(&block)?;
    harness.build(&block)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    immutable: the cache holds it, so it is never checked",
            &format!("    revision: `{v1}` before, `{v1}` now"),
            "    files: 0 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1, offline: an offline build uses the stored copy without a check, and the
/// copy is stale.
#[test]
fn an_offline_fetch_is_stale() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    harness.build(&file_block(""))?;
    harness.build_with(&file_block(""), true)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    offline: used without a check of upstream",
            &format!("    revision: `{v1}` before, `{v1}` now"),
            "    stale: the copy used was not verified upstream",
            "    files: 0 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1 and D6.2, reused after a failure: under `"reuse"`, a check that upstream
/// does not answer uses the stored copy and prints nothing during the build, no
/// line and no warning, and `kizz why` shows the fetch with the error; under
/// `"warn"`, the build warns, and `kizz why` shows it the same way.
#[test]
fn a_fetch_reused_after_a_failure_shows_its_error() -> TestResult {
    for policy in ["reuse", "warn"] {
        let harness = Harness::new()?;
        let v1 = harness.fake.set_file(FILE, "one")?;
        let block = file_block(&format!(", on_failure=\"{policy}\""));
        harness.build(&block)?;
        harness.fake.fail(FILE, FetchProblem::ServerError(503))?;
        harness.at(10);
        let built = harness.build(&block)?;
        assert_eq!(built.printed, Vec::<String>::new(), "{policy}");
        assert_eq!(built.warnings.is_empty(), policy == "reuse", "{policy}");
        let fetches = harness.recorded()?;
        let Some(FetchDecision::ReusedAfterFailure { error }) =
            fetches.first().map(|fetch| fetch.decision.clone())
        else {
            return Err(format!("{policy}: {fetches:?}").into());
        };
        assert!(error.contains("503"), "{policy}: {error}");
        assert!(error.contains(FILE), "{policy}: {error}");
        assert_eq!(
            harness.why()?,
            why_golden(&[
                "  fetch 1: file `https://h/a.txt`",
                &format!("    reused the stored copy after the check failed: {error}"),
                &format!("    revision: `{v1}` before, `{v1}` now"),
                "    stale: the copy used was not verified upstream",
                "    files: 0 written, 0 removed, 0 adopted",
            ]),
            "{policy}"
        );
    }
    Ok(())
}

/// D14.1 for a tree: the first mirror adopts a file that already holds upstream's
/// content and writes the other; after upstream drops one file and changes the
/// other, the next build removes one and writes one.
#[test]
fn a_tree_counts_the_files_written_removed_and_adopted() -> TestResult {
    let harness = Harness::new()?;
    let tree = "s3://b/docs/";
    let v1 = harness.fake.set_tree(tree, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
    ])?;
    harness.write("docs/a.md", "A")?;
    let block = format!("fetch(\"{tree}\", \"docs/\")\n");
    harness.build(&block)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: tree `s3://b/docs/`",
            "    checked upstream: changed",
            &format!("    revision: none before, `{v1}` now"),
            "    files: 1 written, 0 removed, 1 adopted",
        ])
    );

    let next = harness
        .fake
        .set_tree(tree, [FakeEntry::file("b.md", "B2")])?;
    harness.build(&block)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: tree `s3://b/docs/`",
            "    checked upstream: changed",
            &format!("    revision: `{v1}` before, `{next}` now"),
            "    files: 1 written, 1 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// D14.1 for a remote module: a module is recorded with the task, with its
/// revisions and without file counts.
#[test]
fn a_remote_module_is_shown_with_its_revisions() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file("https://h/lib.star", "x = 1\n")?;
    let block = "load(\"https://h/lib.star\", \"x\")\nprint(x)\n";
    harness.build(block)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: module `https://h/lib.star`",
            "    checked upstream: changed",
            &format!("    revision: none before, `{v1}` now"),
        ])
    );
    harness.build(block)?;
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: module `https://h/lib.star`",
            "    checked upstream: unchanged",
            &format!("    revision: `{v1}` before, `{v1}` now"),
        ])
    );
    Ok(())
}

/// D14.1, read at a parent's commit: a module that a remote module loads by a
/// relative path is read at the commit of the module that loads it, which the
/// cache holds after the first build, so upstream is not asked for it.
#[test]
fn a_module_read_at_its_parents_commit_is_shown_so() -> TestResult {
    let harness = Harness::new()?;
    let parent = "git+https://h/r.git//lib/a.star?ref=main";
    harness
        .fake
        .set_file(parent, "load(\"b.star\", \"y\")\nx = y\n")?;
    let commit = harness
        .fake
        .set_file("git+https://h/r.git//lib/b.star?ref=main", "y = 1\n")?;
    let block = format!("load(\"{parent}\", \"x\")\nprint(x)\n");
    harness.build(&block)?;
    harness.build(&block)?;
    let fetches = harness.recorded()?;
    let kinds: Vec<(FetchKind, &FetchDecision)> = fetches
        .iter()
        .map(|fetch| (fetch.kind, &fetch.decision))
        .collect();
    assert_eq!(kinds, [
        (FetchKind::Module, &FetchDecision::Unchanged),
        (FetchKind::Module, &FetchDecision::AtCommit),
    ]);
    let child = fetches.get(1).ok_or("no second fetch")?;
    assert_eq!(child.new_revision.as_deref(), Some(commit.as_str()));
    let text = harness.why()?;
    assert!(
        text.contains(&format!(
            "  fetch 2: module `{}`\n    read at the commit of the module that loads it, \
             which the cache holds, so upstream was not asked\n",
            child.url
        )),
        "{text}"
    );
    assert!(text.contains(&format!("`{commit}` now")), "{text}");
    Ok(())
}

/// D14.2: the one-line output says that a fetch changed files, with the count,
/// and says nothing for a fetch that changed none; `--explain` prints the full
/// decision of every fetch, the unchanged ones included.
#[test]
fn the_build_output_says_when_a_fetch_changed_files() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    let first = harness.build(&file_block(""))?;
    let lines: Vec<Option<String>> = first
        .first_fetches()
        .iter()
        .map(Render::fetch_line)
        .collect();
    assert_eq!(lines, [Some(
        "changed 1 file (1 written, 0 removed)".to_owned()
    )]);
    // The second pass only reused the check and wrote nothing.
    let lines: Vec<Option<String>> = first
        .last_fetches()
        .iter()
        .map(Render::fetch_line)
        .collect();
    assert_eq!(lines, [None]);

    let second = harness.build(&file_block(""))?;
    let fetches = second.last_fetches();
    let fetch = fetches.first().ok_or("no fetch")?;
    assert_eq!(Render::fetch_line(fetch), None);
    assert_eq!(Render::fetch_named(fetch), "file `https://h/a.txt`");
    assert_eq!(Render::fetch_full(fetch), [
        "checked upstream: unchanged".to_owned(),
        format!("revision: `{v1}` before, `{v1}` now"),
        "files: 0 written, 0 removed, 0 adopted".to_owned(),
    ]);

    let removed = FetchExplanation {
        written: 2,
        removed: 1,
        ..fetch.clone()
    };
    assert_eq!(
        Render::fetch_line(&removed).as_deref(),
        Some("changed 3 files (2 written, 1 removed)")
    );
    Ok(())
}

/// The fetches of a task's passes in one build combine by URL, kind and
/// occurrence: a pass that only reused the check keeps the earlier decision and
/// the revision from before the build, the counts add up, and a fetch that the
/// latest run did not make is left out.
#[test]
fn the_passes_of_a_build_combine() {
    let fetch = |url: &str, decision: FetchDecision, old: Option<&str>, written: u64| {
        FetchExplanation {
            url: url.to_owned(),
            kind: FetchKind::File,
            decision,
            old_revision: old.map(str::to_owned),
            new_revision: Some("v2".to_owned()),
            stale: false,
            written,
            removed: 0,
            adopted: 0,
        }
    };
    let earlier = [
        fetch("https://h/a", FetchDecision::Changed, Some("v1"), 1),
        fetch("https://h/gone", FetchDecision::Changed, None, 1),
    ];
    let latest = vec![
        fetch("https://h/a", FetchDecision::Reused, Some("v2"), 1),
        fetch("https://h/new", FetchDecision::Changed, None, 1),
    ];
    assert_eq!(combine_fetches(&earlier, latest), [
        fetch("https://h/a", FetchDecision::Changed, Some("v1"), 2),
        fetch("https://h/new", FetchDecision::Changed, None, 1),
    ]);
}

/// A later pass that made no upstream call and no download, `immutable`,
/// `at_commit`, `fresh` or `offline`, keeps the decision and the revisions of the
/// earlier pass that checked, and adds its counts; a later pass that asked
/// upstream replaces them, keeping only the revision from before the build.
#[test]
fn a_later_pass_replaces_the_decision_only_when_it_asked_upstream() {
    let earlier = FetchExplanation {
        url: FILE.to_owned(),
        kind: FetchKind::File,
        decision: FetchDecision::Changed,
        old_revision: None,
        new_revision: Some("v1".to_owned()),
        stale: false,
        written: 1,
        removed: 0,
        adopted: 0,
    };
    let later = |decision: FetchDecision| {
        FetchExplanation {
            decision,
            old_revision: Some("v1".to_owned()),
            new_revision: Some("v1".to_owned()),
            written: 0,
            removed: 2,
            ..earlier.clone()
        }
    };
    for decision in [
        FetchDecision::Immutable,
        FetchDecision::AtCommit,
        FetchDecision::Fresh { age_seconds: 0 },
        FetchDecision::Offline,
        FetchDecision::Reused,
    ] {
        assert_eq!(
            combine_fetches(std::slice::from_ref(&earlier), vec![later(decision)]),
            [FetchExplanation {
                removed: 2,
                ..earlier.clone()
            }]
        );
    }
    assert_eq!(
        combine_fetches(std::slice::from_ref(&earlier), vec![later(
            FetchDecision::Unchanged
        )]),
        [FetchExplanation {
            decision: FetchDecision::Unchanged,
            old_revision: None,
            written: 1,
            ..later(FetchDecision::Unchanged)
        }]
    );
}

/// A first build of a file pinned by `sha256` downloads it in the first pass,
/// `changed`, and finds it `immutable` in the second; the record shows the
/// download, with no revision before and the file written once.
#[test]
fn the_first_build_of_a_pinned_file_shows_its_download() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "abc")?;
    let block = file_block(&format!(", sha256=\"{ABC_SHA256}\""));
    let built = harness.build(&block)?;
    assert_eq!(built.report.passes.len(), 2);
    let decisions = |fetches: Vec<FetchExplanation>| -> Vec<FetchDecision> {
        fetches.into_iter().map(|fetch| fetch.decision).collect()
    };
    assert_eq!(decisions(built.first_fetches()), [FetchDecision::Changed]);
    assert_eq!(decisions(built.last_fetches()), [FetchDecision::Immutable]);
    assert_eq!(
        harness.why()?,
        why_golden(&[
            "  fetch 1: file `https://h/a.txt`",
            "    checked upstream: changed",
            &format!("    revision: none before, `{v1}` now"),
            "    files: 1 written, 0 removed, 0 adopted",
        ])
    );
    Ok(())
}

/// A module that a remote module loads by a relative path, in a build that takes
/// two passes because a fetch wrote a file, is read at its parent's commit in the
/// second pass; the record keeps the first pass's real read.
#[test]
fn a_module_read_at_its_parents_commit_keeps_the_first_read() -> TestResult {
    let harness = Harness::new()?;
    let parent = "git+https://h/r.git//lib/a.star?ref=main";
    harness
        .fake
        .set_file(parent, "load(\"b.star\", \"y\")\nx = y\n")?;
    harness
        .fake
        .set_file("git+https://h/r.git//lib/b.star?ref=main", "y = 1\n")?;
    harness.fake.set_file(FILE, "one")?;
    let block = format!("load(\"{parent}\", \"x\")\nprint(x)\n{}", file_block(""));
    let built = harness.build(&block)?;
    assert_eq!(built.report.passes.len(), 2);
    let first = built.first_fetches();
    let child = first.get(1).ok_or("no child in the first pass")?;
    assert_eq!(child.kind, FetchKind::Module);
    assert_ne!(child.decision, FetchDecision::AtCommit);
    let last = built.last_fetches();
    assert_eq!(
        last.get(1).map(|fetch| &fetch.decision),
        Some(&FetchDecision::AtCommit)
    );
    let recorded = harness.recorded()?;
    assert_eq!(recorded.get(1), Some(child));
    Ok(())
}

/// The report of `kizz run --output` holds the fetches in text and in JSON, the
/// same in both modes; a report without them, as `kizz execute` writes, has
/// `null`.
#[test]
fn the_run_report_holds_the_fetches() -> TestResult {
    let harness = Harness::new()?;
    let v1 = harness.fake.set_file(FILE, "one")?;
    harness.build(&file_block(""))?;
    let report = Report::new(Vec::new(), None).with_fetches(harness.recorded()?);
    for mode in [ReportMode::Hierarchical, ReportMode::Compact] {
        let text = report.text(mode);
        assert!(
            text.contains(&format!(
                "fetches: 1\n  fetch 1: file https://h/a.txt\n    decision: changed\n    \
                 revision: none before, {v1} now\n    stale: no\n    files: written 1, \
                 removed 0, adopted 0\n"
            )),
            "{text}"
        );
        let json: serde_json::Value = serde_json::from_str(&report.json(mode))?;
        assert_eq!(
            json.get("fetches"),
            Some(&serde_json::json!([{
                "url": FILE,
                "kind": "file",
                "decision": "changed",
                "old_revision": null,
                "new_revision": v1.as_str(),
                "age": null,
                "error": null,
                "stale": false,
                "written": 1,
                "removed": 0,
                "adopted": 0,
            }]))
        );
    }
    let json: serde_json::Value =
        serde_json::from_str(&Report::new(Vec::new(), None).json(ReportMode::Hierarchical))?;
    assert_eq!(json.get("fetches"), Some(&serde_json::Value::Null));
    Ok(())
}

/// A `kizz run` report of a task that made no fetch has no `fetches:` block in
/// text, in either mode, so it reads as the documented examples do, and its JSON
/// still has `fetches: []`.
#[test]
fn a_run_report_without_fetches_has_no_fetches_block() -> TestResult {
    let report = Report::new(Vec::new(), None).with_fetches(Vec::new());
    for mode in [ReportMode::Hierarchical, ReportMode::Compact] {
        assert_eq!(report.text(mode), Report::new(Vec::new(), None).text(mode));
        assert!(!report.text(mode).contains("fetches:"));
        let json: serde_json::Value = serde_json::from_str(&report.json(mode))?;
        assert_eq!(json.get("fetches"), Some(&serde_json::json!([])));
    }
    Ok(())
}

/// No record, `kizz why` output or report holds a credential, a header value or
/// a password that is not redacted: a URL with a user name and a password is
/// recorded by its canonical form, and the value of a request header appears
/// nowhere.
#[test]
fn no_credential_or_header_value_is_recorded_or_shown() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file(FILE, "one")?;
    harness.build(
        "fetch(\"https://someone:hunter2@h/a.txt\", \"a.txt\", headers={\"Authorization\": \
         \"Bearer secret-token\"})\n",
    )?;
    let fetches = harness.recorded()?;
    assert_eq!(
        fetches
            .iter()
            .map(|fetch| fetch.url.as_str())
            .collect::<Vec<_>>(),
        [Source::parse(FILE)?.canonical()]
    );
    let report = Report::new(Vec::new(), None).with_fetches(fetches.clone());
    let shown = [
        format!("{fetches:?}"),
        harness.why()?,
        report.text(ReportMode::Hierarchical),
        report.json(ReportMode::Compact),
    ];
    for text in shown {
        for secret in ["hunter2", "someone", "secret-token", "Authorization"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
    Ok(())
}
