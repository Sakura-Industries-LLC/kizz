// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! `fetch()` for single files, with the fake fetcher of `kizz-fetch` and a store
//! in a temporary cache.
//!
//! Each test writes its project into a temporary directory and opens a store in
//! another, and builds engines, one per build, whose registry serves every scheme
//! with one fetcher and whose wall clock the test sets. The fake's call log is the
//! proof that a source was or was not checked. No test opens a socket, and no test
//! runs a command: the builds use a fake tracer that runs nothing and reports a
//! read of each argument written `read:<path>`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, borrow cells and lock"
)]

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    Engine, LoadNotice, NoEvents, PrintSink, ProgramLoad, RemoteLoads, TaskIdentity, TaskInfo,
    TaskProgram, WallClock, WorkerPool, build, parse_tasks,
};
use kizz_fetch::{
    FetchError, FetchProblem, Fetcher, FileInfo, Request, Resolution, Resolved, Scheme, Source,
    Validator,
    fake::{FakeFetcher, Operation},
};
use kizz_store::{SourceKey, SourceRecord, Store, Verdict};
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, Cancellation, CapturedOutput, EchoSink, ExtendedAttributes,
    FirstReads, MachineState, OutputStream, ProcessTree, RunRequest, RunResult, Termination,
    TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The time of the first build of each test, in seconds since the Unix epoch.
const START: u64 = 1_800_000_000;

/// A tracer that runs nothing, reports that the step's program ran and exited
/// with status 0 and read each file named by an argument `read:<path>`, relative
/// to the step's directory, and counts its runs.
#[derive(Default)]
struct FakeTracer {
    /// The number of runs so far.
    runs: AtomicU64,
}

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let mut accesses = Accesses::new();
        let mut first_reads = FirstReads::new();
        first_reads.note_at(&request.program, &accesses);
        accesses.record(request.program.clone(), AccessKind::Exec);
        for arg in &request.args {
            if let Some(path) = arg.to_str().and_then(|arg| arg.strip_prefix("read:")) {
                let path = request.cwd.join(path);
                first_reads.note_at(&path, &accesses);
                accesses.record(path, AccessKind::Read);
            }
        }
        let termination = Termination::Exited(0);
        Ok(RunResult {
            termination,
            output: CapturedOutput::empty(request.capture),
            tree: request
                .tree
                .then(|| ProcessTree::of_request(request, &accesses, Some(termination))),
            accesses,
            incomplete: None,
            first_reads,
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

/// A fetcher that serves the fake's content and keeps the headers of every
/// request it receives.
struct HeaderSpy {
    /// The fake that serves the content.
    fake: Arc<FakeFetcher>,
    /// The headers of each request, in order.
    seen: Mutex<Vec<Vec<(String, String)>>>,
}

impl Fetcher for HeaderSpy {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.headers().to_vec());
        self.fake.resolve(source, previous, request)
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.headers().to_vec());
        self.fake.get(source, at, request, sink)
    }
}

/// A fetcher that serves the fake's content and gives no revision, as a server
/// that sends no `ETag` does.
struct NoRevision(Arc<FakeFetcher>);

impl Fetcher for NoRevision {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        let strip = |resolved: Resolved| {
            Resolved {
                revision: None,
                ..resolved
            }
        };
        Ok(match self.0.resolve(source, previous, request)? {
            Resolution::Changed(resolved) => Resolution::Changed(strip(resolved)),
            Resolution::Unchanged(resolved) => Resolution::Unchanged(resolved.map(strip)),
        })
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        self.0.get(source, at, request, sink)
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
    /// A new harness, whose clock reads [`START`], with an executable `bin/tool`
    /// in the project, which the fake tracer never runs.
    fn new() -> TestResult<Self> {
        let cache = tempfile::tempdir()?;
        let store = Store::open(cache.path())?;
        let harness = Self {
            project: tempfile::tempdir()?,
            _cache: cache,
            store,
            fake: Arc::new(FakeFetcher::new()),
            clock: Arc::new(TestClock(AtomicU64::new(START))),
            tracer: FakeTracer::default(),
            pool: WorkerPool::new()?,
        };
        harness.write("bin/tool", "#!/bin/sh\n")?;
        fs::set_permissions(harness.path("bin/tool"), fs::Permissions::from_mode(0o755))?;
        Ok(harness)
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

    /// Set the clock to `seconds` after [`START`].
    fn at(
        &self,
        seconds: u64,
    ) {
        self.clock
            .0
            .store(START.saturating_add(seconds), Ordering::SeqCst);
    }

    /// An engine for a new build whose registry serves every scheme with `fetcher`.
    fn engine_with(
        &self,
        fetcher: &Arc<dyn Fetcher>,
    ) -> Engine<'_> {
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
                .map(|scheme| (scheme, Arc::clone(fetcher))),
        ))
        .with_wall_clock(clock)
    }

    /// An engine for a new build whose registry serves every scheme with the fake.
    fn engine(&self) -> Engine<'_> {
        let fake: Arc<dyn Fetcher> = self.fake.clone();
        self.engine_with(&fake)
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

    /// The source record that the store holds for the canonical URL `url`.
    fn record(
        &self,
        url: &str,
    ) -> TestResult<Option<SourceRecord>> {
        Ok(self
            .store
            .read()?
            .get::<SourceRecord>(&SourceKey(url.to_owned()))?)
    }
}

