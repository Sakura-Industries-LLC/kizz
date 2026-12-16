// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Remote `load()` with the fake fetcher of `kizz-fetch` and a store in a
//! temporary cache.
//!
//! Each test writes its project into a temporary directory and opens a store in
//! another, and builds engines, one per build, whose registry serves every scheme
//! with one fake fetcher and whose wall clock the test sets. The fake's call log
//! is the proof that a module was or was not checked. No test opens a socket, and
//! no test runs a command: the builds use a fake tracer that reports the run of
//! the step's program and nothing else.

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
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    BuildOutcome, Engine, FetchOptions, LoadNotice, NoEvents, PrintSink, ProgramHash, ProgramLoad,
    RemoteLoads, Render, TaskInfo, TaskProgram, WallClock, WorkerPool, build, parse_tasks,
};
use kizz_fetch::{
    FetchError, FetchProblem, Fetcher, FileInfo, Request, Resolution, Resolved, Scheme, Source,
    Validator, ValidatorKind,
    fake::{Call, FakeFetcher, Operation},
};
use kizz_store::{ModuleName, SourceKey, SourceRecord, Store, Verdict};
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

/// A tracer that runs nothing and reports that the step's program ran and exited
/// with status 0.
struct FakeTracer;

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        let mut accesses = Accesses::new();
        let mut first_reads = FirstReads::new();
        first_reads.note_at(&request.program, &accesses);
        accesses.record(request.program.clone(), AccessKind::Exec);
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

