// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the allow-lists of steps with a list of network rules: the engine
//! looks the names of a step's rules up in the shared name cache only when the
//! step's cache check missed, fails a step whose name no resolver resolved before
//! its command starts, and gives each command only its own rules' addresses; a
//! check of a command's list that misses re-reads the cache for the step's names,
//! with no lookup.
//!
//! Each test writes a `kizz.md` into a temporary project directory, opens the store
//! in a temporary cache directory, and builds the tasks of target `ci` with one
//! [`Engine`] whose resolvers are fakes ([`FakeLookup`]). The fake tracer runs
//! nothing: it keeps the argument vector and the network access of each request
//! and reports a command that exited with status 0 and touched only its program.
//! It can advance a fake clock after each command, so that the time of a TTL passes
//! between two steps.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write as _,
    fs, io,
    net::IpAddr,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use kizz_core::{
    BuildOutcome, BuildReport, ClockedLookups, Engine, NameLookups, NoEvents, PrintSink,
    SystemNameservers, TargetExpr, TaskInfo, WorkerPool, build, load,
};
use kizz_resolve::{
    HostName, NameLookup,
    fake::{FakeClock, FakeLookup},
};
use kizz_store::Store;
use kizz_trace::{
    AccessKind, Accesses, AllowEntry, AllowList, AllowMatch, AllowedProtocol, CallKind,
    Cancellation, CapturedOutput, EchoSink, ExtendedAttributes, FirstReads, LiveAllowList,
    MachineState, NetworkAccess, Protocol, RunRequest, RunResult, Termination, TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A tracer that runs nothing and keeps each request's arguments and network
/// access.
#[derive(Default)]
struct FakeTracer {
    /// The argument vector of every run, joined with spaces, with its access.
    runs: Mutex<Vec<(String, NetworkAccess)>>,
    /// A clock that each run advances, and by how much.
    clock: Option<(Arc<FakeClock>, Duration)>,
}

impl FakeTracer {
    /// Every run so far.
    fn runs(&self) -> Vec<(String, NetworkAccess)> {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The network access of the run whose arguments are `command`.
    fn access(
        &self,
        command: &str,
    ) -> TestResult<NetworkAccess> {
        self.runs()
            .into_iter()
            .find(|(run, _)| run == command)
            .map(|(_, access)| access)
            .ok_or_else(|| format!("`{command}` did not run").into())
    }
}

impl Tracer for FakeTracer {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        let command: Vec<String> = request
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((command.join(" "), request.network.clone()));
        if let Some((clock, step)) = &self.clock {
            clock.advance(*step);
        }
        let mut accesses = Accesses::new();
        let mut first_reads = FirstReads::new();
        first_reads.note_at(&request.program, &accesses);
        accesses.record(request.program.clone(), AccessKind::Exec);
        Ok(RunResult {
            termination: Termination::Exited(0),
            output: CapturedOutput::empty(request.capture),
            tree: None,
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
        _stream: kizz_trace::OutputStream,
        _bytes: &[u8],
    ) -> io::Result<()> {
        Ok(())
    }
}

/// Prints nothing.
struct NoPrint;

impl PrintSink for NoPrint {
    fn print_line(
        &self,
        _line: &str,
    ) {
    }
}

/// A project with an executable `bin/tool` and a cache, each in a temporary
/// directory.
struct Fixture {
    /// The project directory.
    project: TempDir,
    /// The cache directory.
    cache: TempDir,
}

impl Fixture {
    /// A new fixture.
    fn new() -> TestResult<Self> {
        let fixture = Self {
            project: tempfile::tempdir()?,
            cache: tempfile::tempdir()?,
        };
        let tool = fixture.path("bin/tool");
        fs::create_dir_all(fixture.path("bin"))?;
        fs::write(&tool, "#!/bin/sh\n")?;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
        Ok(fixture)
    }

    /// The absolute path of `relative` in the project.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        self.project.path().join(relative)
    }

    /// Write the project's `kizz.md` with one task of target `ci` for each heading
    /// and program of `tasks`; each program inherits `PATH` first.
    fn kizz(
        &self,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut markdown = String::from("# Tasks\n");
        for (index, (heading, program)) in tasks.iter().enumerate() {
            let fence = format!("```starlark task-{index} tags=[ci]");
            let block = [fence.as_str(), "env.inherit(\"PATH\")", program, "```"].join("\n");
            write!(markdown, "\n## {heading}\n\n{block}\n")?;
        }
        fs::write(self.path("kizz.md"), markdown)?;
        Ok(())
    }

    /// One build of the tasks of target `ci` with `tracer` and the resolvers
    /// `lookups`, without system nameservers.
    fn build(
        &self,
        tracer: &FakeTracer,
        lookups: &dyn NameLookups,
    ) -> TestResult<BuildReport> {
        self.build_with_nameservers(tracer, lookups, &Vec::<IpAddr>::new())
    }

    /// One build of the tasks of target `ci` with `tracer`, the resolvers `lookups`
    /// and the system nameservers `nameservers`.
    fn build_with_nameservers(
        &self,
        tracer: &FakeTracer,
        lookups: &dyn NameLookups,
        nameservers: &dyn SystemNameservers,
    ) -> TestResult<BuildReport> {
        let pool = WorkerPool::new()?;
        let project = load(self.project.path(), &pool)?;
        let target: TargetExpr = "ci".parse()?;
        let mut tasks = Vec::new();
        for selected in target.select(&project.tasks) {
            tasks.push(TaskInfo::new(selected.task, &selected.selected)?);
        }
        let caller: BTreeMap<String, String> = [(
            "PATH".to_owned(),
            self.path("bin").to_string_lossy().into_owned(),
        )]
        .into();
        let store = Store::open(self.cache.path())?;
        let engine = Engine::new(tracer, &store, &NoEcho, Cancellation::new(), None, &pool)
            .with_name_lookups(lookups)
            .with_system_nameservers(nameservers);
        let report = build(&engine, &tasks, &[], None, &caller, &NoPrint, &NoEvents)?;
        drop(engine);
        store.close()?;
        Ok(report)
    }
}

/// The TTL of the fake's answers in the tests that do not look at it.
const TTL: Duration = Duration::from_secs(300);

/// The host name `text`.
fn name(text: &str) -> TestResult<HostName> {
    Ok(HostName::new(text)?)
}

/// The address `text`.
fn ip(text: &str) -> TestResult<IpAddr> {
    Ok(text.parse()?)
}

/// The entry for `protocol`, `address` and `port`.
fn entry(
    protocol: AllowedProtocol,
    address: &str,
    port: u16,
) -> TestResult<AllowEntry> {
    Ok(AllowEntry::host(ip(address)?, port, protocol))
}

/// The entry for `protocol`, the block `address/prefix` and `port`.
fn block(
    protocol: AllowedProtocol,
    address: &str,
    prefix: u8,
    port: u16,
) -> TestResult<AllowEntry> {
    Ok(AllowEntry {
        address: ip(address)?,
        prefix,
        port,
        protocol,
    })
}

/// The network access of an allow-list of `entries`.
fn allow(entries: Vec<AllowEntry>) -> NetworkAccess {
    NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new(entries))))
}