/// What a task program did: the lines it printed, without their prefix, the files
/// it changed, and its file accesses, the load's included.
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
}

/// Load the program of `task` in the build of `engine` with an empty caller
/// environment.
fn load_in(
    engine: &Engine<'_>,
    task: TaskInfo,
    printed: &Printed,
    caller: &BTreeMap<String, String>,
    owned: Option<AbsolutePath>,
) -> ProgramLoad {
    TaskProgram::load_owning(
        task,
        printed,
        false,
        Some(RemoteLoads {
            fetch: engine.fetch_cache(),
            caller,
        }),
        owned,
    )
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
    let load = load_in(engine, task, &printed, &caller, owned);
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

/// The block's run in a new build of `harness`, which must succeed.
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

/// A block that fetches `url` to `to` with the extra arguments `extra` and prints
/// the result's `changed`, `checked` and `stale`.
fn facts_block(
    url: &str,
    to: &str,
    extra: &str,
) -> String {
    format!("r = fetch(\"{url}\", \"{to}\"{extra})\nprint(r.changed, r.checked, r.stale)\n")
}

/// D8.1: `fetch()` works in a task and at the top level of a module, local or
/// remote, where the file it writes belongs to the task that loads the module;
/// outside a build, with no fetch cache, it fails and says so.
#[test]
fn fetch_works_in_a_task_and_while_a_module_loads() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/data.txt", "data\n")?;
    harness.fake.set_file(
        "https://h/lib.star",
        "fetch(\"https://h/data.txt\", \"remote-module.txt\")\nx = 1\n",
    )?;
    harness.write(
        "local.star",
        "fetch(\"https://h/data.txt\", \"local-module.txt\")\ny = 2\n",
    )?;
    let engine = harness.engine();
    let ran = ran(
        &engine,
        &harness,
        "load(\"https://h/lib.star\", \"x\")\nload(\"local.star\", \"y\")\nfetch(\"https://h/data.txt\", \
         \"task.txt\")\n",
    )?;
    for name in ["remote-module.txt", "local-module.txt", "task.txt"] {
        assert_eq!(harness.read(name)?, "data\n");
        assert!(
            ran.changes
                .contains(&AbsolutePath::new(harness.path(name))?),
            "{name}"
        );
    }

    let message = match TaskProgram::load(
        harness.task("load(\"local.star\", \"y\")\n")?,
        &Printed::default(),
    )
    .program
    {
        Ok(_) => return Err("the load succeeded outside a build".into()),
        Err(failure) => failure.to_string(),
    };
    assert!(
        message.contains("fetch(): `https://h/data.txt` cannot be fetched here: files are fetched only in a build"),
        "{message}"
    );
    Ok(())
}