impl Printed {
    /// The printed lines.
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

/// A fetcher that serves the fake's content and, right after the first content
/// that it serves of `trigger`, scripts `then` in the fake, which moves the ref of
/// that repository to a new commit.
struct MovingFetcher {
    /// The fake that serves the content.
    fake: Arc<FakeFetcher>,
    /// The canonical URL whose first content moves the ref.
    trigger: String,
    /// The URL and the content that the move scripts.
    then: (String, String),
    /// Whether the ref moved already.
    moved: AtomicBool,
}

impl Fetcher for MovingFetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        self.fake.resolve(source, previous, request)
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        let info = self.fake.get(source, at, request, sink)?;
        if source.canonical() == self.trigger && !self.moved.swap(true, Ordering::SeqCst) {
            let (url, content) = &self.then;
            self.fake
                .set_file(url, content.as_str())
                .map_err(|error| FetchError::new(source, FetchProblem::Local(error.to_string())))?;
        }
        Ok(info)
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
            &FakeTracer,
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
    /// is `source`, with the index `index`.
    fn task(
        &self,
        index: u32,
        source: &str,
    ) -> TestResult<TaskInfo> {
        Ok(TaskInfo {
            dir: AbsolutePath::new(self.project.path())?,
            file: AbsolutePath::new(self.path("kizz.md"))?,
            relative_file: PathBuf::from("kizz.md"),
            line: 3,
            index,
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

    /// The calls that the fake received since the last time, emptying its log.
    fn calls(&self) -> TestResult<Vec<Call>> {
        Ok(self.fake.take_calls()?)
    }
}

/// Load the program of `task` in the build of `engine`, with the caller
/// environment `caller`, printing to `printed`.
fn load_in(
    engine: &Engine<'_>,
    task: TaskInfo,
    caller: &BTreeMap<String, String>,
    printed: &Printed,
) -> ProgramLoad {
    TaskProgram::load_noting(
        task,
        printed,
        false,
        Some(RemoteLoads {
            fetch: engine.fetch_cache(),
            caller,
        }),
    )
}

/// The message of the load of the program of `task` in the build of `engine`,
/// which must fail, with an empty caller environment.
fn load_failure(
    engine: &Engine<'_>,
    task: TaskInfo,
) -> TestResult<String> {
    match load_in(engine, task, &BTreeMap::new(), &Printed::default()).program {
        Ok(_) => Err("the load succeeded".into()),
        Err(failure) => Ok(failure.to_string()),
    }
}

/// Load and run the program of `task` in the build of `engine` with the caller
/// environment `caller`, and return the lines it printed, without their prefix.
fn run_in(
    engine: &Engine<'_>,
    task: TaskInfo,
    caller: &BTreeMap<String, String>,
) -> TestResult<Vec<String>> {
    let printed = Printed::default();
    let program = load_in(engine, task, caller, &printed)
        .program
        .map_err(|failure| failure.to_string())?;
    let steps = engine.task_for(kizz_core::TaskIdentity::of(&program));
    program
        .run(caller, &steps, &printed)
        .result
        .map_err(|failure| failure.to_string())?;
    Ok(printed
        .lines()
        .into_iter()
        .map(|line| {
            line.split_once(": ")
                .map_or_else(|| line.clone(), |(_task, text)| text.to_owned())
        })
        .collect())
}

/// The program hash of `task` loaded in the build of `engine` with `caller`.
fn hash_in(
    engine: &Engine<'_>,
    task: TaskInfo,
    caller: &BTreeMap<String, String>,
) -> TestResult<ProgramHash> {
    Ok(load_in(engine, task, caller, &Printed::default())
        .program
        .map_err(|failure| failure.to_string())?
        .hash())
}

/// A caller environment of `pairs`.
fn caller(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// D7.1: a target with a scheme is fetched, and `lib#1.star`, `./c.star` and an
/// absolute path load locally exactly as before; the fake sees only the remote
/// module.
#[test]
fn remote_targets_are_fetched_and_local_targets_load_as_before() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib/a.star", "a = 1\n")?;
    harness.write("lib#1.star", "b = 2\n")?;
    harness.write("c.star", "c = 3\n")?;
    let outside = tempfile::tempdir()?;
    let absolute = outside.path().join("d.star");
    fs::write(&absolute, "d = 4\n")?;
    let task = harness.task(
        0,
        &format!(
            "load(\"https://h/lib/a.star\", \"a\")\nload(\"lib#1.star\", \"b\")\nload(\"./c.star\", \
             \"c\")\nload(\"{}\", \"d\")\nprint(a, b, c, d)\n",
            absolute.display()
        ),
    )?;
    let engine = harness.engine();
    assert_eq!(run_in(&engine, task, &BTreeMap::new())?, ["1 2 3 4"]);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    Ok(())
}

/// D7.1: a tree URL in `load` fails and says that a module is one file, an
/// `https` URL whose path ends in `/` loads as one module, and an unknown scheme
/// fails with the list of schemes; no failure reaches the fetcher.
#[test]
fn trees_and_unknown_schemes_fail_and_an_https_slash_is_one_module() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    for url in ["git+https://h/r.git//lib/?ref=main", "s3://bucket/lib/"] {
        let message = load_failure(
            &engine,
            harness.task(0, &format!("load(\"{url}\", \"x\")\n"))?,
        )?;
        assert!(message.starts_with("kizz.md:4: load: "), "{message}");
        assert!(message.contains("a module is one file"), "{message}");
    }
    let message = load_failure(
        &engine,
        harness.task(0, "load(\"ftp://h/x.star\", \"x\")\n")?,
    )?;
    for scheme in [
        "`https`",
        "`http`",
        "`github`",
        "`git+https`",
        "`git+file`",
        "`s3`",
    ] {
        assert!(message.contains(scheme), "{message}");
    }
    assert_eq!(harness.operations()?, []);

    harness
        .fake
        .set_file("https://h/download/latest/", "latest = \"yes\"\n")?;
    let task = harness.task(
        0,
        "load(\"https://h/download/latest/\", \"latest\")\nprint(latest)\n",
    )?;
    assert_eq!(run_in(&engine, task, &BTreeMap::new())?, ["yes"]);
    Ok(())
}

/// D7.1: remote modules are resolved before any statement of the program runs, so
/// a load that fails stops a program whose first statement would fail.
#[test]
fn remote_modules_are_resolved_before_the_program_runs() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    let task = harness.task(
        0,
        "fail(\"the first statement ran\")\nload(\"https://h/missing.star\", \"x\")\n",
    )?;
    let message = load_failure(&engine, task)?;
    assert!(
        message.starts_with("kizz.md:5: load: cannot fetch the module `https://h/missing.star`"),
        "{message}"
    );
    assert!(!message.contains("the first statement ran"), "{message}");
    Ok(())
}

/// D7.2: a module is checked once per build however many tasks load it, a new
/// build checks it again, a fresh `ttl` skips the check, and a full commit ID is
/// never checked again once stored.
#[test]
fn a_module_is_checked_once_per_build() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    let block = "load(\"https://h/lib.star\", \"v\")\nprint(v)\n";
    let engine = harness.engine();
    for index in 0..3 {
        assert_eq!(
            run_in(&engine, harness.task(index, block)?, &BTreeMap::new())?,
            ["1"]
        );
    }
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);

    let engine = harness.engine();
    run_in(&engine, harness.task(0, block)?, &BTreeMap::new())?;
    assert_eq!(harness.operations()?, [Operation::Resolve]);

    let fresh = "load(\"https://h/lib.star#ttl=60\", \"v\")\nprint(v)\n";
    harness.at(30);
    run_in(&harness.engine(), harness.task(0, fresh)?, &BTreeMap::new())?;
    assert_eq!(harness.operations()?, []);

    let commit = harness
        .fake
        .set_file("git+https://h/r.git//lib.star?ref=main", "v = 2\n")?;
    let pinned = format!(
        "load(\"git+https://h/r.git//lib.star?ref={}\", \"v\")\nprint(v)\n",
        commit.as_str()
    );
    run_in(
        &harness.engine(),
        harness.task(0, &pinned)?,
        &BTreeMap::new(),
    )?;
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    harness.at(1000);
    assert_eq!(
        run_in(
            &harness.engine(),
            harness.task(0, &pinned)?,
            &BTreeMap::new()
        )?,
        ["2"]
    );
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D7.2 and the load half of D11.3: offline, a stored module loads with no call,
/// and a module that was never stored fails with a message that names its URL and
/// says that it was never fetched on this machine.
#[test]
fn offline_a_stored_module_loads_and_another_fails() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    let block = "load(\"https://h/lib.star\", \"v\")\nprint(v)\n";
    run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?;
    harness.operations()?;

    let offline = harness.engine().with_offline(true);
    assert_eq!(
        run_in(&offline, harness.task(0, block)?, &BTreeMap::new())?,
        ["1"]
    );
    let message = load_failure(
        &offline,
        harness.task(0, "load(\"https://h/other.star\", \"v\")\n")?,
    )?;
    assert_eq!(
        message,
        "kizz.md:4: load: the module `https://h/other.star` was never fetched on this machine, \
         and the build is offline, so it cannot be loaded"
    );
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D7.3: the program hash takes a remote module's canonical URL and source: a
/// changed module changes it; a fragment written with `${VAR}` gives the same hash
/// whatever `VAR` holds; a literal fragment edit changes it, because it is part of
/// the block; and the module's part is named by its canonical URL, without the
/// fragment.
#[test]
fn the_program_hash_takes_the_canonical_url_and_the_source() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    let block = "load(\"https://H/lib.star#ttl=${T}\", \"v\")\n";
    let one = hash_in(
        &harness.engine(),
        harness.task(0, block)?,
        &caller(&[("T", "1")]),
    )?;
    let two = hash_in(
        &harness.engine(),
        harness.task(0, block)?,
        &caller(&[("T", "2")]),
    )?;
    assert_eq!(one, two);
    let literal = |ttl: u64| -> TestResult<ProgramHash> {
        let block = format!("load(\"https://h/lib.star#ttl={ttl}\", \"v\")\n");
        hash_in(
            &harness.engine(),
            harness.task(0, &block)?,
            &BTreeMap::new(),
        )
    };
    assert_ne!(literal(1)?, literal(2)?);

    let load = load_in(
        &harness.engine(),
        harness.task(0, block)?,
        &caller(&[("T", "1")]),
        &Printed::default(),
    );
    let program = load.program.map_err(|failure| failure.to_string())?;
    let names: Vec<&ModuleName> = program
        .parts()
        .modules
        .iter()
        .map(|module| &module.module)
        .collect();
    assert_eq!(names, [&ModuleName::remote("https://h/lib.star")]);

    harness.fake.set_file("https://h/lib.star", "v = 2\n")?;
    let changed = hash_in(
        &harness.engine(),
        harness.task(0, block)?,
        &caller(&[("T", "0")]),
    )?;
    assert_ne!(changed, one);
    Ok(())
}

