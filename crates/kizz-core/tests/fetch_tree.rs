// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! `fetch()` for trees: mirroring, with the fake fetcher of `kizz-fetch` and a
//! store in a temporary cache.
//!
//! Each test writes its project into a temporary directory and opens a store in
//! another, and builds engines, one per build, whose registry serves every scheme
//! with the fake and whose wall clock the test sets. The fake's call log is the
//! proof of what was checked and downloaded. No test opens a socket, and no test
//! runs a command: the builds use a fake tracer that runs nothing.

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
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    Engine, LoadNotice, PrintSink, RemoteLoads, TaskIdentity, TaskInfo, TaskProgram, WallClock,
    WorkerPool, build, cleanup, parse_tasks,
};
use kizz_fetch::{
    Fetcher, Scheme, Source,
    fake::{FakeEntry, FakeFetcher, Operation},
};
use kizz_store::{
    DestinationRecord, LastWriter, PathKey, RelativePath, SourceContent, SourceKey, SourceRecord,
    Store,
};
use kizz_trace::{
    AbsolutePath, Accesses, Cancellation, CapturedOutput, EchoSink, ExtendedAttributes, FirstReads,
    MachineState, OutputStream, RunRequest, RunResult, Termination, TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The time of the first build of each test, in seconds since the Unix epoch.
const START: u64 = 1_800_000_000;

/// The tree that most tests mirror: `docs/` of a git repository at `main`.
const TREE: &str = "git+https://h/r.git//docs/?ref=main";

/// A tracer that runs nothing and reports that the step's program exited with
/// status 0.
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
    /// The printed lines, in order, each with its prefix.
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
/// clock, the tracer and a worker pool.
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
    /// The tracer of every engine.
    tracer: FakeTracer,
    /// The worker pool of every engine.
    pool: WorkerPool,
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
            tracer: FakeTracer,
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

    /// The content of `relative` in the project.
    fn read(
        &self,
        relative: &str,
    ) -> TestResult<String> {
        Ok(fs::read_to_string(self.path(relative))?)
    }

    /// The inode of `relative` in the project, which a write that replaces the
    /// file changes.
    fn inode(
        &self,
        relative: &str,
    ) -> TestResult<u64> {
        Ok(fs::metadata(self.path(relative))?.ino())
    }

    /// The files under the directory `relative` of the project, by their paths
    /// relative to it, sorted.
    fn files(
        &self,
        relative: &str,
    ) -> TestResult<Vec<String>> {
        let root = self.path(relative);
        let mut found = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    found.push(path.strip_prefix(&root)?.display().to_string());
                }
            }
        }
        found.sort();
        Ok(found)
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

    /// An engine for a new build whose registry serves every scheme with the fake.
    fn engine(&self) -> Engine<'_> {
        let fake: Arc<dyn Fetcher> = self.fake.clone();
        let clock: Arc<dyn WallClock> = self.clock.clone();
        Engine::new(
            &self.tracer,
            &self.store,
            &NoEcho,
            Cancellation::new(),
            None,
            &self.pool,
        )
        .with_fetchers(kizz_fetch::Registry::from_pairs(
            Scheme::ALL
                .into_iter()
                .map(|scheme| (scheme, Arc::clone(&fake))),
        ))
        .with_wall_clock(clock)
    }

    /// A task in the project whose block, which opens on line 3 of its `kizz.md`,
    /// is `source`.
    fn task(
        &self,
        source: &str,
    ) -> TestResult<TaskInfo> {
        Ok(TaskInfo {
            dir: AbsolutePath::new(self.project.path())?,
            file: AbsolutePath::new(self.path("kizz.md"))?,
            relative_file: PathBuf::from("kizz.md"),
            line: 3,
            index: 0,
            name: "build".to_owned(),
            heading: Some("Build".to_owned()),
            targets: vec!["ci".to_owned()],
            selected: vec!["ci".to_owned()],
            args: Vec::new(),
            cache_never: false,
            interactive: false,
            source: source.to_owned(),
        })
    }

    /// The operations that the fake received since the last time, emptying its log.
    fn operations(&self) -> TestResult<Vec<Operation>> {
        Ok(self
            .fake
            .take_calls()?
            .into_iter()
            .map(|call| call.operation)
            .collect())
    }

    /// The entries whose content the fake was asked for since the last time,
    /// sorted, emptying its log.
    fn downloaded(&self) -> TestResult<Vec<String>> {
        let mut entries: Vec<String> = self
            .fake
            .take_calls()?
            .into_iter()
            .filter(|call| call.operation == Operation::GetEntry)
            .filter_map(|call| call.entry)
            .collect();
        entries.sort();
        Ok(entries)
    }

    /// The destination record of the project directory `relative`.
    fn destination(
        &self,
        relative: &str,
    ) -> TestResult<Option<DestinationRecord>> {
        Ok(self
            .store
            .read()?
            .get::<DestinationRecord>(&PathKey(self.path(relative)))?)
    }

    /// The paths of the files of the destination record of `relative`.
    fn recorded(
        &self,
        relative: &str,
    ) -> TestResult<Vec<String>> {
        Ok(self.destination(relative)?.map_or_default(|record| {
            record
                .files
                .keys()
                .map(|path| path.as_path().display().to_string())
                .collect()
        }))
    }
}

/// What a task program did: the lines it printed, without their prefix, the files
/// it changed, and its file accesses.
struct Ran {
    /// The printed lines.
    lines: Vec<String>,
    /// The changed files, in the order they first changed.
    changes: Vec<AbsolutePath>,
    /// The file accesses.
    accesses: Accesses,
}

impl Ran {
    /// Whether the program recorded a write of `path`.
    fn wrote(
        &self,
        path: &Path,
    ) -> bool {
        self.accesses.iter().any(|(accessed, kinds)| {
            accessed.as_path() == path && kinds.to_string().contains("write")
        })
    }

    /// Whether the program changed `path`.
    fn changed(
        &self,
        path: &Path,
    ) -> bool {
        self.changes.iter().any(|changed| changed.as_path() == path)
    }
}