/// D8.2: `to` is relative to the task directory or absolute; a `to` that ends in
/// `/` keeps the last segment of the URL's path, percent-decoded, of the path in
/// the repository for `git+` and `github`, and of the key for `s3`; `to="x"`
/// renames; a URL without a usable last segment asks for a file name and works
/// with a `to` that names the file; a `to` that names an existing directory
/// without `/` fails; a `to` that ends in `/` whose file path is a directory names
/// it as in the way; and a destination that is a symbolic link is written through
/// it, while a link whose target cannot be written fails.
#[test]
fn to_names_the_destination() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    for (url, expected) in [
        ("https://h/a/b%20c.txt", "b c.txt"),
        ("git+https://h/r.git//docs/guide.md?ref=main", "guide.md"),
        ("github://o/r//src/main.rs?ref=main", "main.rs"),
        ("s3://bucket/keys/k.bin", "k.bin"),
    ] {
        harness.fake.set_file(url, "x")?;
        ran(&engine, &harness, &format!("fetch(\"{url}\", \"into/\")\n"))?;
        assert_eq!(harness.read(&format!("into/{expected}"))?, "x", "{url}");
    }
    harness.fake.set_file("https://h/a.txt", "a")?;
    ran(
        &engine,
        &harness,
        "fetch(\"https://h/a.txt\", \"renamed.txt\")\n",
    )?;
    assert_eq!(harness.read("renamed.txt")?, "a");
    let outside = tempfile::tempdir()?;
    let absolute = outside.path().join("abs.txt");
    ran(
        &engine,
        &harness,
        &format!("fetch(\"https://h/a.txt\", \"{}\")\n", absolute.display()),
    )?;
    assert_eq!(fs::read_to_string(&absolute)?, "a");

    for (url, name) in [
        ("https://h/", "x0"),
        ("https://h", "x1"),
        ("https://host/download/latest/", "x2"),
    ] {
        harness.fake.set_file(url, "latest")?;
        let message = failure(&engine, &harness, &format!("fetch(\"{url}\", \"dir/\")\n"))?;
        assert!(
            message.contains("give `to` a file name"),
            "{url}: {message}"
        );
        ran(
            &engine,
            &harness,
            &format!("fetch(\"{url}\", \"{name}\")\n"),
        )?;
        assert_eq!(harness.read(name)?, "latest");
    }
    fs::create_dir(harness.path("existing"))?;
    let message = failure(
        &engine,
        &harness,
        "fetch(\"https://h/a.txt\", \"existing\")\n",
    )?;
    assert!(
        message.contains("which is a directory; end `to` with `/`"),
        "{message}"
    );
    // A `to` that ends in `/` whose file path is an existing directory names that
    // directory as in the way, without asking for the `/` it already has.
    fs::create_dir_all(harness.path("slot/a.txt"))?;
    let message = failure(&engine, &harness, "fetch(\"https://h/a.txt\", \"slot/\")\n")?;
    assert!(
        message.contains(&format!(
            "{} is a directory, and it is in the way of the file that `to` names",
            harness.path("slot/a.txt").display()
        )),
        "{message}"
    );
    assert!(!message.contains("end `to` with `/`"), "{message}");

    // A destination that is a symbolic link is written through it, as `fs.write`
    // writes; a dangling link whose target's directory is missing fails.
    harness.write("real/target.txt", "old")?;
    std::os::unix::fs::symlink("real/target.txt", harness.path("link.txt"))?;
    std::os::unix::fs::symlink("gone/target.txt", harness.path("broken.txt"))?;
    harness.fake.set_file("https://h/l.txt", "through")?;
    ran(
        &engine,
        &harness,
        "fetch(\"https://h/l.txt\", \"link.txt\")\n",
    )?;
    assert!(
        fs::symlink_metadata(harness.path("link.txt"))?
            .file_type()
            .is_symlink()
    );
    assert_eq!(harness.read("real/target.txt")?, "through");
    assert_eq!(fs::read_dir(harness.path("real"))?.count(), 1);
    let message = failure(
        &engine,
        &harness,
        "fetch(\"https://h/l.txt\", \"broken.txt\")\n",
    )?;
    assert!(message.contains("cannot write"), "{message}");
    assert!(!harness.path("gone").exists());
    Ok(())
}

/// D8.3: the first fetch writes the file, creates its parents, records writes and
/// changes it; a new build with unchanged upstream checks and writes nothing, so
/// the modification time stays; and a destination deleted or edited locally is
/// restored from the store with no fetcher call when no check is due: already
/// checked in the build, or within `ttl`. A file larger than the copy buffer
/// arrives whole.
#[test]
fn the_destination_is_written_only_when_it_differs() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/data.txt", "one\n")?;
    let block = "fetch(\"https://h/data.txt\", \"deep/dir/data.txt\", ttl=60)\n";
    let first = ran(&harness.engine(), &harness, block)?;
    let path = harness.path("deep/dir/data.txt");
    assert_eq!(harness.read("deep/dir/data.txt")?, "one\n");
    assert!(first.wrote(&path) && first.wrote(&harness.path("deep")));
    assert_eq!(first.changes, [AbsolutePath::new(&path)?]);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    let written = fs::metadata(&path)?.modified()?;

    harness.at(100);
    let engine = harness.engine();
    let second = ran(&engine, &harness, block)?;
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    assert!(second.changes.is_empty() && second.wrote(&path));
    assert_eq!(fs::metadata(&path)?.modified()?, written);

    fs::remove_file(&path)?;
    let restored = ran(&engine, &harness, block)?;
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.read("deep/dir/data.txt")?, "one\n");
    assert_eq!(restored.changes, [AbsolutePath::new(&path)?]);

    harness.at(130);
    fs::write(&path, "edited")?;
    ran(&harness.engine(), &harness, block)?;
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.read("deep/dir/data.txt")?, "one\n");

    let large: String = "0123456789abcdef"
        .chars()
        .cycle()
        .take(kizz_core::COPY_BUFFER.saturating_mul(3).saturating_add(5))
        .collect();
    harness
        .fake
        .set_file("https://h/large.bin", large.as_str())?;
    ran(
        &harness.engine(),
        &harness,
        "fetch(\"https://h/large.bin\", \"large.bin\")\n",
    )?;
    assert_eq!(harness.read("large.bin")?, large);
    Ok(())
}

