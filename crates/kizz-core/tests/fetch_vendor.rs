// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! `fetch()` of trees with `vendor=True`: vendored mirrors and their
//! `.kizz.vendor`, with the fake fetcher of `kizz-fetch` and a store in a temporary
//! cache; and kizz's own temporary files in a mirror and beside a fetched file.
//!
//! Each test writes its project into a temporary directory and opens a store in
//! another, and builds engines, one per build, whose registry serves every scheme
//! with the fake and whose wall clock the test sets. The fake's call log is the
//! proof of what was checked and downloaded. No test opens a socket. The builds
//! use a fake tracer that runs nothing; one test runs the real `sha256sum` on a
//! `.kizz.vendor`, with an explicit environment.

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
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    Engine, LoadNotice, PrintSink, RemoteLoads, TaskIdentity, TaskInfo, TaskProgram, WallClock,
    WorkerPool,
};
use kizz_fetch::{
    Fetcher, Scheme,
    fake::{FakeEntry, FakeFetcher, Operation},
};
use kizz_store::{DestinationRecord, PathKey, Sha256Hash, Store};
use kizz_trace::{
    AbsolutePath, Accesses, Cancellation, CapturedOutput, EchoSink, ExtendedAttributes, FirstReads,
    MachineState, OutputStream, RunRequest, RunResult, Termination, TraceError, Tracer,
};
use sha2::{Digest as _, Sha256};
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
    cache: TempDir,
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
            cache,
            store,
            fake: Arc::new(FakeFetcher::new()),
            clock: Arc::new(TestClock(AtomicU64::new(START))),
            tracer: FakeTracer,
            pool: WorkerPool::new()?,
        })
    }

    /// Replace the cache with a new, empty one, as on a new machine.
    fn fresh_cache(&mut self) -> TestResult {
        let cache = tempfile::tempdir()?;
        self.store = Store::open(cache.path())?;
        drop(std::mem::replace(&mut self.cache, cache));
        Ok(())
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
    let printed = Printed::default();
    let caller = BTreeMap::new();
    let load = TaskProgram::load_noting(
        task,
        &printed,
        false,
        Some(RemoteLoads {
            fetch: engine.fetch_cache(),
            caller: &caller,
        }),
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

/// The block that vendors `url` into `to` with the extra arguments `extra`.
fn vendoring(
    url: &str,
    to: &str,
    extra: &str,
) -> String {
    mirror(url, to, &format!(", vendor=True{extra}"))
}

/// The SHA-256 hash of `content`, as `.kizz.vendor` writes it.
fn sha(content: &str) -> String {
    Sha256Hash(Sha256::digest(content.as_bytes()).into()).to_string()
}

/// The line of `.kizz.vendor` for the file `path` with `content`.
fn line(
    path: &str,
    content: &str,
) -> String {
    format!("{}  {path}\n", sha(content))
}

/// The modification time of `relative` in the project.
fn modified(
    harness: &Harness,
    relative: &str,
) -> TestResult<SystemTime> {
    Ok(fs::metadata(harness.path(relative))?.modified()?)
}

/// D10.2 and D10.3: the first vendoring writes `.kizz.vendor` with one line per
/// file, sorted by path in byte order, and nothing else, which the real
/// `sha256sum --check` accepts; the cache holds no destination record; an
/// unchanged tree, and a moved `ref` that changes no selected file, leave the
/// file's bytes and modification time alone; a content change rewrites exactly
/// the affected line; a path with spaces round-trips.
#[test]
fn the_first_vendoring_writes_the_file() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a/x.md", "X"),
        FakeEntry::file("a-b.md", "AB"),
        FakeEntry::file("with space/y z.md", "YZ"),
        FakeEntry::file("notes.txt", "skipped"),
    ])?;
    let block = vendoring(TREE, "v/", ", match=[\"**/*.md\"]");
    let first = ran(&harness.engine(), &harness, &block)?;
    assert_eq!(first.lines, [
        "[\"a-b.md\", \"a/x.md\", \"with space/y z.md\"] True"
    ]);
    let expected = format!(
        "{}{}{}",
        line("a-b.md", "AB"),
        line("a/x.md", "X"),
        line("with space/y z.md", "YZ")
    );
    assert_eq!(harness.read("v/.kizz.vendor")?, expected);
    assert!(first.wrote(&harness.path("v/.kizz.vendor")));
    assert_eq!(harness.destination("v")?, None);
    let checked = Command::new("sha256sum")
        .args(["--check", "--quiet", ".kizz.vendor"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .current_dir(harness.path("v"))
        .output()?;
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );

    let inode = harness.inode("v/.kizz.vendor")?;
    let time = modified(&harness, "v/.kizz.vendor")?;
    harness.at(10);
    let second = ran(&harness.engine(), &harness, &block)?;
    assert_eq!(second.lines, [
        "[\"a-b.md\", \"a/x.md\", \"with space/y z.md\"] False"
    ]);
    assert!(second.changes.is_empty(), "{:?}", second.changes);
    assert_eq!(harness.read("v/.kizz.vendor")?, expected);
    assert_eq!(harness.inode("v/.kizz.vendor")?, inode);
    assert_eq!(modified(&harness, "v/.kizz.vendor")?, time);

    harness.fake.move_ref(TREE)?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a/x.md", "X"),
        FakeEntry::file("a-b.md", "AB"),
        FakeEntry::file("with space/y z.md", "YZ"),
        FakeEntry::file("notes.txt", "changed, and skipped"),
    ])?;
    harness.at(20);
    let moved = ran(&harness.engine(), &harness, &block)?;
    assert!(moved.changes.is_empty(), "{:?}", moved.changes);
    assert_eq!(harness.inode("v/.kizz.vendor")?, inode);
    assert_eq!(modified(&harness, "v/.kizz.vendor")?, time);

    harness.fake.set_tree(TREE, [
        FakeEntry::file("a/x.md", "X2"),
        FakeEntry::file("a-b.md", "AB"),
        FakeEntry::file("with space/y z.md", "YZ"),
    ])?;
    harness.at(30);
    ran(&harness.engine(), &harness, &block)?;
    assert_eq!(
        harness.read("v/.kizz.vendor")?,
        format!(
            "{}{}{}",
            line("a-b.md", "AB"),
            line("a/x.md", "X2"),
            line("with space/y z.md", "YZ")
        )
    );
    assert_eq!(harness.read("v/a/x.md")?, "X2");
    assert_eq!(harness.destination("v")?, None);
    Ok(())
}