/// Load and run the program of `task` in the build of `engine`, its `fetch()` calls
/// through the engine's fetch cache, and return what it did, or its failure.
fn run_in(
    engine: &Engine<'_>,
    task: TaskInfo,
) -> Result<Ran, String> {
    run_owning(engine, task, None)
}

/// Run the program of `task` as [`run_in`] does, in a build whose run directory's
/// preload file, which kizz owns, is `owned`.
fn run_owning(
    engine: &Engine<'_>,
    task: TaskInfo,
    owned: Option<AbsolutePath>,
) -> Result<Ran, String> {
    let printed = Printed::default();
    let caller = BTreeMap::new();
    let load = TaskProgram::load_owning(
        task,
        &printed,
        false,
        Some(RemoteLoads {
            fetch: engine.fetch_cache(),
            caller: &caller,
        }),
        owned,
    );
    let mut changes = load.changes;
    let mut accesses = load.accesses;
    let program = load.program.map_err(|failure| failure.to_string())?;
    let steps = engine.task_for(TaskIdentity::of(&program));
    let run = program.run_fetching(&caller, &steps, &printed, Some(engine.fetch_cache()));
    changes.merge(run.changes);
    accesses.merge(run.accesses);
    run.result.map_err(|failure| failure.to_string())?;
    let lines = printed
        .lines
        .borrow()
        .iter()
        .map(|line| {
            line.split_once(": ")
                .map_or_else(|| line.clone(), |(_task, text)| text.to_owned())
        })
        .collect();
    Ok(Ran {
        lines,
        changes: changes.paths(),
        accesses,
    })
}

/// The block's run in the build of `engine`, which must succeed.
fn ran(
    engine: &Engine<'_>,
    harness: &Harness,
    block: &str,
) -> TestResult<Ran> {
    Ok(run_in(engine, harness.task(block)?)?)
}

/// The failure of the block's run in the build of `engine`, which must fail.
fn failure(
    engine: &Engine<'_>,
    harness: &Harness,
    block: &str,
) -> TestResult<String> {
    match run_in(engine, harness.task(block)?) {
        Ok(_) => Err(format!("the block succeeded: {block}").into()),
        Err(message) => Ok(message),
    }
}

/// A block that mirrors `url` into `to` with the extra arguments `extra` and
/// prints the result's `files` and `changed`.
fn mirror(
    url: &str,
    to: &str,
    extra: &str,
) -> String {
    format!("r = fetch(\"{url}\", \"{to}\"{extra})\nprint(r.files, r.changed)\n")
}

/// The canonical URL of `url`.
fn canonical(url: &str) -> TestResult<String> {
    Ok(Source::parse(url)?.canonical().to_owned())
}

/// Recorded, same content: nothing is written and no file is replaced; no record,
/// same content: the file is adopted into the record and nothing is written.
#[test]
fn the_same_content_is_left_alone_or_adopted() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("sub/b.md", "B"),
    ])?;
    harness.write("out/sub/b.md", "B")?;
    let adopted = harness.inode("out/sub/b.md")?;
    let first = ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(first.lines, ["[\"a.md\", \"sub/b.md\"] True"]);
    assert_eq!(harness.inode("out/sub/b.md")?, adopted);
    assert!(!first.changed(&harness.path("out/sub/b.md")));
    assert!(first.changed(&harness.path("out/a.md")));
    assert_eq!(harness.recorded("out")?, ["a.md", "sub/b.md"]);

    let written = harness.inode("out/a.md")?;
    let modified = fs::metadata(harness.path("out/a.md"))?.modified()?;
    harness.at(10);
    let second = ran(&harness.engine(), &harness, &mirror(TREE, "out", ""))?;
    assert_eq!(second.lines, ["[\"a.md\", \"sub/b.md\"] False"]);
    assert!(second.changes.is_empty(), "{:?}", second.changes);
    assert_eq!(harness.inode("out/a.md")?, written);
    assert_eq!(
        fs::metadata(harness.path("out/a.md"))?.modified()?,
        modified
    );
    assert_eq!(harness.inode("out/sub/b.md")?, adopted);
    Ok(())
}

/// In upstream with other content: overwritten, whether recorded or not; a
/// recorded file that was also edited locally since it was fetched is named by a
/// warning, and one that was not edited is overwritten silently.
#[test]
fn differing_content_is_overwritten() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A1"),
        FakeEntry::file("b.md", "B1"),
        FakeEntry::file("c.md", "C1"),
    ])?;
    harness.write("out/c.md", "local")?;
    let engine = harness.engine();
    ran(&engine, &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(harness.read("out/c.md")?, "C1");
    assert_eq!(engine.load_notices()?, []);

    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A2"),
        FakeEntry::file("b.md", "B2"),
        FakeEntry::file("c.md", "C1"),
    ])?;
    harness.write("out/b.md", "edited")?;
    harness.at(10);
    let engine = harness.engine();
    let second = ran(&engine, &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(second.lines, ["[\"a.md\", \"b.md\", \"c.md\"] True"]);
    assert_eq!(harness.read("out/a.md")?, "A2");
    assert_eq!(harness.read("out/b.md")?, "B2");
    assert_eq!(engine.load_notices()?, [LoadNotice::Overwritten {
        site: "kizz.md:4".to_owned(),
        url: TREE.to_owned(),
        path: harness.path("out/b.md").display().to_string(),
    }]);
    let shown = engine
        .load_notices()?
        .first()
        .map_or_default(ToString::to_string);
    assert!(shown.contains("was edited since"), "{shown}");
    Ok(())
}