/// D8.4: a matching `sha256` succeeds and the source is never checked again, also
/// in a later build with `ttl=0`; a mismatch fails, names both hashes and leaves
/// the destination as it was; and a malformed `sha256` fails before any request.
#[test]
fn sha256_pins_the_content() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/pinned.txt", "abc")?;
    let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let block = format!("fetch(\"https://h/pinned.txt\", \"pinned.txt\", sha256=\"{good}\")\n");
    ran(&harness.engine(), &harness, &block)?;
    assert_eq!(harness.read("pinned.txt")?, "abc");
    harness.operations()?;
    harness.fake.set_file("https://h/pinned.txt", "changed")?;
    ran(&harness.engine(), &harness, &block)?;
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.read("pinned.txt")?, "abc");

    // An immutable source is restored from the store with no call, in a later
    // build with `ttl=0` and changed upstream, after a deletion and after an edit.
    let facts = facts_block(
        "https://h/pinned.txt",
        "pinned.txt",
        &format!(", ttl=0, sha256=\"{good}\""),
    );
    fs::remove_file(harness.path("pinned.txt"))?;
    let restored = ran(&harness.engine(), &harness, &facts)?;
    assert_eq!(restored.lines, ["True False False"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.read("pinned.txt")?, "abc");
    harness.write("pinned.txt", "edited")?;
    let restored = ran(&harness.engine(), &harness, &facts)?;
    assert_eq!(restored.lines, ["True False False"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.read("pinned.txt")?, "abc");

    harness.fake.set_file("https://h/other.txt", "not abc")?;
    harness.write("other.txt", "before")?;
    let message = failure(
        &harness.engine(),
        &harness,
        &format!(
            "fetch(\"https://h/other.txt\", \"other.txt\", sha256=\"{}\")\n",
            good.to_uppercase()
        ),
    )?;
    assert!(
        message.contains(&format!("but `sha256` asks for {good}")),
        "{message}"
    );
    assert!(
        message.contains("the content has the SHA-256 hash "),
        "{message}"
    );
    assert_eq!(harness.read("other.txt")?, "before");
    assert_eq!(harness.record("https://h/other.txt")?, None);
    harness.operations()?;

    let not_hex = good.replace('a', "g");
    for bad in ["abc", not_hex.as_str()] {
        let message = failure(
            &harness.engine(),
            &harness,
            &format!("fetch(\"https://h/other.txt\", \"o.txt\", sha256=\"{bad}\")\n"),
        )?;
        assert!(
            message.contains(&format!(
                "fetch(): `sha256` accepts 64 hexadecimal digits, not \"{bad}\""
            )),
            "{message}"
        );
    }
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D8.5: headers reach the fetcher, change neither the canonical URL nor the
/// source record, and appear in no record, error, result or printed line; on
/// another scheme they fail with a message that says so, and a value that is not
/// a dict of strings fails without showing a value.
#[test]
fn headers_reach_the_fetcher_and_nothing_else() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/secret.txt", "body")?;
    let spy = Arc::new(HeaderSpy {
        fake: Arc::clone(&harness.fake),
        seen: Mutex::new(Vec::new()),
    });
    let fetcher: Arc<dyn Fetcher> = spy.clone();
    // The value is built at run time, so no error's source excerpt holds it.
    let block = "t = \"Bearer hidden\" + \"-token\"\nr = fetch(\"https://h/secret.txt\", \"secret.txt\", \
                 headers={\"Authorization\": t})\nprint(r)\n";
    let shown = ran(&harness.engine_with(&fetcher), &harness, block)?;
    let sent = vec![("Authorization".to_owned(), "Bearer hidden-token".to_owned())];
    assert_eq!(*spy.seen.lock().unwrap(), [sent.clone(), sent]);
    let record = harness.record("https://h/secret.txt")?.ok_or("no record")?;
    assert!(
        !format!("{record:?}").contains("hidden-token"),
        "{record:?}"
    );
    assert!(
        !shown.lines.concat().contains("hidden-token"),
        "{:?}",
        shown.lines
    );
    let plain = harness.engine();
    ran(
        &plain,
        &harness,
        "fetch(\"https://h/secret.txt\", \"plain.txt\")\n",
    )?;
    assert_eq!(harness.record("https://h/secret.txt")?, Some(record));

    harness
        .fake
        .fail("https://h/secret.txt", FetchProblem::NotFound)?;
    let message = failure(&harness.engine_with(&fetcher), &harness, block)?;
    assert!(!message.contains("hidden-token"), "{message}");

    let message = failure(
        &harness.engine(),
        &harness,
        "fetch(\"git+https://h/r.git//a?ref=main\", \"a\", headers={\"X\": \"y\"})\n",
    )?;
    assert!(
        message.contains(
            "`headers` is for `https` and `http` URLs only, and \
             `git+https://h/r.git//a?ref=main` is a `git+https` URL"
        ),
        "{message}"
    );
    for headers in ["[\"hidden\" + \"-token\"]", "{\"X\": 424241 + 1}"] {
        let message = failure(
            &harness.engine(),
            &harness,
            &format!("h = {headers}\nfetch(\"https://h/x\", \"x\", headers=h)\n"),
        )?;
        assert!(
            message.contains("`headers` accepts a dict of strings"),
            "{message}"
        );
        assert!(
            !message.contains("hidden-token") && !message.contains("424242"),
            "{message}"
        );
    }
    Ok(())
}

/// D8.6: the attributes in each case: first fetch, unchanged in a new build,
/// reused within one build, fresh by `ttl`, restored after a deletion, reused after
/// a failure under `"warn"` and `"reuse"`; `files`, `revision` for `https` and git
/// and without one; an unknown attribute; and the printed form.
#[test]
fn the_result_says_what_happened() -> TestResult {
    let harness = Harness::new()?;
    let tag = harness.fake.set_file("https://h/f.txt", "f")?;
    let block = facts_block("https://h/f.txt", "f.txt", ", ttl=60");
    let engine = harness.engine();
    assert_eq!(ran(&engine, &harness, &block)?.lines, ["True True False"]);
    assert_eq!(ran(&engine, &harness, &block)?.lines, ["False True False"]);
    harness.at(30);
    assert_eq!(ran(&harness.engine(), &harness, &block)?.lines, [
        "False False False"
    ]);
    fs::remove_file(harness.path("f.txt"))?;
    assert_eq!(ran(&harness.engine(), &harness, &block)?.lines, [
        "True False False"
    ]);
    harness.at(100);
    assert_eq!(ran(&harness.engine(), &harness, &block)?.lines, [
        "False True False"
    ]);

    harness
        .fake
        .fail("https://h/f.txt", FetchProblem::ServerError(503))?;
    harness.at(200);
    let engine = harness.engine();
    let warn = facts_block("https://h/f.txt", "f.txt", ", on_failure=\"warn\"");
    assert_eq!(ran(&engine, &harness, &warn)?.lines, ["False False True"]);
    assert_eq!(engine.fetch_warnings()?.len(), 1);
    let engine = harness.engine();
    let reuse = facts_block("https://h/f.txt", "f.txt", ", on_failure=\"reuse\"");
    assert_eq!(ran(&engine, &harness, &reuse)?.lines, ["False False True"]);
    assert_eq!(engine.fetch_warnings()?, []);
    harness.fake.clear_failures("https://h/f.txt")?;

    let shown = ran(
        &harness.engine(),
        &harness,
        "r = fetch(\"https://h/f.txt\", \"f.txt\")\nprint(r.files, r.revision, r.path)\nprint(r)\n",
    )?;
    let path = harness.path("f.txt").display().to_string();
    assert_eq!(shown.lines, [
        format!("[\"f.txt\"] {} {path}", tag.as_str()),
        format!(
            "fetch_result(path={path:?}, files=[\"f.txt\"], changed=False, revision={:?}, checked=True, stale=False)",
            tag.as_str()
        ),
    ]);
    let commit = harness
        .fake
        .set_file("git+https://h/r.git//g.txt?ref=main", "g")?;
    let shown = ran(
        &harness.engine(),
        &harness,
        "print(fetch(\"git+https://h/r.git//g.txt?ref=main\", \"g.txt\").revision)\n",
    )?;
    assert_eq!(shown.lines, [commit.as_str()]);
    harness.fake.set_file("https://h/untagged.txt", "u")?;
    let none: Arc<dyn Fetcher> = Arc::new(NoRevision(Arc::clone(&harness.fake)));
    let shown = ran(
        &harness.engine_with(&none),
        &harness,
        "print(fetch(\"https://h/untagged.txt\", \"n.txt\").revision)\n",
    )?;
    assert_eq!(shown.lines, ["None"]);
    let message = failure(
        &harness.engine(),
        &harness,
        "fetch(\"https://h/f.txt\", \"f.txt\").size\n",
    )?;
    assert!(message.contains("has no attribute `size`"), "{message}");
    Ok(())
}

/// D8.6 and D11.3, single file, with the engine's offline switch: a stored source
/// is written with no fetcher call; with no store entry, an existing destination is
/// used as it is, with a notice that it cannot be verified, `stale` true, and
/// nothing recorded; a missing destination fails.
#[test]
fn offline_uses_the_store_or_an_unverified_destination() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/s.txt", "stored")?;
    ran(
        &harness.engine(),
        &harness,
        "fetch(\"https://h/s.txt\", \"s.txt\")\n",
    )?;
    harness.operations()?;
    fs::remove_file(harness.path("s.txt"))?;
    let offline = harness.engine().with_offline(true);
    let shown = ran(
        &offline,
        &harness,
        &facts_block("https://h/s.txt", "s.txt", ""),
    )?;
    assert_eq!(shown.lines, ["True False True"]);
    assert_eq!(harness.read("s.txt")?, "stored");

    harness.write("u.txt", "mine")?;
    let shown = ran(
        &offline,
        &harness,
        &facts_block("https://h/u.txt", "u.txt", ""),
    )?;
    assert_eq!(shown.lines, ["False False True"]);
    assert_eq!(harness.read("u.txt")?, "mine");
    assert_eq!(harness.record("https://h/u.txt")?, None);
    assert_eq!(offline.load_notices()?, [LoadNotice::Unverified {
        site: "kizz.md:4".to_owned(),
        url: "https://h/u.txt".to_owned(),
        path: harness.path("u.txt").display().to_string(),
    }]);
    let message = failure(
        &offline,
        &harness,
        "fetch(\"https://h/m.txt\", \"m.txt\")\n",
    )?;
    assert!(
        message.contains(
            "the build is offline, and `https://h/m.txt` was never fetched on this machine"
        ),
        "{message}"
    );
    assert_eq!(harness.operations()?, []);

    // With `sha256`, the existing destination is verifiable: a match is used with
    // no notice and is not stale, and another hash fails naming both.
    let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    harness.write("p.txt", "abc")?;
    let shown = ran(
        &offline,
        &harness,
        &facts_block("https://h/p.txt", "p.txt", &format!(", sha256=\"{good}\"")),
    )?;
    assert_eq!(shown.lines, ["False False False"]);
    assert_eq!(harness.read("p.txt")?, "abc");
    assert_eq!(harness.record("https://h/p.txt")?, None);
    assert_eq!(offline.load_notices()?.len(), 1);
    harness.write("q.txt", "not abc")?;
    let message = failure(
        &offline,
        &harness,
        &format!("fetch(\"https://h/q.txt\", \"q.txt\", sha256=\"{good}\")\n"),
    )?;
    assert!(
        message.contains(&format!(
            "{} has the SHA-256 hash \
             40626e500d8be194d839c9adf6790e9fac6c535e1a0ca6801229b9a5ae522c36, but `sha256` asks \
             for {good}",
            harness.path("q.txt").display()
        )),
        "{message}"
    );
    assert_eq!(harness.read("q.txt")?, "not abc");
    assert_eq!(harness.record("https://h/q.txt")?, None);
    let message = failure(
        &offline,
        &harness,
        &format!("fetch(\"https://h/r.txt\", \"r.txt\", sha256=\"{good}\")\n"),
    )?;
    assert!(
        message.contains("`https://h/r.txt` was never fetched on this machine"),
        "{message}"
    );
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D7.12, argument validation, trees, and P11: a fragment fails and names `ttl` and
/// `on_failure`; a negative or non-integer `ttl` and an unknown `on_failure` fail
/// with the parameter, the value and what is accepted; `match` on a file and an
/// empty `match` on a tree fail; two calls that write one file from different
/// sources fail the second, naming both sources and both calls, while one source
/// twice is fine; and nothing reaches the fetcher.
#[test]
fn bad_calls_fail_before_any_request() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    let cases = [
        (
            "fetch(\"https://h/a#ttl=5\", \"a\")",
            "has a fragment after `#`, which only a `load` URL takes; give `fetch()` its options as the keyword arguments `ttl` and `on_failure`",
        ),
        (
            "fetch(\"https://h/a\", \"a\", ttl=-1)",
            "fetch(): `ttl` accepts an integer of 0 or more seconds, not -1",
        ),
        (
            "fetch(\"https://h/a\", \"a\", ttl=\"5\")",
            "fetch(): `ttl` accepts an integer of 0 or more seconds, not \"5\"",
        ),
        (
            "fetch(\"https://h/a\", \"a\", on_failure=\"maybe\")",
            "fetch(): `on_failure` accepts \"fail\", \"warn\" or \"reuse\", not \"maybe\"",
        ),
        (
            "fetch(\"https://h/a\", \"a\", ttl=18446744073709551616)",
            "fetch(): `ttl` accepts an integer of 0 or more seconds, not 18446744073709551616",
        ),
        (
            "fetch(\"https://h/a\", \"a\", ttl=1.5)",
            "fetch(): `ttl` accepts an integer of 0 or more seconds, not 1.5",
        ),
        (
            "fetch(\"git+https://h/r.git//docs/?ref=main\", \"d/\", match=[])",
            "fetch(): `match` is an empty list",
        ),
        (
            "fetch(\"https://h/a\", \"a\", match=[\"*.md\"])",
            "fetch(): `match` is for trees only, and `https://h/a` names one file",
        ),
    ];
    for (block, expected) in cases {
        let message = failure(&engine, &harness, &format!("{block}\n"))?;
        assert!(message.contains(expected), "{block}: {message}");
    }
    assert_eq!(harness.operations()?, []);

    // `ttl` takes every integer that fits in 64 bits, as a `load` fragment's does.
    harness.fake.set_file("https://h/long.txt", "long")?;
    ran(
        &engine,
        &harness,
        "fetch(\"https://h/long.txt\", \"long.txt\", ttl=3000000000)\nfetch(\"https://h/long.txt\", \
         \"long.txt\", ttl=18446744073709551615)\n",
    )?;
    assert_eq!(harness.read("long.txt")?, "long");
    harness.operations()?;

    harness.fake.set_file("https://h/one.txt", "1")?;
    harness.fake.set_file("https://h/two.txt", "2")?;
    ran(
        &engine,
        &harness,
        "fetch(\"https://h/one.txt\", \"same.txt\")\nfetch(\"https://h/one.txt\", \"same.txt\")\n",
    )?;
    let message = failure(
        &engine,
        &harness,
        "x = 1\nfetch(\"https://h/two.txt\", \"same.txt\")\n",
    )?;
    assert!(
        message.contains(&format!(
            "{} is the destination of two `fetch()` calls of this build with different sources: \
             `https://h/one.txt` at kizz.md:4, and `https://h/two.txt` at kizz.md:5",
            harness.path("same.txt").display()
        )),
        "{message}"
    );
    assert_eq!(harness.read("same.txt")?, "1");
    // The claims compare paths with `.` and `..` collapsed: `sub/../same.txt` is
    // `same.txt`, also when `sub` does not exist.
    let message = failure(
        &engine,
        &harness,
        "x = 1\nfetch(\"https://h/two.txt\", \"./sub/../same.txt\")\n",
    )?;
    assert!(
        message.contains(&format!(
            "{} is the destination of two `fetch()` calls of this build with different sources",
            harness.path("same.txt").display()
        )),
        "{message}"
    );
    assert_eq!(harness.read("same.txt")?, "1");
    ran(
        &engine,
        &harness,
        "fetch(\"https://h/one.txt\", \"./same.txt\")\n",
    )?;
    Ok(())
}