/// A resolver that knows `a.example` and `b.example`, each with an IPv4 and an
/// IPv6 address.
fn resolver() -> TestResult<Arc<FakeLookup>> {
    Ok(Arc::new(
        FakeLookup::new("fake")
            .answer(
                &name("a.example")?,
                [ip("192.0.2.1")?, ip("2001:db8::1")?],
                TTL,
            )
            .answer(
                &name("b.example")?,
                [ip("192.0.2.2")?, ip("2001:db8::2")?],
                TTL,
            ),
    ))
}

/// A step with a list that misses the cache gets exactly the addresses of its
/// names on the rule's port, for the rule's protocol, and the addresses of its IP
/// rules; a second step gets only its own addresses, although the cache then
/// knows both names; each name is looked up once.
#[test]
fn each_step_gets_only_its_own_addresses() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        (
            "First",
            "run(\"tool\", \"one\", network = [\"a.example\", \"TCP:10.0.0.1:22\"])",
        ),
        (
            "Second",
            "run(\"tool\", \"two\", network = [\"UDP:b.example:53\"])",
        ),
        (
            "Third",
            "run(\"tool\", \"three\", network = [\"a.example\", \"b.example\"])",
        ),
    ])?;
    let fake = resolver()?;
    let lookups: Vec<Arc<dyn NameLookup>> = vec![fake.clone()];
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        tracer.access("tool one")?,
        allow(vec![
            entry(AllowedProtocol::Any, "192.0.2.1", 443)?,
            entry(AllowedProtocol::Any, "2001:db8::1", 443)?,
            entry(AllowedProtocol::Tcp, "10.0.0.1", 22)?,
        ])
    );
    assert_eq!(
        tracer.access("tool two")?,
        allow(vec![
            entry(AllowedProtocol::Udp, "192.0.2.2", 53)?,
            entry(AllowedProtocol::Udp, "2001:db8::2", 53)?,
        ])
    );
    assert_eq!(
        tracer.access("tool three")?,
        allow(vec![
            entry(AllowedProtocol::Any, "192.0.2.1", 443)?,
            entry(AllowedProtocol::Any, "2001:db8::1", 443)?,
            entry(AllowedProtocol::Any, "192.0.2.2", 443)?,
            entry(AllowedProtocol::Any, "2001:db8::2", 443)?,
        ])
    );
    let asked: Vec<HostName> = fake.calls().into_iter().flatten().collect();
    assert_eq!(asked, [name("a.example")?, name("b.example")?]);
    Ok(())
}