/// Recorded, and no longer in upstream or filtered out by a changed `match`:
/// deleted, as a recorded write and a change; the result of a call that only
/// deleted a file says it changed.
#[test]
fn files_that_no_longer_belong_are_deleted() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
        FakeEntry::file("sub/c.txt", "C"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("sub/c.txt", "C"),
    ])?;
    harness.at(10);
    let second = ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(second.lines, ["[\"a.md\", \"sub/c.txt\"] True"]);
    assert_eq!(harness.files("out")?, ["a.md", "sub/c.txt"]);
    assert!(second.changed(&harness.path("out/b.md")));
    assert!(second.wrote(&harness.path("out/b.md")));
    assert_eq!(second.changes.len(), 1, "{:?}", second.changes);

    harness.at(20);
    let third = ran(
        &harness.engine(),
        &harness,
        &mirror(TREE, "out/", ", match=[\"*.md\"]"),
    )?;
    assert_eq!(third.lines, ["[\"a.md\"] True"]);
    assert_eq!(harness.files("out")?, ["a.md"]);
    assert!(!harness.path("out/sub").exists());
    assert_eq!(harness.recorded("out")?, ["a.md"]);
    Ok(())
}

/// No record, and not in upstream or filtered out: the call fails, names every
/// offending path, and writes and deletes nothing, not even the acceptable parts
/// of the plan; other tasks of the build still run; once the files are removed,
/// the mirror goes on.
#[test]
fn untracked_files_stop_the_mirror() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("gone.md", "G"),
    ])?;
    harness.fake.set_file("https://h/other.txt", "other")?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    harness.write("out/stray.txt", "mine")?;
    harness.write("out/deep/stray.md", "mine too")?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A2")])?;
    let before = harness.destination("out")?;
    harness.at(10);
    let message = failure(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert!(
        message.contains("would delete files that no fetch wrote there: deep/stray.md, stray.txt"),
        "{message}"
    );
    assert_eq!(harness.read("out/a.md")?, "A");
    assert_eq!(harness.read("out/gone.md")?, "G");
    assert_eq!(harness.destination("out")?, before);

    harness.write(
        "kizz.md",
        &format!(
            "# Mirror\n\n```starlark mirror tags=[ci]\nfetch(\"{TREE}\", \"out/\")\n```\n\n# Other\n\n```starlark \
             other tags=[ci]\nfetch(\"https://h/other.txt\", \"other.txt\")\n```\n"
        ),
    )?;
    let file = harness.path("kizz.md");
    let parsed = parse_tasks(&file, Path::new("kizz.md"), &fs::read_to_string(&file)?);
    let tasks: Vec<TaskInfo> = parsed
        .tasks
        .iter()
        .map(|task| TaskInfo::new(task, &["ci".to_owned()]))
        .collect::<Result<_, _>>()?;
    let report = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &BTreeMap::new(),
        &Printed::default(),
        &kizz_core::NoEvents,
    )?;
    assert!(!report.succeeded(), "{:?}", report.outcome);
    assert_eq!(harness.read("other.txt")?, "other");
    assert_eq!(harness.read("out/a.md")?, "A");

    fs::remove_file(harness.path("out/stray.txt"))?;
    fs::remove_dir_all(harness.path("out/deep"))?;
    let after = ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(after.lines, ["[\"a.md\"] True"]);
    assert_eq!(harness.files("out")?, ["a.md"]);
    assert_eq!(harness.read("out/a.md")?, "A2");
    Ok(())
}

/// Recorded and missing locally: restored from the store, with no request, when
/// no check is due: already checked in the build, or fresh by `ttl`.
#[test]
fn missing_recorded_files_are_restored() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
    ])?;
    let engine = harness.engine();
    ran(&engine, &harness, &mirror(TREE, "out/", ", ttl=3600"))?;
    harness.operations()?;
    fs::remove_file(harness.path("out/a.md"))?;
    let again = ran(&engine, &harness, &mirror(TREE, "out/", ", ttl=3600"))?;
    assert_eq!(again.lines, ["[\"a.md\", \"b.md\"] True"]);
    assert_eq!(harness.read("out/a.md")?, "A");
    assert_eq!(harness.operations()?, []);

    harness.at(60);
    fs::remove_file(harness.path("out/b.md"))?;
    ran(
        &harness.engine(),
        &harness,
        &mirror(TREE, "out/", ", ttl=3600"),
    )?;
    assert_eq!(harness.read("out/b.md")?, "B");
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D9.1: a `to` that is a file fails; a missing destination directory is created,
/// with or without a trailing `/`, and recorded as created.
#[test]
fn the_destination_is_a_directory() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness.write("file.txt", "x")?;
    let engine = harness.engine();
    let message = failure(&engine, &harness, &mirror(TREE, "file.txt", ""))?;
    assert!(
        message.contains(&format!(
            "`to` names {}, which is a file",
            harness.path("file.txt").display()
        )),
        "{message}"
    );
    assert_eq!(harness.read("file.txt")?, "x");
    ran(&engine, &harness, &mirror(TREE, "new/deeper", ""))?;
    assert_eq!(harness.read("new/deeper/a.md")?, "A");
    let record = harness
        .destination("new/deeper")?
        .ok_or("no destination record")?;
    assert!(record.created_dirs.contains(&RelativePath::new("")));
    Ok(())
}

/// D9.2 and P3: literal, glob and `re:` patterns select by the path relative to the
/// tree's root; `*` stays within a component and `**` crosses them; a pattern
/// that matches nothing is no failure; an omitted `match` and `None` take
/// everything; an empty list, an absolute or `~/` pattern, a malformed glob or
/// regular expression, and a `match` that is not a list fail.
#[test]
fn match_selects_by_the_path_in_the_tree() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "a"),
        FakeEntry::file("sub/b.md", "b"),
        FakeEntry::file("sub/deep/c.md", "c"),
        FakeEntry::file("sub/y.svg", "y"),
        FakeEntry::file("x.txt", "x"),
    ])?;
    let everything = "[\"a.md\", \"sub/b.md\", \"sub/deep/c.md\", \"sub/y.svg\", \"x.txt\"] True";
    let engine = harness.engine();
    for (index, (extra, expected)) in [
        (", match=[\"*.md\"]", "[\"a.md\"] True"),
        (
            ", match=[\"**/*.md\"]",
            "[\"a.md\", \"sub/b.md\", \"sub/deep/c.md\"] True",
        ),
        (
            ", match=[\"sub/y.svg\", \"./x.txt\"]",
            "[\"sub/y.svg\", \"x.txt\"] True",
        ),
        (", match=[\"re:^sub/.*\\\\.svg$\"]", "[\"sub/y.svg\"] True"),
        (", match=[\"nothing/*\"]", "[] False"),
        (", match=None", everything),
        ("", everything),
    ]
    .into_iter()
    .enumerate()
    {
        let shown = ran(
            &engine,
            &harness,
            &mirror(TREE, &format!("m{index}/"), extra),
        )?;
        assert_eq!(shown.lines, [expected], "{extra}");
    }
    for (extra, expected) in [
        (", match=[]", "`match` is an empty list"),
        (
            ", match=[\"/a.md\"]",
            "the `match` pattern \"/a.md\" is not relative; `match` patterns are relative to the \
             root of the fetched tree",
        ),
        (
            ", match=[\"~/a.md\"]",
            "the `match` pattern \"~/a.md\" is not relative",
        ),
        (", match=[\"a[\"]", "invalid glob pattern `a[`"),
        (
            ", match=[\"re:(\"]",
            "invalid regular expression in pattern `re:(`",
        ),
        (", match=\"*.md\"", "`match` accepts a list of patterns"),
        (", match=[1]", "`match` accepts a list of patterns"),
    ] {
        let message = failure(&engine, &harness, &mirror(TREE, "bad/", extra))?;
        assert!(message.contains(expected), "{extra}: {message}");
    }
    assert!(!harness.path("bad").exists());
    Ok(())
}