/// D6 through `fetch()`: under `"fail"` a check without an answer fails, and the
/// failure is remembered, so a later use in the build with a fresh `ttl` fails
/// too; a definite answer fails under `"warn"`.
#[test]
fn the_failure_policy_applies() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/p.txt", "p")?;
    ran(
        &harness.engine(),
        &harness,
        "fetch(\"https://h/p.txt\", \"p.txt\")\n",
    )?;
    harness
        .fake
        .fail("https://h/p.txt", FetchProblem::ServerError(503))?;
    harness.at(10);
    let engine = harness.engine();
    let message = failure(&engine, &harness, "fetch(\"https://h/p.txt\", \"p.txt\")\n")?;
    assert!(message.contains("503"), "{message}");
    let message = failure(
        &engine,
        &harness,
        "fetch(\"https://h/p.txt\", \"p.txt\", ttl=3600)\n",
    )?;
    assert!(message.contains("503"), "{message}");
    harness.fake.clear_failures("https://h/p.txt")?;
    harness
        .fake
        .fail("https://h/p.txt", FetchProblem::NotFound)?;
    let engine = harness.engine();
    let message = failure(
        &engine,
        &harness,
        "fetch(\"https://h/p.txt\", \"p.txt\", on_failure=\"warn\")\n",
    )?;
    assert!(message.contains("fetch(): `https://h/p.txt`"), "{message}");
    assert_eq!(engine.fetch_warnings()?, []);
    Ok(())
}