/// D10.4: with a destination record of the directory in the cache, made without
/// `vendor`, the file wins, and the record is neither read nor written: the record
/// holds `b.md`, which the file does not list, so `b.md` is a file that no fetch
/// wrote and stops the mirror, and the record stays as it was.
#[test]
fn the_file_wins_over_the_cache() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
    ])?;
    ran(&harness.engine(), &harness, &mirror(TREE, "v/", ""))?;
    let record = harness.destination("v")?;
    assert_eq!(harness.recorded("v")?, ["a.md", "b.md"]);
    harness.write("v/.kizz.vendor", &line("a.md", "A"))?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    harness.at(10);
    let message = failure(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert!(
        message.contains("would delete files that no fetch wrote there: b.md;"),
        "{message}"
    );
    assert_eq!(harness.read("v/b.md")?, "B");
    assert_eq!(harness.destination("v")?, record);

    fs::remove_file(harness.path("v/b.md"))?;
    let after = ran(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert_eq!(after.lines, ["[\"a.md\"] False"]);
    assert_eq!(harness.read("v/.kizz.vendor")?, line("a.md", "A"));
    assert_eq!(harness.destination("v")?, record);
    Ok(())
}

/// D10.4: with no `.kizz.vendor` yet, the "no record" column applies: a file with
/// the upstream content is adopted, a foreign file stops the mirror and nothing
/// is written, the file included; once it is removed, the file is created. A
/// fresh cache with the committed tree then concludes that there is nothing to
/// do: no file is written, and the only content asked for is what the check
/// compares, of the selected files.
#[test]
fn no_file_yet_and_a_fresh_cache() -> TestResult {
    let mut harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("sub/b.md", "B"),
    ])?;
    harness.write("v/a.md", "A")?;
    harness.write("v/stray.txt", "mine")?;
    let adopted = harness.inode("v/a.md")?;
    let message = failure(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert!(message.contains("stray.txt"), "{message}");
    assert_eq!(harness.files("v")?, ["a.md", "stray.txt"]);

    fs::remove_file(harness.path("v/stray.txt"))?;
    harness.at(10);
    let first = ran(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert_eq!(first.lines, ["[\"a.md\", \"sub/b.md\"] True"]);
    assert_eq!(harness.inode("v/a.md")?, adopted);
    assert!(!first.changed(&harness.path("v/a.md")));
    assert_eq!(
        harness.read("v/.kizz.vendor")?,
        format!("{}{}", line("a.md", "A"), line("sub/b.md", "B"))
    );

    let before = [
        harness.inode("v/a.md")?,
        harness.inode("v/sub/b.md")?,
        harness.inode("v/.kizz.vendor")?,
    ];
    let time = modified(&harness, "v/.kizz.vendor")?;
    harness.fresh_cache()?;
    harness.operations()?;
    harness.at(20);
    let fresh = ran(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert_eq!(fresh.lines, ["[\"a.md\", \"sub/b.md\"] False"]);
    assert!(fresh.changes.is_empty(), "{:?}", fresh.changes);
    assert_eq!(
        [
            harness.inode("v/a.md")?,
            harness.inode("v/sub/b.md")?,
            harness.inode("v/.kizz.vendor")?,
        ],
        before
    );
    assert_eq!(modified(&harness, "v/.kizz.vendor")?, time);
    assert_eq!(harness.downloaded()?, ["a.md", "sub/b.md"]);
    assert_eq!(harness.destination("v")?, None);
    Ok(())
}

/// The mirror table with `.kizz.vendor` as the record: an unlisted file stops the
/// mirror; a listed file that left upstream is deleted, with the directory that
/// held it; a listed file missing locally is restored; a listed file edited
/// locally that changed upstream is overwritten with the warning; the file
/// follows.
#[test]
fn the_mirror_table_with_the_file_as_record() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("gone/b.md", "B"),
        FakeEntry::file("c.md", "C"),
        FakeEntry::file("d.md", "D"),
    ])?;
    ran(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    harness.write("v/x.txt", "mine")?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("c.md", "C2"),
        FakeEntry::file("d.md", "D"),
    ])?;
    harness.at(10);
    let message = failure(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    assert!(
        message.contains("would delete files that no fetch wrote there: x.txt;"),
        "{message}"
    );
    assert_eq!(harness.read("v/gone/b.md")?, "B");

    fs::remove_file(harness.path("v/x.txt"))?;
    fs::remove_file(harness.path("v/d.md"))?;
    harness.write("v/c.md", "edited")?;
    let engine = harness.engine();
    let after = ran(&engine, &harness, &vendoring(TREE, "v/", ""))?;
    assert_eq!(after.lines, ["[\"a.md\", \"c.md\", \"d.md\"] True"]);
    assert_eq!(harness.files("v")?, [
        ".kizz.vendor",
        "a.md",
        "c.md",
        "d.md"
    ]);
    assert!(!harness.path("v/gone").exists());
    assert_eq!(harness.read("v/c.md")?, "C2");
    assert_eq!(harness.read("v/d.md")?, "D");
    assert_eq!(engine.load_notices()?, [LoadNotice::Overwritten {
        site: "kizz.md:4".to_owned(),
        url: TREE.to_owned(),
        path: harness.path("v/c.md").display().to_string(),
    }]);
    assert_eq!(
        harness.read("v/.kizz.vendor")?,
        format!(
            "{}{}{}",
            line("a.md", "A"),
            line("c.md", "C2"),
            line("d.md", "D")
        )
    );
    Ok(())
}