/// D9.5: a directory that the fetch created is removed when its last fetched file
/// goes; a directory that existed before the fetch, or that still holds a fetched
/// file, is kept.
#[test]
fn created_directories_go_with_their_last_file() -> TestResult {
    let harness = Harness::new()?;
    fs::create_dir_all(harness.path("out/old"))?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("old/a.md", "a"),
        FakeEntry::file("new/b.md", "b"),
        FakeEntry::file("new/c.md", "c"),
        FakeEntry::file("gone/d/e.md", "e"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    let created = |harness: &Harness| -> TestResult<Vec<String>> {
        Ok(harness.destination("out")?.map_or_default(|record| {
            record
                .created_dirs
                .iter()
                .map(|dir| dir.as_path().display().to_string())
                .collect()
        }))
    };
    assert_eq!(created(&harness)?, ["gone", "gone/d", "new"]);

    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("new/c.md", "c")])?;
    harness.at(10);
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert!(harness.path("out/old").is_dir());
    assert!(harness.path("out/new").is_dir());
    assert!(!harness.path("out/gone").exists());
    assert_eq!(created(&harness)?, ["new"]);

    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("top.md", "t")])?;
    harness.at(20);
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert!(!harness.path("out/new").exists());
    assert!(harness.path("out/old").is_dir());
    assert_eq!(harness.files("out")?, ["top.md"]);
    Ok(())
}

/// D9.6: a changed `ref`, then a changed `match`, continue the same mirror: files
/// that no longer belong are deleted, new ones written, and the destination
/// record names the new source.
#[test]
fn a_changed_ref_or_match_continues_the_mirror() -> TestResult {
    let harness = Harness::new()?;
    let v2 = "git+https://h/r.git//docs/?ref=v2";
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
    ])?;
    harness.fake.set_tree(v2, [
        FakeEntry::file("b.md", "B2"),
        FakeEntry::file("c.md", "C"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(
        harness.destination("out")?.map(|record| record.source),
        Some(canonical(TREE)?)
    );
    harness.at(10);
    let second = ran(&harness.engine(), &harness, &mirror(v2, "out/", ""))?;
    assert_eq!(second.lines, ["[\"b.md\", \"c.md\"] True"]);
    assert_eq!(harness.files("out")?, ["b.md", "c.md"]);
    assert_eq!(harness.read("out/b.md")?, "B2");
    assert_eq!(
        harness.destination("out")?.map(|record| record.source),
        Some(canonical(v2)?)
    );
    harness.at(20);
    ran(
        &harness.engine(),
        &harness,
        &mirror(v2, "out/", ", match=[\"c.md\"]"),
    )?;
    assert_eq!(harness.files("out")?, ["c.md"]);
    Ok(())
}

/// D9.7: a mirror inside another of the build, either way round, and two sources
/// into one directory fail the later call, naming both fetches and their calls;
/// one source twice into one directory is fine; a mirror inside or around one that
/// an earlier build recorded fails naming it; and a single file fetched into a
/// mirror is an untracked file there.
#[test]
fn overlapping_mirrors_fail() -> TestResult {
    let harness = Harness::new()?;
    let other = "git+https://h/o.git//x/?ref=main";
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness
        .fake
        .set_tree(other, [FakeEntry::file("z.md", "Z")])?;
    harness.fake.set_file("https://h/f.txt", "f")?;
    let engine = harness.engine();
    for (first, second) in [("a/", "a/b/"), ("c/b/", "c/")] {
        let message = failure(
            &engine,
            &harness,
            &format!("fetch(\"{TREE}\", \"{first}\")\nfetch(\"{other}\", \"{second}\")\n"),
        )?;
        for expected in [
            "lie one inside the other",
            TREE,
            other,
            "at kizz.md:4",
            "at kizz.md:5",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
    }
    let message = failure(
        &engine,
        &harness,
        &format!("fetch(\"{TREE}\", \"d/\")\nfetch(\"{other}\", \"d\")\n"),
    )?;
    assert!(
        message.contains(
            "is the destination of two `fetch()` calls of this build with different sources"
        ),
        "{message}"
    );
    ran(
        &engine,
        &harness,
        &format!("fetch(\"{TREE}\", \"e/\")\nfetch(\"{TREE}\", \"./e\")\n"),
    )?;

    // Recorded by an earlier build, by another task.
    ran(&engine, &harness, &format!("fetch(\"{TREE}\", \"m/\")\n"))?;
    harness.at(10);
    let later = harness.engine();
    for to in ["m/inner/", "."] {
        let message = failure(
            &later,
            &harness,
            &format!("# another task\nfetch(\"{other}\", \"{to}\")\n"),
        )?;
        assert!(
            message.contains(&format!(
                "where an earlier build mirrored `{}`",
                canonical(TREE)?
            )),
            "{message}"
        );
    }

    // A single file fetched into a mirror stops the mirror's next call.
    ran(
        &later,
        &harness,
        "fetch(\"https://h/f.txt\", \"m/f.txt\")\n",
    )?;
    harness.at(20);
    let message = failure(
        &harness.engine(),
        &harness,
        &format!("fetch(\"{TREE}\", \"m/\")\n"),
    )?;
    assert!(
        message.contains("would delete files that no fetch wrote there: f.txt"),
        "{message}"
    );
    Ok(())
}

/// D9.8: a symbolic link or a submodule that passes the filter fails the task and
/// names the entry and its kind, before anything is written; one that the filter
/// excludes does not; the executable bit is set, and a change of only that bit is
/// applied without a download; every bad entry path fails before anything is
/// written.
#[test]
fn links_submodules_executable_bits_and_bad_paths() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::symbolic_link("link", "a.md"),
        FakeEntry::submodule("module", "0123"),
    ])?;
    let engine = harness.engine();
    let message = failure(&engine, &harness, &mirror(TREE, "out/", ""))?;
    for expected in ["`link` is a symbolic link", "`module` is a submodule"] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
    assert!(!harness.path("out").exists());
    let shown = ran(
        &engine,
        &harness,
        &mirror(TREE, "out/", ", match=[\"*.md\"]"),
    )?;
    assert_eq!(shown.lines, ["[\"a.md\"] True"]);

    let tools = "git+https://h/t.git//bin/?ref=main";
    harness.fake.set_tree(tools, [
        FakeEntry::executable("run.sh", "#!/bin/sh\n"),
        FakeEntry::file("plain", "p"),
    ])?;
    ran(&engine, &harness, &mirror(tools, "tools/", ""))?;
    let mode = |relative: &str| -> TestResult<u32> {
        Ok(fs::metadata(harness.path(relative))?.permissions().mode())
    };
    assert_ne!(mode("tools/run.sh")? & 0o100, 0);
    assert_eq!(mode("tools/plain")? & 0o111, 0);
    harness.fake.set_tree(tools, [
        FakeEntry::file("run.sh", "#!/bin/sh\n"),
        FakeEntry::executable("plain", "p"),
    ])?;
    harness.at(10);
    harness.operations()?;
    let flipped = ran(&harness.engine(), &harness, &mirror(tools, "tools/", ""))?;
    assert_eq!(flipped.lines, ["[\"plain\", \"run.sh\"] True"]);
    assert_eq!(mode("tools/run.sh")? & 0o111, 0);
    assert_ne!(mode("tools/plain")? & 0o100, 0);
    assert_eq!(harness.downloaded()?, Vec::<String>::new());

    for (index, path) in ["../evil", "a//b", "a\\b", "/abs", "a\nb", "a\0b"]
        .into_iter()
        .enumerate()
    {
        let url = format!("git+https://h/bad{index}.git//?ref=main");
        harness.fake.set_tree(&url, [
            FakeEntry::file("fine.md", "f"),
            FakeEntry::file(path, "x"),
        ])?;
        let message = failure(&harness.engine(), &harness, &mirror(&url, "bad/", ""))?;
        assert!(message.contains("is rejected"), "{path:?}: {message}");
        assert!(!harness.path("bad").exists(), "{path:?}");
    }
    Ok(())
}