/// D8.7: in builds, `fetch()` makes no step and is not traced, so the task's
/// commands keep their positions; a command that reads the fetched file stays
/// cached while it is unchanged and runs again when upstream changes it.
#[test]
fn a_command_that_reads_the_file_follows_its_content() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/in.txt", "one")?;
    harness.write(
        "kizz.md",
        "# Use\n\n```starlark task-1 tags=[ci]\nenv.inherit(\"PATH\")\nfetch(\"https://h/in.txt\", \
         \"in.txt\")\nrun(\"tool\", \"read:in.txt\")\nrun(\"tool\", \"other\")\n```\n",
    )?;
    let file = harness.path("kizz.md");
    let parsed = parse_tasks(&file, Path::new("kizz.md"), &fs::read_to_string(&file)?);
    let tasks: Vec<TaskInfo> = parsed
        .tasks
        .iter()
        .map(|task| TaskInfo::new(task, &["ci".to_owned()]))
        .collect::<Result<_, _>>()?;
    let path = BTreeMap::from([("PATH".to_owned(), harness.path("bin").display().to_string())]);
    let verdicts = |report: &kizz_core::BuildReport| -> Vec<(u32, bool)> {
        report
            .passes
            .iter()
            .flat_map(|pass| pass.tasks.iter())
            .flat_map(|task| task.decisions.iter())
            .map(|decision| {
                (
                    decision.position,
                    matches!(decision.verdict, Verdict::Cached),
                )
            })
            .collect()
    };
    let first = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &path,
        &Printed::default(),
        &NoEvents,
    )?;
    assert!(first.succeeded(), "{:?}", first.outcome);
    assert_eq!(harness.tracer.runs.load(Ordering::SeqCst), 2);
    assert_eq!(verdicts(&first).first(), Some(&(0, false)));

    let second = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &path,
        &Printed::default(),
        &NoEvents,
    )?;
    assert!(second.succeeded(), "{:?}", second.outcome);
    assert_eq!(harness.tracer.runs.load(Ordering::SeqCst), 2);
    assert_eq!(verdicts(&second), [(0, true), (1, true)]);

    harness.fake.set_file("https://h/in.txt", "two")?;
    let third = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &path,
        &Printed::default(),
        &NoEvents,
    )?;
    assert!(third.succeeded(), "{:?}", third.outcome);
    assert_eq!(harness.tracer.runs.load(Ordering::SeqCst), 3);
    assert_eq!(harness.read("in.txt")?, "two");
    assert!(
        verdicts(&third).contains(&(0, false)),
        "{:?}",
        verdicts(&third)
    );
    assert!(
        verdicts(&third).contains(&(1, true)),
        "{:?}",
        verdicts(&third)
    );
    Ok(())
}