/// System nameservers that count how often they are asked for.
struct CountedNameservers {
    /// The nameservers.
    servers: Vec<IpAddr>,
    /// How often they were asked for.
    asked: AtomicUsize,
}

impl SystemNameservers for CountedNameservers {
    fn nameservers(&self) -> Vec<IpAddr> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.servers.clone()
    }
}

/// Every list of rules, the empty one too, holds its own rules and nothing else:
/// no system nameserver gets port 53 unless a rule gives it, and a rule for port 53
/// keeps its entry; `network=False` and `network=True` are unchanged. Without DNS
/// endpoints the nameservers are never asked for, since only an endpoint uses them.
#[test]
fn no_list_gets_port_53_of_the_system_nameservers() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        ("Empty", "run(\"tool\", \"empty\", network = [])"),
        (
            "Other",
            "run(\"tool\", \"other\", network = [\"UDP:10.0.0.9:53\"])",
        ),
        ("Denied", "run(\"tool\", \"denied\", network = False)"),
        ("Open", "run(\"tool\", \"open\", network = True)"),
    ])?;
    let nameservers = CountedNameservers {
        servers: vec![ip("127.0.0.1")?, ip("::1")?],
        asked: AtomicUsize::new(0),
    };
    let lookups: Vec<Arc<dyn NameLookup>> = Vec::new();
    let tracer = FakeTracer::default();
    let report = fixture.build_with_nameservers(&tracer, &lookups, &nameservers)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.access("tool empty")?, allow(Vec::new()));
    assert_eq!(
        tracer.access("tool other")?,
        allow(vec![entry(AllowedProtocol::Udp, "10.0.0.9", 53)?])
    );
    assert_eq!(tracer.access("tool denied")?, NetworkAccess::Deny);
    assert_eq!(tracer.access("tool open")?, NetworkAccess::AllowAll);
    let NetworkAccess::Allow(list) = tracer.access("tool empty")? else {
        return Err("no allow-list".into());
    };
    for server in ["127.0.0.1:53", "[::1]:53"] {
        let at: std::net::SocketAddr = server.parse()?;
        assert!(
            !list.allows(CallKind::Send, Some(Protocol::Udp), at),
            "{server}"
        );
        assert!(
            !list.allows(CallKind::Connect, Some(Protocol::Tcp), at),
            "{server}"
        );
    }
    assert_eq!(nameservers.asked.load(Ordering::SeqCst), 0);
    Ok(())
}

/// Without system nameservers, a list of rules gets only its own rules too: no
/// DNS server is allowed unless a rule names it.
#[test]
fn without_nameservers_a_list_holds_only_its_rules() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[("Empty", "run(\"tool\", \"empty\", network = [])")])?;
    let lookups: Vec<Arc<dyn NameLookup>> = Vec::new();
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.access("tool empty")?, allow(Vec::new()));
    Ok(())
}