/// D10.5: `.kizz.vendor` is never in `files`, never deleted and never matched by
/// `match=["**"]`; an upstream `.kizz.vendor` at the root fails, and one deeper in
/// the tree is an ordinary file; a mirror without `vendor` stops on the file with
/// a message that suggests `vendor=True`.
#[test]
fn the_vendor_file_is_not_a_mirrored_file() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("sub/.kizz.vendor", "deeper"),
    ])?;
    let all = vendoring(TREE, "v/", ", match=[\"**\"]");
    let first = ran(&harness.engine(), &harness, &all)?;
    assert_eq!(first.lines, ["[\"a.md\", \"sub/.kizz.vendor\"] True"]);
    harness.at(10);
    let again = ran(&harness.engine(), &harness, &all)?;
    assert_eq!(again.lines, ["[\"a.md\", \"sub/.kizz.vendor\"] False"]);
    assert_eq!(harness.read("v/sub/.kizz.vendor")?, "deeper");
    let listed = format!(
        "{}{}",
        line("a.md", "A"),
        line("sub/.kizz.vendor", "deeper")
    );
    assert_eq!(harness.read("v/.kizz.vendor")?, listed);

    harness.at(20);
    let message = failure(&harness.engine(), &harness, &mirror(TREE, "v/", ""))?;
    assert!(
        message.contains("no fetch wrote there: .kizz.vendor;"),
        "{message}"
    );
    assert!(message.contains("`vendor=True`"), "{message}");
    assert_eq!(harness.read("v/.kizz.vendor")?, listed);

    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file(".kizz.vendor", "upstream"),
    ])?;
    harness.at(30);
    let message = failure(&harness.engine(), &harness, &all)?;
    assert!(
        message.contains("has a file named `.kizz.vendor` at its root"),
        "{message}"
    );
    assert_eq!(harness.read("v/.kizz.vendor")?, listed);
    Ok(())
}