/// The entries of `dir`, sorted.
fn entries(dir: &Path) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// A `fetch()` whose destination is the run directory's `.kizz.json`, which kizz
/// owns, fails the task, online and offline, by every spelling of the path, and
/// leaves the file as it was, absent or present, with no temporary file beside
/// it; a `.kizz.json` in a subdirectory is fetched normally.
#[test]
fn fetch_never_writes_the_run_directory_file() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/data.txt", "data\n")?;
    let owned = AbsolutePath::new(harness.path(".kizz.json"))?;
    let online = harness.engine();
    let offline = harness.engine().with_offline(true);
    let absolute = owned.to_string();
    for present in [false, true] {
        if present {
            harness.write(".kizz.json", "{}\n")?;
        }
        let before = entries(harness.project.path())?;
        for (engine, to) in [&online, &offline].into_iter().flat_map(|engine| {
            [".kizz.json", "./.kizz.json", absolute.as_str()].map(|to| (engine, to))
        }) {
            let block = format!("fetch(\"https://h/data.txt\", \"{to}\")\nprint(\"after\")\n");
            let Err(message) = run_owning(engine, harness.task(&block)?, Some(owned.clone()))
            else {
                return Err(format!("the fetch to {to} succeeded").into());
            };
            assert!(message.contains("kizz owns this file"), "{message}");
            assert!(message.contains(&absolute), "{message}");
            assert_eq!(entries(harness.project.path())?, before, "{to}");
            if present {
                assert_eq!(harness.read(".kizz.json")?, "{}\n");
            }
        }
    }
    run_owning(
        &online,
        harness.task("fetch(\"https://h/data.txt\", \"sub/.kizz.json\")\n")?,
        Some(owned),
    )?;
    assert_eq!(harness.read("sub/.kizz.json")?, "data\n");
    Ok(())
}