/// A step whose rules are only blocks and IP literals gets one entry for each
/// block, with its rule's protocol and port, and nothing for the system
/// nameservers, and asks no resolver: a block is never looked up.
#[test]
fn blocks_are_entries_and_are_never_looked_up() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[(
        "Blocks",
        "run(\"tool\", \"blocks\", network = [\"TCP:140.82.112.0/20:22\", \
         \"UDP:[2a0a:a440::/29]:443\", \"192.30.252.0/22\", \"10.0.0.1\"])",
    )])?;
    let fake = resolver()?;
    let lookups: Vec<Arc<dyn NameLookup>> = vec![fake.clone()];
    let tracer = FakeTracer::default();
    let nameservers = vec![ip("127.0.0.53")?];
    let report = fixture.build_with_nameservers(&tracer, &lookups, &nameservers)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        tracer.access("tool blocks")?,
        allow(vec![
            block(AllowedProtocol::Tcp, "140.82.112.0", 20, 22)?,
            block(AllowedProtocol::Udp, "2a0a:a440::", 29, 443)?,
            block(AllowedProtocol::Any, "192.30.252.0", 22, 443)?,
            entry(AllowedProtocol::Any, "10.0.0.1", 443)?,
        ])
    );
    assert_eq!(fake.calls(), Vec::<Vec<HostName>>::new());
    let NetworkAccess::Allow(list) = tracer.access("tool blocks")? else {
        return Err("no allow-list".into());
    };
    // The nameserver gets no port 53, and a block allows only its own port.
    let at = |text: &str| -> TestResult<std::net::SocketAddr> { Ok(text.parse()?) };
    assert!(!list.allows(CallKind::Send, Some(Protocol::Udp), at("127.0.0.53:53")?));
    assert!(list.allows(
        CallKind::Connect,
        Some(Protocol::Tcp),
        at("140.82.120.9:22")?
    ));
    assert!(!list.allows(
        CallKind::Connect,
        Some(Protocol::Tcp),
        at("140.82.120.9:53")?
    ));
    Ok(())
}

/// D33 with per-step scoping: two steps whose lists are different blocks each get
/// only their own block, so the list of either step denies the other's
/// addresses.
#[test]
fn each_step_gets_only_its_own_blocks() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        (
            "First",
            "run(\"tool\", \"first\", network = [\"TCP:10.1.0.0/16:22\"])",
        ),
        (
            "Second",
            "run(\"tool\", \"second\", network = [\"UDP:[2001:db8:2::/48]:53\"])",
        ),
    ])?;
    let lookups: Vec<Arc<dyn NameLookup>> = Vec::new();
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(
        tracer.access("tool first")?,
        allow(vec![block(AllowedProtocol::Tcp, "10.1.0.0", 16, 22)?])
    );
    assert_eq!(
        tracer.access("tool second")?,
        allow(vec![block(AllowedProtocol::Udp, "2001:db8:2::", 48, 53)?])
    );
    let at = |text: &str| -> TestResult<std::net::SocketAddr> { Ok(text.parse()?) };
    let (NetworkAccess::Allow(first), NetworkAccess::Allow(second)) =
        (tracer.access("tool first")?, tracer.access("tool second")?)
    else {
        return Err("no allow-list".into());
    };
    assert!(first.allows(CallKind::Connect, Some(Protocol::Tcp), at("10.1.2.3:22")?));
    assert!(!first.allows(
        CallKind::Send,
        Some(Protocol::Udp),
        at("[2001:db8:2::1]:53")?
    ));
    assert!(second.allows(
        CallKind::Send,
        Some(Protocol::Udp),
        at("[2001:db8:2::1]:53")?
    ));
    assert!(!second.allows(CallKind::Connect, Some(Protocol::Tcp), at("10.1.2.3:22")?));
    Ok(())
}