/// D10.5: a malformed `.kizz.vendor` fails the mirror and names the line: a short
/// hash, an uppercase digit, one space, a rejected path, a path given twice, lines
/// out of order, and a last line without a newline; nothing is written.
#[test]
fn a_malformed_file_names_the_line() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_tree(TREE, [FakeEntry::file("a.md", "A")])?;
    let good = line("a.md", "A");
    let hash = sha("B");
    let short = hash.get(1..).unwrap_or_default();
    let upper = hash.to_uppercase();
    for (text, problem) in [
        (format!("{good}{short}  b.md\n"), "is not a hash"),
        (format!("{good}{upper}  b.md\n"), "is not a hash"),
        (format!("{good}{hash} b.md\n"), "two spaces"),
        (format!("{good}{hash}  ../b.md\n"), "is rejected"),
        (format!("{good}{good}"), "is given twice"),
        (format!("{hash}  b.md\n{good}"), "sorted by path"),
        (format!("{good}{hash}  b.md"), "newline"),
    ] {
        harness.write("v/.kizz.vendor", &text)?;
        let message = failure(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
        assert!(message.contains("is malformed: line 2: "), "{message}");
        assert!(message.contains(problem), "{message}");
        assert_eq!(harness.files("v")?, [".kizz.vendor"]);
        assert_eq!(harness.read("v/.kizz.vendor")?, text);
    }
    Ok(())
}

/// `vendor` is for trees: `vendor=True` on a single-file source fails before any
/// request.
#[test]
fn vendor_on_a_single_file_fails() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/f.txt", "F")?;
    let message = failure(
        &harness.engine(),
        &harness,
        "fetch(\"https://h/f.txt\", \"f.txt\", vendor=True)\n",
    )?;
    assert!(message.contains("`vendor` is for trees only"), "{message}");
    assert_eq!(harness.operations()?, []);
    assert!(!harness.path("f.txt").exists());
    Ok(())
}