/// D7.4: a module that a repository module loads by a relative path is read at the
/// same resolved commit, also when the ref moves between the two loads.
#[test]
fn a_relative_load_in_a_repository_reads_the_same_commit() -> TestResult {
    let harness = Harness::new()?;
    let main = "git+https://h/r.git//lib/main.star?ref=main";
    let helper = "git+https://h/r.git//lib/helper.star?ref=main";
    harness
        .fake
        .set_file(main, "load(\"helper.star\", \"v\")\nvalue = v\n")?;
    let commit = harness.fake.set_file(helper, "v = \"old\"\n")?;
    let moving: Arc<dyn Fetcher> = Arc::new(MovingFetcher {
        fake: Arc::clone(&harness.fake),
        trigger: Source::parse(main)?.canonical().to_owned(),
        then: (helper.to_owned(), "v = \"new\"\n".to_owned()),
        moved: AtomicBool::new(false),
    });
    let engine = harness.engine_with(&moving);
    let task = harness.task(0, &format!("load(\"{main}\", \"value\")\nprint(value)\n"))?;
    assert_eq!(run_in(&engine, task, &BTreeMap::new())?, ["old"]);
    let resolved: Vec<String> = harness
        .calls()?
        .into_iter()
        .filter(|call| call.operation == Operation::Resolve)
        .map(|call| call.url)
        .collect();
    assert_eq!(resolved, [
        "git+https://h/r.git//lib/main.star?ref=main".to_owned(),
        format!(
            "git+https://h/r.git//lib/helper.star?ref={}",
            commit.as_str()
        ),
    ]);
    Ok(())
}

/// D7.4: `../` out of a repository's root fails, an `https` module loads a sibling
/// relative to its URL path, a local absolute path inside a remote module fails, a
/// full URL inside one works, and a cycle through remote modules is the cycle
/// error, naming the URL.
#[test]
fn relative_loads_resolve_against_the_module() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    harness.fake.set_file(
        "git+https://h/r.git//lib/up.star?ref=main",
        "load(\"../../x.star\", \"x\")\n",
    )?;
    let message = load_failure(
        &engine,
        harness.task(
            0,
            "load(\"git+https://h/r.git//lib/up.star?ref=main\", \"x\")\n",
        )?,
    )?;
    assert!(
        message.contains("leaves the root of the repository"),
        "{message}"
    );

    harness.fake.set_file(
        "https://h/lib/a.star",
        "load(\"b.star\", \"b\")\na = b + 1\n",
    )?;
    harness.fake.set_file("https://h/lib/b.star", "b = 1\n")?;
    harness.fake.set_file(
        "https://h/lib/full.star",
        "load(\"https://h/other/o.star\", \"o\")\nfull = o\n",
    )?;
    harness.fake.set_file("https://h/other/o.star", "o = 5\n")?;
    let task = harness.task(
        0,
        "load(\"https://h/lib/a.star\", \"a\")\nload(\"https://h/lib/full.star\", \
         \"full\")\nprint(a, full)\n",
    )?;
    assert_eq!(run_in(&engine, task, &BTreeMap::new())?, ["2 5"]);

    harness
        .fake
        .set_file("https://h/lib/local.star", "load(\"/etc/x.star\", \"x\")\n")?;
    let message = load_failure(
        &engine,
        harness.task(0, "load(\"https://h/lib/local.star\", \"x\")\n")?,
    )?;
    assert!(message.contains("is an absolute local path"), "{message}");

    harness.fake.set_file(
        "https://h/c/one.star",
        "load(\"two.star\", \"two\")\none = 1\n",
    )?;
    harness.fake.set_file(
        "https://h/c/two.star",
        "load(\"one.star\", \"one\")\ntwo = 2\n",
    )?;
    let message = load_failure(
        &engine,
        harness.task(0, "load(\"https://h/c/one.star\", \"one\")\n")?,
    )?;
    assert!(
        message.contains("the module `https://h/c/one.star` loads itself"),
        "{message}"
    );
    Ok(())
}

/// D7.4: a module loaded by a relative path inherits the `ttl` and `on_failure`
/// of the module that loads it: within the `ttl` neither is checked, and after it,
/// when upstream gives no answer, both are reused under the inherited `"reuse"`
/// with no warning, where the built-in `"fail"` would fail the child.
#[test]
fn a_relative_load_inherits_ttl_and_on_failure() -> TestResult {
    let harness = Harness::new()?;
    harness
        .fake
        .set_file("https://h/lib/a.star", "load(\"b.star\", \"b\")\na = b\n")?;
    harness.fake.set_file("https://h/lib/b.star", "b = 7\n")?;
    let block = "load(\"https://h/lib/a.star#ttl=60&on_failure=reuse\", \"a\")\nprint(a)\n";
    run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?;
    harness.operations()?;

    harness.at(30);
    run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?;
    assert_eq!(harness.operations()?, []);

    harness.at(100);
    for url in ["https://h/lib/a.star", "https://h/lib/b.star"] {
        harness.fake.fail(url, FetchProblem::ServerError(503))?;
    }
    let engine = harness.engine();
    assert_eq!(
        run_in(&engine, harness.task(0, block)?, &BTreeMap::new())?,
        ["7"]
    );
    assert_eq!(harness.operations()?, [
        Operation::Resolve,
        Operation::Resolve
    ]);
    assert_eq!(engine.fetch_warnings()?, []);
    Ok(())
}