/// D9.9 and decision 13: with an unchanged tree no content is requested; after one
/// upstream file changes exactly that file is downloaded; with `match`, only the
/// matching files are downloaded, never the others; widening `match` downloads
/// exactly the newly matching files; and the same holds for a tree whose entries
/// have unknown sizes.
#[test]
fn only_matching_and_changed_files_are_downloaded() -> TestResult {
    for unknown in [false, true] {
        let harness = Harness::new()?;
        let entry = |path: &str, content: &str| {
            let entry = FakeEntry::file(path, content);
            if unknown {
                entry.with_unknown_size()
            } else {
                entry
            }
        };
        let tree = |guide: &str| {
            [
                entry("guide.md", guide),
                entry("img/fig.svg", "<svg/>"),
                entry("img/raw.png", "png"),
                entry("notes.txt", "notes"),
                entry("deep/x/readme.md", "readme"),
            ]
        };
        harness.fake.set_tree(TREE, tree("one"))?;
        let narrow = ", match=[\"**/*.md\", \"**/*.svg\"]";
        ran(&harness.engine(), &harness, &mirror(TREE, "docs/", narrow))?;
        assert_eq!(harness.downloaded()?, [
            "deep/x/readme.md",
            "guide.md",
            "img/fig.svg"
        ]);
        assert_eq!(harness.files("docs")?, [
            "deep/x/readme.md",
            "guide.md",
            "img/fig.svg"
        ]);

        harness.at(10);
        ran(&harness.engine(), &harness, &mirror(TREE, "docs/", narrow))?;
        assert_eq!(harness.operations()?, [Operation::Resolve], "{unknown}");

        harness.fake.set_tree(TREE, tree("two"))?;
        harness.at(20);
        ran(&harness.engine(), &harness, &mirror(TREE, "docs/", narrow))?;
        assert_eq!(harness.downloaded()?, ["guide.md"]);
        assert_eq!(harness.read("docs/guide.md")?, "two");

        harness.at(30);
        ran(
            &harness.engine(),
            &harness,
            &mirror(
                TREE,
                "docs/",
                ", match=[\"**/*.md\", \"**/*.svg\", \"*.txt\"]",
            ),
        )?;
        assert_eq!(harness.downloaded()?, ["notes.txt"]);
    }
    Ok(())
}