/// A step whose name no resolver resolved fails before its command starts, with a
/// message that names the name and the resolvers asked; one resolver that fails
/// beside one that answers leaves the name resolved.
#[test]
fn an_unresolved_name_fails_the_step_before_it_runs() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        (
            "Missing",
            "run(\"tool\", \"missing\", network = [\"a.example\", \"nowhere.example\"])",
        ),
        (
            "Found",
            "run(\"tool\", \"found\", network = [\"a.example\"])",
        ),
    ])?;
    let broken: Arc<dyn NameLookup> = Arc::new(FakeLookup::new("broken").fail(
        kizz_resolve::fake::FakeFailure::ServerFailure("refused".to_owned()),
    ));
    let lookups: Vec<Arc<dyn NameLookup>> = vec![broken, resolver()?];
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer, &lookups)?;
    assert!(
        matches!(report.outcome, BuildOutcome::Failed { .. }),
        "{:?}",
        report.outcome
    );
    assert!(
        tracer.runs().iter().all(|(run, _)| run != "tool missing"),
        "{:?}",
        tracer.runs()
    );
    assert_eq!(
        tracer.access("tool found")?,
        allow(vec![
            entry(AllowedProtocol::Any, "192.0.2.1", 443)?,
            entry(AllowedProtocol::Any, "2001:db8::1", 443)?,
        ])
    );
    let failed = report
        .passes
        .iter()
        .flat_map(|pass| &pass.tasks)
        .find(|task| task.task.heading.as_deref() == Some("Missing"))
        .ok_or("the task did not run")?;
    let message = failed
        .result
        .as_ref()
        .err()
        .ok_or("the task did not fail")?
        .to_string();
    assert!(
        message.contains("`nowhere.example`")
            && !message.contains("`a.example`")
            && message.contains("broken: the lookup of nowhere.example failed: refused")
            && message.contains("fake: nowhere.example has no address")
            && message.contains("(asked: broken, fake)"),
        "{message}"
    );
    Ok(())
}

/// A cache hit looks nothing up: the second build of a step with a list runs
/// nothing and asks no resolver.
#[test]
fn a_cache_hit_looks_nothing_up() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[("Net", "run(\"tool\", \"net\", network = [\"a.example\"])")])?;
    let tracer = FakeTracer::default();
    let first = resolver()?;
    let lookups: Vec<Arc<dyn NameLookup>> = vec![first.clone()];
    fixture.build(&tracer, &lookups)?;
    assert_eq!(first.calls().len(), 1);
    let runs = tracer.runs().len();

    let second = resolver()?;
    let lookups: Vec<Arc<dyn NameLookup>> = vec![second.clone()];
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.runs().len(), runs);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
    Ok(())
}

/// Two steps in one build, with the clock advanced between them past half the TTL:
/// the second step's name is looked up again, and its list is the union of the old
/// and the new addresses, while the first step's list, built before, holds the old
/// address only. A third step after the old address expired gets the new one alone.
/// The first list, read again after the build, is unchanged.
#[test]
fn a_refetch_between_steps_gives_the_union_and_leaves_earlier_lists() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        ("First", "run(\"tool\", \"one\", network = [\"a.example\"])"),
        (
            "Second",
            "run(\"tool\", \"two\", network = [\"a.example\"])",
        ),
        (
            "Third",
            "run(\"tool\", \"three\", network = [\"a.example\"])",
        ),
    ])?;
    let ttl = Duration::from_secs(100);
    let fake = Arc::new(
        FakeLookup::new("fake")
            .then_answer(&name("a.example")?, [ip("192.0.2.1")?], ttl)
            .then_answer(&name("a.example")?, [ip("192.0.2.2")?], ttl),
    );
    let clock = Arc::new(FakeClock::new());
    let lookups = ClockedLookups {
        lookups: vec![fake.clone()],
        clock: clock.clone(),
    };
    let tracer = FakeTracer {
        clock: Some((clock.clone(), Duration::from_secs(60))),
        ..FakeTracer::default()
    };
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    // Each run advanced the clock by 60 s: the first step's list was made at 0 s,
    // the second's at 60 s after a refetch, the third's at 120 s after another,
    // when the first address had expired; the fake repeats its last answer.
    assert_eq!(
        tracer.access("tool one")?,
        allow(vec![entry(AllowedProtocol::Any, "192.0.2.1", 443)?])
    );
    assert_eq!(
        tracer.access("tool two")?,
        allow(vec![
            entry(AllowedProtocol::Any, "192.0.2.1", 443)?,
            entry(AllowedProtocol::Any, "192.0.2.2", 443)?,
        ])
    );
    assert_eq!(
        tracer.access("tool three")?,
        allow(vec![entry(AllowedProtocol::Any, "192.0.2.2", 443)?])
    );
    assert_eq!(fake.calls().len(), 3);
    Ok(())
}

/// The live list of the run whose arguments are `command`.
fn live_list(
    tracer: &FakeTracer,
    command: &str,
) -> TestResult<Arc<LiveAllowList>> {
    match tracer.access(command)? {
        NetworkAccess::Allow(list) => Ok(list),
        other => Err(format!("`{command}` ran with {other:?}").into()),
    }
}