/// D7.5: a syntax error and a runtime error in a remote module name its canonical
/// URL and resolved revision, and hold no fragment and no password.
#[test]
fn errors_in_a_remote_module_name_its_url_and_revision() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    let bad = harness.fake.set_file("https://h/bad.star", "x = (\n")?;
    let message = load_failure(
        &engine,
        harness.task(
            0,
            "load(\"https://alice:secret@h/bad.star#ttl=0\", \"x\")\n",
        )?,
    )?;
    assert!(
        message.contains(&format!("https://h/bad.star (revision {})", bad.as_str())),
        "{message}"
    );
    assert!(
        !message.contains("secret") && !message.contains("ttl"),
        "{message}"
    );

    let boom = harness.fake.set_file(
        "https://h/boom.star",
        "def explode():\n    fail(\"boom\")\n",
    )?;
    let error = run_in(
        &engine,
        harness.task(
            0,
            "load(\"https://alice:secret@h/boom.star#on_failure=warn\", \"explode\")\nexplode()\n",
        )?,
        &BTreeMap::new(),
    )
    .err()
    .ok_or("the program succeeded")?
    .to_string();
    assert!(error.contains("boom"), "{error}");
    assert!(
        error.contains(&format!("https://h/boom.star (revision {})", boom.as_str())),
        "{error}"
    );
    assert!(
        !error.contains("secret") && !error.contains("on_failure"),
        "{error}"
    );
    Ok(())
}

/// D7.7 to D7.10: every fragment error fails the task with the file and line of
/// the load; an unset `${VAR}` without a default gives the built-in default and one
/// notice per load site per build; and the value comes from the caller
/// environment only, not from a `.env` file and not from `env.set`.
#[test]
fn fragments_fail_at_the_load_site_and_take_the_caller_environment() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    let engine = harness.engine();
    for (fragment, says) in [
        ("", "is empty"),
        ("ttl=1&ttl=2", "more than once"),
        ("bogus=1", "unknown option `bogus`"),
        ("ttl=-1", "`ttl` accepts"),
        ("on_failure=maybe", "`on_failure` accepts"),
        ("ttl=${A", "malformed value"),
        ("ttl", "has no `=`"),
    ] {
        let block = format!("print(1)\nload(\"https://h/lib.star#{fragment}\", \"v\")\n");
        let message = load_failure(&engine, harness.task(0, &block)?)?;
        assert!(
            message.starts_with("kizz.md:5: load: `https://h/lib.star`: "),
            "{fragment}: {message}"
        );
        assert!(message.contains(says), "{fragment}: {message}");
    }
    assert_eq!(harness.operations()?, []);

    let unset = "load(\"https://h/lib.star#ttl=${KIZZ_TEST_TTL}\", \"v\")\nprint(v)\n";
    for _pass in 0..2 {
        run_in(&engine, harness.task(0, unset)?, &BTreeMap::new())?;
    }
    assert_eq!(engine.load_notices()?, [LoadNotice::UnsetVariable {
        site: "kizz.md:4".to_owned(),
        url: "https://h/lib.star".to_owned(),
        option: "ttl",
        variable: "KIZZ_TEST_TTL".to_owned(),
        default: "0",
    }]);
    assert_eq!(
        engine
            .load_notices()?
            .first()
            .map_or_else(String::new, ToString::to_string),
        "kizz.md:4: the fragment option `ttl` of the load of `https://h/lib.star` uses \
         `${KIZZ_TEST_TTL}`, which is unset or empty in the caller environment, so `ttl` takes \
         its built-in default, 0; write `${KIZZ_TEST_TTL:-<value>}` to give it a default"
    );
    harness.operations()?;

    harness.write(".env", "KIZZ_TEST_TTL=0\n")?;
    let from_caller = "load(\"https://h/lib.star#ttl=${KIZZ_TEST_TTL}\", \"v\")\nenv.load_file(\".env\")\n\
                       env.set(\"KIZZ_TEST_TTL\", \"0\")\nprint(v)\n";
    harness.at(10);
    let ttl = caller(&[("KIZZ_TEST_TTL", "60")]);
    let engine = harness.engine();
    run_in(&engine, harness.task(0, from_caller)?, &ttl)?;
    assert_eq!(harness.operations()?, [], "fresh by the caller's ttl of 60");
    assert_eq!(engine.load_notices()?, []);
    Ok(())
}

/// D6 through `load()`: with a stored copy and no answer from upstream, `"warn"`
/// uses the copy with a warning, `"reuse"` uses it with none, and `"fail"` fails
/// the task; a failed check is remembered for the build, so a later load of the
/// module with a fresh `ttl` fails too.
#[test]
fn the_failure_policies_apply_to_remote_modules() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    let load =
        |fragment: &str| format!("load(\"https://h/lib.star{fragment}\", \"v\")\nprint(v)\n");
    run_in(
        &harness.engine(),
        harness.task(0, &load(""))?,
        &BTreeMap::new(),
    )?;
    harness
        .fake
        .fail("https://h/lib.star", FetchProblem::ServerError(503))?;

    let engine = harness.engine();
    assert_eq!(
        run_in(
            &engine,
            harness.task(0, &load("#on_failure=warn"))?,
            &BTreeMap::new()
        )?,
        ["1"]
    );
    let warnings = engine.fetch_warnings()?;
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings
            .first()
            .is_some_and(|warning| warning.to_string().contains("https://h/lib.star")),
        "{warnings:?}"
    );

    let engine = harness.engine();
    assert_eq!(
        run_in(
            &engine,
            harness.task(0, &load("#on_failure=reuse"))?,
            &BTreeMap::new()
        )?,
        ["1"]
    );
    assert_eq!(engine.fetch_warnings()?, []);

    let engine = harness.engine();
    let message = load_failure(&engine, harness.task(0, &load(""))?)?;
    assert!(message.contains("HTTP status 503"), "{message}");
    harness.at(1);
    let message = load_failure(&engine, harness.task(0, &load("#ttl=3600"))?)?;
    assert!(message.contains("HTTP status 503"), "{message}");
    Ok(())
}