/// D3.2: for `git+` and `s3`, a file URL whose upstream is a tree and a tree URL
/// whose upstream is a file fail with the message to add or remove the trailing
/// `/`; an `https` URL whose path ends in `/` is one file, not a mirror.
#[test]
fn files_and_trees_are_told_apart() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness
        .fake
        .set_file("git+https://h/r.git//one.txt?ref=main", "1")?;
    harness
        .fake
        .set_tree("s3://b/p/", [FakeEntry::file("k", "K")])?;
    harness.fake.set_file("s3://b/f", "F")?;
    harness
        .fake
        .set_file("https://h/download/latest/", "binary")?;
    let engine = harness.engine();
    for (url, to, expected) in [
        (
            "git+https://h/r.git//docs?ref=main",
            "d",
            "add a trailing `/`",
        ),
        (
            "git+https://h/r.git//one.txt/?ref=main",
            "t/",
            "remove the trailing `/`",
        ),
        ("s3://b/p", "p", "add a trailing `/`"),
        ("s3://b/f/", "f/", "remove the trailing `/`"),
    ] {
        let message = failure(&engine, &harness, &format!("fetch(\"{url}\", \"{to}\")\n"))?;
        assert!(message.contains(expected), "{url}: {message}");
    }
    let shown = ran(
        &engine,
        &harness,
        "r = fetch(\"https://h/download/latest/\", \"tool.bin\")\nprint(r.files)\n",
    )?;
    assert_eq!(shown.lines, ["[\"tool.bin\"]"]);
    assert_eq!(harness.read("tool.bin")?, "binary");
    assert_eq!(harness.destination("tool.bin")?, None);
    Ok(())
}

/// The destination record holds the source URL, the files with their hashes and
/// the directories the fetch created; `kizz cache clean` removes it once the
/// directory is deleted.
#[test]
fn the_destination_record_and_cache_clean() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("sub/a.md", "A")])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    let record = harness.destination("out")?.ok_or("no destination record")?;
    assert_eq!(record.source, canonical(TREE)?);
    let hashes = record
        .files
        .get(&RelativePath::new("sub/a.md"))
        .ok_or("sub/a.md is not recorded")?;
    assert_eq!(hashes.blake3.0, *blake3::hash(b"A").as_bytes());
    assert_eq!(
        record.created_dirs,
        BTreeSet::from([RelativePath::new(""), RelativePath::new("sub")])
    );
    cleanup::clean(&harness.store, &harness.pool)?;
    assert!(harness.destination("out")?.is_some());
    fs::remove_dir_all(harness.path("out"))?;
    cleanup::clean(&harness.store, &harness.pool)?;
    assert_eq!(harness.destination("out")?, None);
    Ok(())
}

/// In builds, a pass in which a mirror wrote or deleted a file does work, so the
/// build takes another pass, and the task is the last writer of what it wrote; a
/// build in which the mirror changed nothing settles in one pass.
#[test]
fn mirror_changes_are_work() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
    ])?;
    harness.write(
        "kizz.md",
        &format!("# Mirror\n\n```starlark task-2 tags=[ci]\nfetch(\"{TREE}\", \"out/\")\n```\n"),
    )?;
    let file = harness.path("kizz.md");
    let parsed = parse_tasks(&file, Path::new("kizz.md"), &fs::read_to_string(&file)?);
    let tasks: Vec<TaskInfo> = parsed
        .tasks
        .iter()
        .map(|task| TaskInfo::new(task, &["ci".to_owned()]))
        .collect::<Result<_, _>>()?;
    let passes = |harness: &Harness| -> TestResult<usize> {
        let report = build(
            &harness.engine(),
            &tasks,
            &[],
            None,
            &BTreeMap::new(),
            &Printed::default(),
            &kizz_core::NoEvents,
        )?;
        assert!(report.succeeded(), "{:?}", report.outcome);
        Ok(report.passes.len())
    };
    assert_eq!(passes(&harness)?, 2);
    assert!(
        harness
            .store
            .read()?
            .get::<LastWriter>(&PathKey(harness.path("out/a.md")))?
            .is_some()
    );
    harness.at(10);
    assert_eq!(passes(&harness)?, 1);
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness.at(20);
    assert_eq!(passes(&harness)?, 2);
    assert_eq!(harness.files("out")?, ["a.md"]);
    Ok(())
}

/// The created directories of the destination record of `relative`, sorted.
fn created_dirs(
    harness: &Harness,
    relative: &str,
) -> TestResult<Vec<String>> {
    Ok(harness.destination(relative)?.map_or_default(|record| {
        record
            .created_dirs
            .iter()
            .map(|dir| dir.as_path().display().to_string())
            .collect()
    }))
}

/// Store `record` as the destination record of the project directory `relative`.
fn put_destination(
    harness: &Harness,
    relative: &str,
    record: &DestinationRecord,
) -> TestResult {
    let mut txn = harness.store.write()?;
    txn.put(&PathKey(harness.path(relative)), record)?;
    txn.commit()?;
    Ok(())
}

/// The names in the directory `dir`, sorted.
fn names(dir: &Path) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// A failure part way through applying a mirror (a file whose name is too long
/// to create, after other files were written and a directory created) leaves a
/// destination record that names what is on disk: the next build deletes a file
/// that the failed call wrote, instead of calling it untracked, and removes the
/// directory that the failed call created with its last file.
#[test]
fn a_failed_apply_leaves_a_true_record() -> TestResult {
    let harness = Harness::new()?;
    let long = format!("{}.md", "z".repeat(300));
    harness.fake.set_tree(TREE, [
        FakeEntry::file("keep.md", "K"),
        FakeEntry::file("made/x.md", "X"),
        FakeEntry::file(&long, "L"),
    ])?;
    let message = failure(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert!(message.contains("cannot write"), "{message}");
    assert_eq!(harness.files("out")?, ["keep.md", "made/x.md"]);
    assert_eq!(harness.recorded("out")?, ["keep.md", "made/x.md"]);
    assert_eq!(created_dirs(&harness, "out")?, ["", "made"]);

    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("keep.md", "K")])?;
    harness.at(10);
    let next = ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(next.lines, ["[\"keep.md\"] True"]);
    assert_eq!(harness.files("out")?, ["keep.md"]);
    assert!(!harness.path("out/made").exists());
    assert_eq!(harness.recorded("out")?, ["keep.md"]);
    assert_eq!(created_dirs(&harness, "out")?, [""]);
    Ok(())
}