/// The socket address `text`.
fn at(text: &str) -> TestResult<std::net::SocketAddr> {
    Ok(text.parse()?)
}

/// A name that never goes through DNS: the list of a step whose rule names it
/// holds the loopback address that the resolver gave when the engine warmed it,
/// so the command connects to it without any lookup of its own.
#[test]
fn a_warmed_name_allows_its_address_without_a_query() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[(
        "Local",
        "run(\"tool\", \"local\", network = [\"TCP:name.test:8080\"])",
    )])?;
    let fake =
        Arc::new(FakeLookup::new("fake").answer(&name("name.test")?, [ip("127.0.0.1")?], TTL));
    let lookups: Vec<Arc<dyn NameLookup>> = vec![fake.clone()];
    let tracer = FakeTracer::default();
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let asked = fake.calls().len();
    assert_eq!(asked, 1);
    let list = live_list(&tracer, "tool local")?;
    assert_eq!(
        list.matches(
            CallKind::Connect,
            Some(Protocol::Tcp),
            at("127.0.0.1:8080")?
        ),
        Some(AllowMatch::Exact)
    );
    assert_eq!(list.names(ip("127.0.0.1")?), [Arc::from("name.test")]);
    assert_eq!(fake.calls().len(), asked);
    Ok(())
}

/// The fallback through the warm cache: an address that a later step's lookup of
/// a name that this step lists put into the cache after this step's command
/// started is allowed at the command's next call, with this step's protocol and
/// port and the name; an address of a name that this step does not list is not;
/// and a miss asks no resolver.
#[test]
fn a_miss_re_reads_the_cache_for_the_listed_names_only() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        (
            "First",
            "run(\"tool\", \"one\", network = [\"TCP:a.example:8443\"])",
        ),
        (
            "Second",
            "run(\"tool\", \"two\", network = [\"a.example\", \"b.example\"])",
        ),
    ])?;
    let ttl = Duration::from_secs(100);
    let fake = Arc::new(
        FakeLookup::new("fake")
            .then_answer(&name("a.example")?, [ip("192.0.2.1")?], ttl)
            .then_answer(&name("a.example")?, [ip("192.0.2.2")?], ttl)
            .answer(&name("b.example")?, [ip("198.51.100.1")?], ttl),
    );
    let clock = Arc::new(FakeClock::new());
    let lookups = ClockedLookups {
        lookups: vec![fake.clone()],
        clock: clock.clone(),
    };
    let tracer = FakeTracer {
        clock: Some((clock.clone(), Duration::from_secs(60))),
        ..FakeTracer::default()
    };
    let report = fixture.build(&tracer, &lookups)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    // The first list was made at 0 s with the first address; the second step
    // fetched `a.example` again at 60 s and looked `b.example` up. The clock is now
    // at 120 s: the first address has expired and the second has not.
    let first = live_list(&tracer, "tool one")?;
    assert_eq!(
        first.entries(),
        BTreeSet::from([entry(AllowedProtocol::Tcp, "192.0.2.1", 8443)?])
    );
    let asked = fake.calls();
    assert_eq!(
        first.matches(
            CallKind::Connect,
            Some(Protocol::Tcp),
            at("192.0.2.2:8443")?
        ),
        Some(AllowMatch::Exact)
    );
    assert_eq!(first.names(ip("192.0.2.2")?), [Arc::from("a.example")]);
    assert_eq!(
        first.matches(CallKind::Send, Some(Protocol::Udp), at("192.0.2.2:8443")?),
        None
    );
    assert_eq!(
        first.matches(CallKind::Connect, Some(Protocol::Tcp), at("192.0.2.2:443")?),
        None
    );
    assert_eq!(
        first.matches(
            CallKind::Connect,
            Some(Protocol::Tcp),
            at("198.51.100.1:8443")?
        ),
        None
    );
    assert_eq!(
        first.entries(),
        BTreeSet::from([
            entry(AllowedProtocol::Tcp, "192.0.2.1", 8443)?,
            entry(AllowedProtocol::Tcp, "192.0.2.2", 8443)?,
        ])
    );
    assert_eq!(fake.calls(), asked);
    Ok(())
}