/// A remote module's top-level code may call the `fs` functions, which act in the
/// task's directory, and calling `run()` there is the existing error, which names
/// the module by its URL and revision.
#[test]
fn a_remote_module_may_use_fs_but_not_run_at_top_level() -> TestResult {
    let harness = Harness::new()?;
    let engine = harness.engine();
    harness.fake.set_file(
        "https://h/writes.star",
        "fs.write(\"out.txt\", \"made\")\nw = 1\n",
    )?;
    run_in(
        &engine,
        harness.task(0, "load(\"https://h/writes.star\", \"w\")\n")?,
        &BTreeMap::new(),
    )?;
    assert_eq!(fs::read_to_string(harness.path("out.txt"))?, "made");

    let runs = harness
        .fake
        .set_file("https://h/runs.star", "run(\"tool\")\nr = 1\n")?;
    let message = load_failure(
        &engine,
        harness.task(0, "load(\"https://h/runs.star\", \"r\")\n")?,
    )?;
    assert!(
        message.contains(&format!(
            "run() cannot be called while the module https://h/runs.star (revision {}) is being \
             loaded, outside any task",
            runs.as_str()
        )),
        "{message}"
    );
    Ok(())
}

/// The `kizz.md` of three tasks of target `ci` that load `https://h/lib.star`, and
/// of a fourth that loads nothing.
const THREE_TASKS: &str = "# One\n\n```starlark task-1 tags=[ci]\nload(\"https://h/lib.star\", \
                           \"flag\")\nenv.inherit(\"PATH\")\nrun(\"tool\", flag)\n```\n\n# \
                           Two\n\n```starlark task-2 tags=[ci]\nload(\"https://h/lib.star\", \
                           \"flag\")\nenv.inherit(\"PATH\")\nrun(\"tool\", flag, \"2\")\n```\n\n# \
                           Three\n\n```starlark task-3 tags=[ci]\nload(\"https://h/lib.star\", \
                           \"flag\")\nenv.inherit(\"PATH\")\nrun(\"tool\", flag, \"3\")\n```\n\n# \
                           Other\n\n```starlark task-4 tags=[ci]\nenv.inherit(\"PATH\")\nrun(\"tool\", \
                           \"other\")\n```\n";

/// The tasks of the project's `kizz.md`.
fn project_tasks(harness: &Harness) -> TestResult<Vec<TaskInfo>> {
    let file = harness.path("kizz.md");
    let parsed = parse_tasks(&file, Path::new("kizz.md"), &fs::read_to_string(&file)?);
    parsed
        .tasks
        .iter()
        .map(|task| Ok(TaskInfo::new(task, &["ci".to_owned()])?))
        .collect()
}

/// D7.6: a build after the module changed has one notice with the URL and the old
/// and new revision, although three tasks load it, and the explanation of each
/// re-run command says that the task program changed and names the module with
/// both revisions; a task that does not load the module stays cached.
#[test]
fn a_changed_module_gives_one_notice_and_explains_each_rerun() -> TestResult {
    let harness = Harness::new()?;
    harness.write("kizz.md", THREE_TASKS)?;
    let old = harness
        .fake
        .set_file("https://h/lib.star", "flag = \"-v\"\n")?;
    let path = caller(&[("PATH", &harness.path("bin").display().to_string())]);
    let tasks = project_tasks(&harness)?;
    let printed = Printed::default();
    let first = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &path,
        &printed,
        &NoEvents,
    )?;
    assert!(first.succeeded(), "{:?}", first.outcome);

    let new = harness
        .fake
        .set_file("https://h/lib.star", "# Edited.\nflag = \"-v\"\n")?;
    let engine = harness.engine();
    let second = build(&engine, &tasks, &[], None, &path, &printed, &NoEvents)?;
    assert!(second.succeeded(), "{:?}", second.outcome);
    assert_eq!(engine.load_notices()?, [LoadNotice::ModuleChanged {
        url: "https://h/lib.star".to_owned(),
        old_revision: Some(old.as_str().to_owned()),
        new_revision: Some(new.as_str().to_owned()),
    }]);
    let render = Render {
        base: harness.project.path().to_path_buf(),
        home: None,
        verbose: false,
    };
    let pass = second.passes.first().ok_or("no pass")?;
    let explained: Vec<Vec<String>> = pass
        .tasks
        .iter()
        .map(|result| {
            result
                .decisions
                .iter()
                .map(|decision| render.full(&decision.verdict).join("\n"))
                .collect()
        })
        .collect();
    let rerun = format!(
        "ran because:\n  the task program changed:\n    module `https://h/lib.star`: from \
         revision {} to {}",
        old.as_str(),
        new.as_str()
    );
    assert_eq!(explained, [
        vec![rerun.clone()],
        vec![rerun.clone()],
        vec![rerun],
        vec![render.full(&Verdict::Cached).join("\n")],
    ]);
    assert_eq!(
        engine
            .load_notices()?
            .first()
            .map_or_else(String::new, ToString::to_string),
        format!(
            "the remote module `https://h/lib.star` changed since the previous build, from \
             revision {} to revision {}",
            old.as_str(),
            new.as_str()
        )
    );
    Ok(())
}

/// D6 through `load()` in a build: a task whose module fails under `"fail"` fails,
/// and the other tasks still run.
#[test]
fn a_failed_module_fails_its_task_and_the_others_run() -> TestResult {
    let harness = Harness::new()?;
    harness.write("kizz.md", THREE_TASKS)?;
    harness
        .fake
        .set_file("https://h/lib.star", "flag = \"-v\"\n")?;
    harness
        .fake
        .fail("https://h/lib.star", FetchProblem::ServerError(503))?;
    let path = caller(&[("PATH", &harness.path("bin").display().to_string())]);
    let tasks = project_tasks(&harness)?;
    let report = build(
        &harness.engine(),
        &tasks,
        &[],
        None,
        &path,
        &Printed::default(),
        &NoEvents,
    )?;
    let BuildOutcome::Failed { failures } = &report.outcome else {
        return Err(format!("the build did not fail: {:?}", report.outcome).into());
    };
    assert_eq!(failures.len(), 3);
    let pass = report.passes.first().ok_or("no pass")?;
    let other = pass.tasks.last().ok_or("no task")?;
    assert!(other.result.is_ok() && other.ran(), "{other:?}");
    Ok(())
}