/// A process death between the record written before the first change and the
/// final one: the record then holds the previous record's files with their
/// recorded hashes and the new paths with their upstream hashes (the record that
/// the unit test `the_record_ahead_keeps_recorded_hashes` of `mirror.rs` pins),
/// and only some files were overwritten. The next build finishes the mirror with
/// no "edited locally" warning: neither for the file the crashed call wrote
/// (`a.md`, which holds the upstream content) nor for the one it had not reached
/// (`b.md`, which holds its recorded content).
#[test]
fn a_crash_between_the_record_writes_warns_of_no_edit() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A1"),
        FakeEntry::file("b.md", "B1"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    let before = harness.destination("out")?.ok_or("no record")?;

    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A2"),
        FakeEntry::file("b.md", "B2"),
        FakeEntry::file("c.md", "C"),
    ])?;
    harness.at(10);
    ran(&harness.engine(), &harness, &mirror(TREE, "probe/", ""))?;
    let after = harness.destination("probe")?.ok_or("no record")?;

    let mut crashed = before;
    let new = RelativePath(PathBuf::from("c.md"));
    let hashes = *after.files.get(&new).ok_or("no c.md")?;
    crashed.files.insert(new, hashes);
    put_destination(&harness, "out", &crashed)?;
    harness.write("out/a.md", "A2")?;

    harness.at(20);
    let engine = harness.engine();
    let next = ran(&engine, &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(next.lines, ["[\"a.md\", \"b.md\", \"c.md\"] True"]);
    assert_eq!(engine.load_notices()?, []);
    assert_eq!(harness.read("out/a.md")?, "A2");
    assert_eq!(harness.read("out/b.md")?, "B2");
    assert_eq!(harness.read("out/c.md")?, "C");
    let record = harness.destination("out")?.ok_or("no record")?;
    assert_eq!(record.files, after.files);
    Ok(())
}