/// `fetch(to=...)` takes a `file` as it takes the equal path string: the same
/// result, the same file written, the same changes and accesses, and the same
/// requests. Another type names `fetch()` and says "a string or a file", before
/// any request.
#[test]
fn to_accepts_a_file() -> TestResult {
    let mut outcomes = Vec::new();
    for to in [
        "\"into/a.txt\"",
        "fs.file(\"into/a.txt\")",
        "to = fs.file(\"into/a.txt\")",
    ] {
        let harness = Harness::new()?;
        harness.fake.set_file("https://h/a.txt", "a\n")?;
        let engine = harness.engine();
        let ran = ran(
            &engine,
            &harness,
            &format!("r = fetch(\"https://h/a.txt\", {to})\nprint(r.changed, r.checked)\n"),
        )?;
        let root = harness.project.path();
        let relative = |path: &AbsolutePath| {
            path.as_path()
                .strip_prefix(root)
                .map_or_else(|_| path.to_string(), |path| path.display().to_string())
        };
        let accesses: Vec<_> = ran
            .accesses
            .iter()
            .map(|(path, kinds)| (relative(path), kinds.to_string()))
            .collect();
        let changes: Vec<_> = ran.changes.iter().map(relative).collect();
        outcomes.push((
            ran.lines,
            harness.read("into/a.txt")?,
            changes,
            accesses,
            harness.operations()?.len(),
        ));
    }
    let first = outcomes.first().ok_or("no outcome")?;
    for outcome in &outcomes {
        assert_eq!(outcome, first);
    }

    let harness = Harness::new()?;
    let engine = harness.engine();
    let message = failure(&engine, &harness, "fetch(\"https://h/a.txt\", 1)\n")?;
    assert!(
        message.contains("fetch(): to must be a string or a file, not int"),
        "{message}"
    );
    assert_eq!(harness.operations()?, []);
    Ok(())
}