/// The canonical URLs of the `Resolve` calls among `calls`, in order.
fn resolved(calls: Vec<Call>) -> Vec<String> {
    calls
        .into_iter()
        .filter(|call| call.operation == Operation::Resolve)
        .map(|call| call.url)
        .collect()
}

/// D7.4 with D5.1, under a parent that is fresh by its `ttl` at an older commit W
/// while the ref has moved to Y: the relative child, which the store holds at Y,
/// is read at W, so the parent and the child stay on one commit. The first build
/// read the child at W upstream, so this read comes from the store with no call.
/// That read is not a check of the ref: later in the same build, a `ttl=0` load
/// of another file of the repository and `ref` checks the ref upstream (`Resolve`
/// of `?ref=main`) and gets Y's content, and a `ttl=0` load of the child by its own
/// URL is brought to Y, not reused at W. The read at W leaves the child's newer
/// copy alone, so the build has no notice.
#[test]
fn a_read_at_a_fresh_parents_commit_is_not_a_check_of_the_ref() -> TestResult {
    let harness = Harness::new()?;
    let main = "git+https://h/r.git//lib/main.star?ref=main";
    let helper = "git+https://h/r.git//lib/helper.star?ref=main";
    let other = "git+https://h/r.git//lib/other.star?ref=main";
    harness.fake.set_file(other, "o = \"W\"\n")?;
    harness.fake.set_file(helper, "v = \"W\"\n")?;
    let old = harness
        .fake
        .set_file(main, "load(\"helper.star\", \"v\")\nvalue = v\n")?;
    let parent = format!("load(\"{main}#ttl=60\", \"value\")\nprint(value)\n");
    let child = format!("load(\"{helper}\", \"v\")\nprint(v)\n");
    let sibling = format!("load(\"{other}\", \"o\")\nprint(o)\n");
    let none = BTreeMap::new();

    assert_eq!(
        run_in(&harness.engine(), harness.task(0, &parent)?, &none)?,
        ["W"]
    );
    assert_eq!(resolved(harness.calls()?), [
        main.to_owned(),
        format!("git+https://h/r.git//lib/helper.star?ref={}", old.as_str()),
    ]);
    harness.fake.set_file(other, "o = \"Y\"\n")?;
    let new = harness.fake.set_file(helper, "v = \"Y\"\n")?;
    harness.at(10);
    assert_eq!(
        run_in(&harness.engine(), harness.task(0, &child)?, &none)?,
        ["Y"]
    );
    harness.calls()?;

    harness.at(20);
    let engine = harness.engine();
    assert_eq!(run_in(&engine, harness.task(0, &parent)?, &none)?, ["W"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(run_in(&engine, harness.task(1, &sibling)?, &none)?, ["Y"]);
    assert_eq!(resolved(harness.calls()?), [other.to_owned()]);
    assert_eq!(run_in(&engine, harness.task(2, &child)?, &none)?, ["Y"]);
    assert_eq!(resolved(harness.calls()?), [format!(
        "git+https://h/r.git//lib/helper.star?ref={}",
        new.as_str()
    )]);
    assert_eq!(engine.load_notices()?, []);
    assert_eq!(stored_at(&harness, helper)?, (new.as_str().to_owned(), 20));
    Ok(())
}

/// Corrective action 5 of Step 12, the stale parent: the parent is fresh by its
/// `ttl` at W, and the child's own record holds Y from its own check, made after
/// the parent's. The parent's read of the child at W (from the record of the
/// child pinned to W, which the first build stored, so with no call) keeps that
/// record and its check time: a later `#ttl=60` load of the child by its own URL
/// in the same build makes no call and gets Y, the build has no notice, and the
/// next build within the `ttl` makes no call for either route and has no notice
/// either.
#[test]
fn a_read_at_a_stale_parents_commit_keeps_the_newer_copy_of_the_child() -> TestResult {
    let harness = Harness::new()?;
    let main = "git+https://h/r.git//lib/main.star?ref=main";
    let helper = "git+https://h/r.git//lib/helper.star?ref=main";
    harness.fake.set_file(helper, "v = \"W\"\n")?;
    let old = harness
        .fake
        .set_file(main, "load(\"helper.star\", \"v\")\nvalue = v\n")?;
    let parent = format!("load(\"{main}#ttl=60\", \"value\")\nprint(value)\n");
    let child = format!("load(\"{helper}#ttl=60\", \"v\")\nprint(v)\n");
    let none = BTreeMap::new();

    assert_eq!(
        run_in(&harness.engine(), harness.task(0, &parent)?, &none)?,
        ["W"]
    );
    assert_eq!(resolved(harness.calls()?), [
        main.to_owned(),
        format!("git+https://h/r.git//lib/helper.star?ref={}", old.as_str()),
    ]);
    let new = harness.fake.set_file(helper, "v = \"Y\"\n")?;
    harness.at(10);
    let direct = format!("load(\"{helper}\", \"v\")\nprint(v)\n");
    assert_eq!(
        run_in(&harness.engine(), harness.task(0, &direct)?, &none)?,
        ["Y"]
    );
    harness.calls()?;

    harness.at(20);
    let engine = harness.engine();
    assert_eq!(run_in(&engine, harness.task(0, &parent)?, &none)?, ["W"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(run_in(&engine, harness.task(1, &child)?, &none)?, ["Y"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(engine.load_notices()?, []);
    assert_eq!(stored_at(&harness, helper)?, (new.as_str().to_owned(), 10));

    harness.at(30);
    let engine = harness.engine();
    assert_eq!(run_in(&engine, harness.task(0, &parent)?, &none)?, ["W"]);
    assert_eq!(run_in(&engine, harness.task(1, &child)?, &none)?, ["Y"]);
    assert_eq!(harness.operations()?, []);
    assert_eq!(engine.load_notices()?, []);
    assert_eq!(stored_at(&harness, helper)?, (new.as_str().to_owned(), 10));
    Ok(())
}

/// Corrective action 5 of Step 12, the forward case: the child's own record holds
/// W from its own check, and the parent, whose `ttl` has expired, is checked later
/// at Y. The parent's read of the child at Y moves the child's record to Y with
/// exactly one notice, which a later load of the child by its own URL in the same
/// build does not repeat.
#[test]
fn a_parent_checked_after_the_child_moves_it_forward_once() -> TestResult {
    let harness = Harness::new()?;
    let main = "git+https://h/r.git//lib/main.star?ref=main";
    let helper = "git+https://h/r.git//lib/helper.star?ref=main";
    harness.fake.set_file(helper, "v = \"W\"\n")?;
    let old = harness
        .fake
        .set_file(main, "load(\"helper.star\", \"v\")\nvalue = v\n")?;
    let parent = format!("load(\"{main}#ttl=60\", \"value\")\nprint(value)\n");
    let child = format!("load(\"{helper}\", \"v\")\nprint(v)\n");
    let none = BTreeMap::new();

    let engine = harness.engine();
    assert_eq!(run_in(&engine, harness.task(0, &child)?, &none)?, ["W"]);
    assert_eq!(run_in(&engine, harness.task(1, &parent)?, &none)?, ["W"]);
    harness.calls()?;

    let new = harness.fake.set_file(helper, "v = \"Y\"\n")?;
    harness.at(100);
    let engine = harness.engine();
    assert_eq!(run_in(&engine, harness.task(0, &parent)?, &none)?, ["Y"]);
    assert_eq!(resolved(harness.calls()?), [
        main.to_owned(),
        format!("git+https://h/r.git//lib/helper.star?ref={}", new.as_str()),
    ]);
    assert_eq!(run_in(&engine, harness.task(1, &child)?, &none)?, ["Y"]);
    assert_eq!(engine.load_notices()?, [LoadNotice::ModuleChanged {
        url: Source::parse(helper)?.canonical().to_owned(),
        old_revision: Some(old.as_str().to_owned()),
        new_revision: Some(new.as_str().to_owned()),
    }]);
    assert_eq!(stored_at(&harness, helper)?, (new.as_str().to_owned(), 100));
    Ok(())
}

/// D7.4: a relative path has no fragment. Under a parent with `ttl=60`,
/// `b.star#ttl=0` names the file `b.star#ttl=0` (fetched as `b.star%23ttl=0`, not
/// `b.star`), and that file is read with the inherited `ttl=60`: within it,
/// neither module is checked.
#[test]
fn a_hash_in_a_relative_path_is_part_of_the_file_name() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file(
        "https://h/lib/a.star",
        "load(\"b.star#ttl=0\", \"b\")\na = b\n",
    )?;
    harness
        .fake
        .set_file("https://h/lib/b.star%23ttl=0", "b = 3\n")?;
    harness.fake.set_file("https://h/lib/b.star", "b = 4\n")?;
    let block = "load(\"https://h/lib/a.star#ttl=60\", \"a\")\nprint(a)\n";
    assert_eq!(
        run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?,
        ["3"]
    );
    assert_eq!(resolved(harness.calls()?), [
        "https://h/lib/a.star",
        "https://h/lib/b.star%23ttl=0"
    ]);

    harness.at(30);
    assert_eq!(
        run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?,
        ["3"]
    );
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// A check that finds a new revision with the same content: an `https` module
/// with a new `ETag` is downloaded again, and a `git+` module whose ref moved to a
/// commit with the same object at its path is not downloaded; in both cases no
/// notice is printed and the program hash stays the same.
#[test]
fn a_new_revision_with_the_same_content_changes_nothing() -> TestResult {
    let harness = Harness::new()?;
    let web = "https://h/lib.star";
    let repository = "git+https://h/r.git//lib.star?ref=main";
    harness.fake.set_file(web, "w = 1\n")?;
    harness.fake.set_file(repository, "g = 2\n")?;
    let block = format!("load(\"{web}\", \"w\")\nload(\"{repository}\", \"g\")\nprint(w + g)\n");
    let before = hash_in(
        &harness.engine(),
        harness.task(0, &block)?,
        &BTreeMap::new(),
    )?;
    harness.calls()?;

    harness.fake.move_ref(web)?;
    harness.fake.move_ref(repository)?;
    let engine = harness.engine();
    let after = hash_in(&engine, harness.task(0, &block)?, &BTreeMap::new())?;
    assert_eq!(after, before);
    let calls: Vec<(Operation, String)> = harness
        .calls()?
        .into_iter()
        .map(|call| (call.operation, call.url))
        .collect();
    assert_eq!(calls, [
        (Operation::Resolve, web.to_owned()),
        (Operation::Get, web.to_owned()),
        (Operation::Resolve, repository.to_owned()),
    ]);
    assert_eq!(engine.load_notices()?, []);
    Ok(())
}

/// Within one task program a module is fetched once, and the first load of its URL
/// decides: with the module fresh by the first load's `ttl=60`, a later load of the
/// same URL without a `ttl`, in the block and in another module, checks nothing,
/// while the same load in another task program of the build checks upstream.
#[test]
fn within_one_program_the_first_load_of_a_url_decides() -> TestResult {
    let harness = Harness::new()?;
    harness.fake.set_file("https://h/lib.star", "v = 1\n")?;
    harness.fake.set_file(
        "https://h/mod.star",
        "load(\"https://h/lib.star\", \"v\")\nm = v\n",
    )?;
    let block = "load(\"https://h/lib.star#ttl=60\", \"v\")\nload(\"https://h/lib.star\", w = \
                 \"v\")\nload(\"https://h/mod.star#ttl=60\", \"m\")\nprint(v, w, m)\n";
    assert_eq!(
        run_in(&harness.engine(), harness.task(0, block)?, &BTreeMap::new())?,
        ["1 1 1"]
    );
    harness.calls()?;

    harness.at(30);
    let engine = harness.engine();
    assert_eq!(
        run_in(&engine, harness.task(0, block)?, &BTreeMap::new())?,
        ["1 1 1"]
    );
    assert_eq!(harness.operations()?, []);
    let strict = "load(\"https://h/lib.star\", \"v\")\nprint(v)\n";
    assert_eq!(
        run_in(&engine, harness.task(1, strict)?, &BTreeMap::new())?,
        ["1"]
    );
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    Ok(())
}

/// The order in which the two tasks of [`two_parents_at_two_commits`] run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The task of the parent at W, then the task of the parent at Y.
    OlderFirst,
    /// The task of the parent at Y, then the task of the parent at W.
    NewerFirst,
}

/// The commit and the check time, in seconds after [`START`], of the record that
/// the store holds for `url`.
fn stored_at(
    harness: &Harness,
    url: &str,
) -> TestResult<(String, u64)> {
    let key = SourceKey(Source::parse(url)?.canonical().to_owned());
    let record = harness
        .store
        .read()?
        .get::<SourceRecord>(&key)?
        .ok_or("no record")?;
    let commit = record
        .validator
        .get(ValidatorKind::Commit)
        .ok_or("no commit")?
        .to_owned();
    let seconds = Duration::from_nanos(record.checked_at_nanos)
        .as_secs()
        .checked_sub(START)
        .ok_or("a check before START")?;
    Ok((commit, seconds))
}

/// Run the two tasks of [`two_parents_at_two_commits`] in one new build, in
/// `order`, assert what each prints, and return the engine.
fn run_both<'h>(
    harness: &'h Harness,
    order: Order,
    stale_block: &str,
    recent_block: &str,
) -> TestResult<Engine<'h>> {
    let engine = harness.engine();
    let none = BTreeMap::new();
    let runs = match order {
        Order::OlderFirst => [(stale_block, "W"), (recent_block, "Y")],
        Order::NewerFirst => [(recent_block, "Y"), (stale_block, "W")],
    };
    for (index, (block, printed)) in (0_u32..).zip(runs) {
        assert_eq!(run_in(&engine, harness.task(index, block)?, &none)?, [
            printed
        ]);
    }
    Ok(engine)
}

/// Corrective action 6 of Step 12, rows 1 to 4 of the case table of Attempt 4:
/// two parents of one repository and `ref`, `a.star#ttl=60` stored at W at t=0
/// and `b.star#ttl=60` stored at Y at t=10 (the ref moved in between), each
/// loading `common.star` by a relative path, of which the store holds nothing.
///
/// In the build at t=20, each parent reads the child at its own commit, upstream
/// (`Resolve` of `common.star?ref=<commit>`), and the child's own record ends at
/// Y, checked at 10: with the parent at W first, the record is created at W and
/// moved once to Y, with exactly one notice, from W to Y; with the parent at Y
/// first, it is created at Y and the read at W leaves it alone, with no notice.
/// The builds at t=30, in the same order, and at t=40, in the other order, make
/// no call, print no notice, and leave the record at Y, checked at 10.
fn two_parents_at_two_commits(order: Order) -> TestResult {
    let harness = Harness::new()?;
    let a = "git+https://h/r.git//lib/a.star?ref=main";
    let b = "git+https://h/r.git//lib/b.star?ref=main";
    let common = "git+https://h/r.git//lib/common.star?ref=main";
    harness
        .fake
        .set_file(a, "load(\"common.star\", \"c\")\nvalue = c\n")?;
    harness
        .fake
        .set_file(b, "load(\"common.star\", \"c\")\nvalue = c\n")?;
    let w = harness.fake.set_file(common, "c = \"W\"\n")?;
    harness
        .engine()
        .fetch_cache()
        .update(&Source::parse(a)?, &FetchOptions::default())?;
    let y = harness.fake.set_file(common, "c = \"Y\"\n")?;
    harness.at(10);
    harness
        .engine()
        .fetch_cache()
        .update(&Source::parse(b)?, &FetchOptions::default())?;
    assert_eq!(stored_at(&harness, a)?, (w.as_str().to_owned(), 0));
    assert_eq!(stored_at(&harness, b)?, (y.as_str().to_owned(), 10));
    harness.calls()?;

    let stale_block = format!("load(\"{a}#ttl=60\", \"value\")\nprint(value)\n");
    let recent_block = format!("load(\"{b}#ttl=60\", \"value\")\nprint(value)\n");
    let pinned_url = |commit: &str| format!("git+https://h/r.git//lib/common.star?ref={commit}");
    let changed = LoadNotice::ModuleChanged {
        url: Source::parse(common)?.canonical().to_owned(),
        old_revision: Some(w.as_str().to_owned()),
        new_revision: Some(y.as_str().to_owned()),
    };
    let own = (y.as_str().to_owned(), 10);

    harness.at(20);
    let engine = run_both(&harness, order, &stale_block, &recent_block)?;
    let (calls, notices) = match order {
        Order::OlderFirst => {
            (vec![pinned_url(w.as_str()), pinned_url(y.as_str())], vec![
                changed,
            ])
        },
        Order::NewerFirst => (vec![pinned_url(y.as_str()), pinned_url(w.as_str())], vec![]),
    };
    assert_eq!(resolved(harness.calls()?), calls);
    assert_eq!(engine.load_notices()?, notices);
    assert_eq!(stored_at(&harness, common)?, own);

    let reversed = match order {
        Order::OlderFirst => Order::NewerFirst,
        Order::NewerFirst => Order::OlderFirst,
    };
    for (seconds, order) in [(30, order), (40, reversed)] {
        harness.at(seconds);
        let engine = run_both(&harness, order, &stale_block, &recent_block)?;
        assert_eq!(harness.operations()?, []);
        assert_eq!(engine.load_notices()?, []);
        assert_eq!(stored_at(&harness, common)?, own);
    }
    Ok(())
}

/// [`two_parents_at_two_commits`] with the parent at W loaded first: rows 1 and 2
/// of the case table.
#[test]
fn two_parents_at_two_commits_older_first() -> TestResult {
    two_parents_at_two_commits(Order::OlderFirst)
}

/// [`two_parents_at_two_commits`] with the parent at Y loaded first: rows 3 and 4
/// of the case table.
#[test]
fn two_parents_at_two_commits_newer_first() -> TestResult {
    two_parents_at_two_commits(Order::NewerFirst)
}