/// Paths read back from the store are checked by the rules of listed entry paths
/// before anything changes: a destination record that names created directories
/// or files outside the destination, and a stored tree served without a listing
/// that holds `../evil`, fail the call, and nothing outside the destination is
/// written or removed.
#[test]
fn stored_paths_are_checked() -> TestResult {
    let harness = Harness::new()?;
    let elsewhere = tempfile::tempdir()?;
    fs::create_dir_all(harness.path("outside"))?;
    harness.write("victim.txt", "V")?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    ran(
        &harness.engine(),
        &harness,
        &mirror(TREE, "out/", ", ttl=3600"),
    )?;
    let clean = harness.destination("out")?.ok_or("no destination record")?;

    let mut crafted = clean.clone();
    crafted.created_dirs.insert(RelativePath::new("../outside"));
    crafted
        .created_dirs
        .insert(RelativePath::new(elsewhere.path()));
    crafted.files.insert(
        RelativePath::new("../victim.txt"),
        *clean
            .files
            .get(&RelativePath::new("a.md"))
            .ok_or("a.md is not recorded")?,
    );
    put_destination(&harness, "out", &crafted)?;
    fs::remove_file(harness.path("out/a.md"))?;
    harness.at(10);
    let message = failure(
        &harness.engine(),
        &harness,
        &mirror(TREE, "out/", ", ttl=3600"),
    )?;
    let absolute = format!(
        "the recorded created directory {:?}",
        elsewhere.path().display().to_string()
    );
    for expected in [
        "the recorded created directory \"../outside\"",
        absolute.as_str(),
        "the recorded file \"../victim.txt\"",
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
    assert!(harness.path("outside").is_dir());
    assert!(elsewhere.path().is_dir());
    assert_eq!(harness.read("victim.txt")?, "V");
    assert!(!harness.path("out/a.md").exists());

    put_destination(&harness, "out", &clean)?;
    let key = SourceKey(canonical(TREE)?);
    let mut source = harness
        .store
        .read()?
        .get::<SourceRecord>(&key)?
        .ok_or("no source record")?;
    let SourceContent::Tree { entries } = &mut source.content else {
        return Err("the stored source is not a tree".into());
    };
    let entry = entries
        .get(&RelativePath::new("a.md"))
        .ok_or("no a.md entry")?
        .clone();
    entries.insert(RelativePath::new("../evil"), entry);
    let mut txn = harness.store.write()?;
    txn.put(&key, &source)?;
    txn.commit()?;
    harness.at(20);
    harness.operations()?;
    let message = failure(
        &harness.engine(),
        &harness,
        &mirror(TREE, "out/", ", ttl=3600"),
    )?;
    assert!(message.contains("the tree entry \"../evil\""), "{message}");
    assert_eq!(harness.operations()?, []);
    assert!(!harness.path("evil").exists());
    assert!(!harness.path("out/a.md").exists());
    Ok(())
}

/// A directory that the fetch created, holding only recorded files and
/// directories it created, is removed when upstream turns it into a file; a
/// directory that existed before the fetch, or that holds another file, stops the
/// mirror, naming it, and nothing is changed.
#[test]
fn a_created_directory_becomes_a_file() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("x/a.md", "A"),
        FakeEntry::file("x/sub/b.md", "B"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    harness.fake.set_tree(TREE, [FakeEntry::file("x", "X")])?;
    harness.at(10);
    let turned = ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(turned.lines, ["[\"x\"] True"]);
    assert_eq!(harness.read("out/x")?, "X");
    assert_eq!(harness.recorded("out")?, ["x"]);
    assert_eq!(created_dirs(&harness, "out")?, [""]);

    let before = "git+https://h/b.git//?ref=main";
    fs::create_dir_all(harness.path("pre/y"))?;
    harness
        .fake
        .set_tree(before, [FakeEntry::file("y/a.md", "A")])?;
    ran(&harness.engine(), &harness, &mirror(before, "pre/", ""))?;
    let held = "git+https://h/h.git//?ref=main";
    harness
        .fake
        .set_tree(held, [FakeEntry::file("w/a.md", "A")])?;
    ran(&harness.engine(), &harness, &mirror(held, "held/", ""))?;
    harness.write("held/w/mine.txt", "M")?;

    harness.fake.set_tree(before, [FakeEntry::file("y", "Y")])?;
    harness.fake.set_tree(held, [FakeEntry::file("w", "W")])?;
    harness.at(20);
    for (url, to, dir, kept) in [
        (before, "pre/", "y", "pre/y/a.md"),
        (held, "held/", "w", "held/w/mine.txt"),
    ] {
        let message = failure(&harness.engine(), &harness, &mirror(url, to, ""))?;
        assert!(
            message.contains("would write files where directories are"),
            "{message}"
        );
        assert!(message.contains(&format!(": {dir};")), "{message}");
        assert!(harness.path(kept).is_file(), "{kept}");
    }
    assert!(harness.path("held/w/a.md").is_file());
    Ok(())
}

/// Symbolic links in the destination: a link at a path the mirror writes is
/// replaced by the file, and the file it pointed to is untouched; a link at a
/// directory inside the destination stops the mirror, naming it; a directory the
/// fetch created that was swapped for a link between builds stops the mirror, and
/// the files the link points to are untouched.
#[test]
fn symbolic_links_in_the_destination() -> TestResult {
    let harness = Harness::new()?;
    let elsewhere = tempfile::tempdir()?;
    let secret = elsewhere.path().join("secret.txt");
    fs::write(&secret, "S")?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    fs::create_dir_all(harness.path("out"))?;
    symlink(&secret, harness.path("out/a.md"))?;
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert!(
        fs::symlink_metadata(harness.path("out/a.md"))?
            .file_type()
            .is_file()
    );
    assert_eq!(harness.read("out/a.md")?, "A");
    assert_eq!(fs::read_to_string(&secret)?, "S");

    let linked = "git+https://h/l.git//?ref=main";
    let target = elsewhere.path().join("dir");
    fs::create_dir_all(&target)?;
    fs::write(target.join("keep.txt"), "K")?;
    harness
        .fake
        .set_tree(linked, [FakeEntry::file("sub/b.md", "B")])?;
    fs::create_dir_all(harness.path("linked"))?;
    symlink(&target, harness.path("linked/sub"))?;
    let message = failure(&harness.engine(), &harness, &mirror(linked, "linked/", ""))?;
    assert!(
        message.contains("would delete files that no fetch wrote there: sub;"),
        "{message}"
    );
    assert_eq!(names(&target)?, ["keep.txt"]);

    let swapped = "git+https://h/s.git//?ref=main";
    harness
        .fake
        .set_tree(swapped, [FakeEntry::file("d/a.md", "A")])?;
    ran(
        &harness.engine(),
        &harness,
        &mirror(swapped, "swapped/", ""),
    )?;
    let mine = elsewhere.path().join("mine");
    fs::create_dir_all(&mine)?;
    fs::write(mine.join("a.md"), "MINE")?;
    fs::remove_dir_all(harness.path("swapped/d"))?;
    symlink(&mine, harness.path("swapped/d"))?;
    for (seconds, entry) in [
        (10, FakeEntry::file("d/a.md", "A2")),
        (20, FakeEntry::file("other.md", "O")),
    ] {
        harness.fake.set_tree(swapped, [entry])?;
        harness.at(seconds);
        let message = failure(
            &harness.engine(),
            &harness,
            &mirror(swapped, "swapped/", ""),
        )?;
        assert!(
            message.contains("would delete files that no fetch wrote there: d;"),
            "{message}"
        );
        assert_eq!(names(&mine)?, ["a.md"]);
        assert_eq!(fs::read_to_string(mine.join("a.md"))?, "MINE");
    }
    Ok(())
}

/// A single-file `fetch()` whose destination lies inside a directory that the
/// build also mirrors fails, naming both calls, whichever call comes first. One
/// inside a directory mirrored by an earlier build is an untracked file of that
/// mirror, as `overlapping_mirrors_fail` shows.
#[test]
fn a_single_file_inside_a_mirror_of_the_build_fails() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness.fake.set_file("https://h/f.txt", "f")?;
    for (block, dir) in [
        (
            format!("fetch(\"{TREE}\", \"m/\")\nfetch(\"https://h/f.txt\", \"m/sub/f.txt\")\n"),
            "m",
        ),
        (
            format!("fetch(\"https://h/f.txt\", \"n/f.txt\")\nfetch(\"{TREE}\", \"n\")\n"),
            "n",
        ),
    ] {
        let message = failure(&harness.engine(), &harness, &block)?;
        let shown = harness.path(dir).display().to_string();
        for expected in [
            "lies inside",
            shown.as_str(),
            TREE,
            "https://h/f.txt",
            "at kizz.md:4",
            "at kizz.md:5",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
    }
    assert!(!harness.path("m/sub/f.txt").exists());
    assert!(!harness.path("n/a.md").exists());
    Ok(())
}

/// A mirror never writes or removes the run directory's `.kizz.json`, which kizz
/// owns: a tree that holds the file fails the task and leaves it absent, and a
/// mirror that would delete it, because upstream no longer holds it, fails and
/// leaves it byte for byte.
#[test]
fn a_mirror_never_writes_or_removes_the_run_directory_file() -> TestResult {
    let harness = Harness::new()?;
    let owned = AbsolutePath::new(harness.path("out/.kizz.json"))?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file(".kizz.json", "K"),
        FakeEntry::file("a.md", "A"),
    ])?;
    let Err(message) = run_owning(
        &harness.engine(),
        harness.task(&mirror(TREE, "out/", ""))?,
        Some(owned.clone()),
    ) else {
        return Err("the mirror wrote the file that kizz owns".into());
    };
    assert!(message.contains("kizz owns this file"), "{message}");
    assert!(!harness.path("out/.kizz.json").exists());

    harness.at(10);
    ran(&harness.engine(), &harness, &mirror(TREE, "out/", ""))?;
    assert_eq!(harness.read("out/.kizz.json")?, "K");
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness.at(20);
    let Err(message) = run_owning(
        &harness.engine(),
        harness.task(&mirror(TREE, "out/", ""))?,
        Some(owned),
    ) else {
        return Err("the mirror removed the file that kizz owns".into());
    };
    assert!(message.contains("kizz owns this file"), "{message}");
    assert_eq!(harness.read("out/.kizz.json")?, "K");
    Ok(())
}