/// D11.3 with `vendor=True`, with the engine's offline switch: a tree that matches
/// `.kizz.vendor` gives no warning and nothing is written; a changed and a missing
/// file give one warning each, naming exactly those two, and nothing is written;
/// the fetcher is never called.
#[test]
fn offline_verifies_against_the_file() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("b.md", "B"),
        FakeEntry::file("c.md", "C"),
    ])?;
    ran(&harness.engine(), &harness, &vendoring(TREE, "v/", ""))?;
    harness.operations()?;
    let before = [harness.inode("v/a.md")?, harness.inode("v/.kizz.vendor")?];

    let offline = harness.engine().with_offline(true);
    let matching = ran(&offline, &harness, &vendoring(TREE, "v/", ""))?;
    assert_eq!(matching.lines, ["[\"a.md\", \"b.md\", \"c.md\"] False"]);
    assert_eq!(offline.load_notices()?, []);
    assert!(matching.changes.is_empty(), "{:?}", matching.changes);
    assert_eq!(
        [harness.inode("v/a.md")?, harness.inode("v/.kizz.vendor")?],
        before
    );

    harness.write("v/a.md", "edited")?;
    fs::remove_file(harness.path("v/b.md"))?;
    let offline = harness.engine().with_offline(true);
    let mismatched = ran(&offline, &harness, &vendoring(TREE, "v/", ""))?;
    assert!(mismatched.changes.is_empty(), "{:?}", mismatched.changes);
    let named: Vec<String> = offline
        .load_notices()?
        .into_iter()
        .map(|notice| {
            match notice {
                LoadNotice::VendorMismatch { path, .. } => path,
                other => other.to_string(),
            }
        })
        .collect();
    assert_eq!(named, [
        harness.path("v/a.md").display().to_string(),
        harness.path("v/b.md").display().to_string(),
    ]);
    assert_eq!(harness.read("v/a.md")?, "edited");
    assert!(!harness.path("v/b.md").exists());
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// Decision 18: kizz's own temporary files that another process left, in a
/// mirror's tree and beside a single-file destination, are removed before the
/// check for files that no fetch wrote, with no failure and no warning; those of
/// the running process are left alone; a name that only resembles the pattern is
/// a file that no fetch wrote, which stops the mirror and stays.
#[test]
fn temporary_files_of_kizz_are_removed() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_tree(TREE, [
        FakeEntry::file("a.md", "A"),
        FakeEntry::file("sub/b.md", "B"),
    ])?;
    harness.fake.set_file("https://h/f.txt", "F")?;
    let block = format!(
        "{}fetch(\"https://h/f.txt\", \"f.txt\")\n",
        mirror(TREE, "out/", "")
    );
    ran(&harness.engine(), &harness, &block)?;
    let ours = std::process::id();
    let other = ours.wrapping_add(1);
    let left = [
        format!("out/.a.md.kizz-fetch.{other}.3"),
        format!("out/sub/.b.md.kizz-fetch.{other}.0"),
        format!("out/sub/.gone.md.kizz-fetch.{other}.12"),
        format!(".f.txt.kizz-fetch.{other}.1"),
    ];
    for path in &left {
        harness.write(path, "partial")?;
    }
    let kept = [
        format!("out/.a.md.kizz-fetch.{ours}.999999"),
        format!(".f.txt.kizz-fetch.{ours}.999998"),
    ];
    for path in &kept {
        harness.write(path, "in flight")?;
    }
    harness.at(10);
    let engine = harness.engine();
    let after = ran(&engine, &harness, &block)?;
    assert_eq!(after.lines, ["[\"a.md\", \"sub/b.md\"] False"]);
    assert_eq!(engine.load_notices()?, []);
    for path in &left {
        assert!(!harness.path(path).exists(), "{path}");
    }
    for path in &kept {
        assert!(harness.path(path).exists(), "{path}");
        fs::remove_file(harness.path(path))?;
    }

    let resembling = [
        format!("out/.a.md.kizz-fetch.x{other}.3"),
        format!("out/.a.md.kizz-fetch.{other}"),
    ];
    for path in &resembling {
        harness.write(path, "mine")?;
    }
    harness.at(20);
    let message = failure(&harness.engine(), &harness, &block)?;
    for path in &resembling {
        let name = path.strip_prefix("out/").unwrap_or_default();
        assert!(message.contains(name), "{name}: {message}");
        assert!(harness.path(path).exists(), "{path}");
    }
    Ok(())
}
