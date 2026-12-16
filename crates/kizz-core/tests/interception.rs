// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the engine's wiring of DNS interception: each traced command that
//! is about to run gets an endpoint of its own, opened with a fake endpoint
//! factory ([`FakeEndpointFactory`]) for the command's decider, in its request's
//! `dns`; the endpoint lives until the command's result is read; a cache hit, an
//! untraced command and an engine without a factory open none; `kizz execute`
//! intercepts as under `network=True`.
//!
//! The fake factory keeps a strong reference to each endpoint that it opened,
//! so the lifetime of an endpoint shows in its strong count, not in a drop: the
//! factory's reference alone is left once the request that held the command's
//! reference is gone.
//!
//! Each test writes a `kizz.md` into a temporary project directory, opens the store
//! in a temporary cache directory, and builds the tasks of target `ci` with one
//! [`Engine`]. The fake tracer runs nothing: while a command "runs" it asks the
//! request's redirect for the endpoint of the system nameserver, counts the
//! references to the endpoint that the factory opened last, and hands one
//! question to that endpoint's decider; it then reports a command that exited
//! with status 0 and touched only its program.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::OsString,
    fmt::Write as _,
    fs, io,
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use kizz_core::{
    BuildOutcome, BuildReport, Engine, ExecuteRequest, NoEvents, PrintSink, TargetExpr, TaskInfo,
    WorkerPool, build, execute, load,
};
use kizz_resolve::{
    AnsweredAddress, HostName, NameLookup, QueryTransport, Question, RecordType, RefusalReason,
    Verdict,
    fake::{FAKE_ENDPOINT_PORT, FakeEndpointFactory, FakeLookup},
};
use kizz_store::Store;
use kizz_trace::{
    AbsolutePath, AccessKind, Accesses, CallKind, Cancellation, CapturedOutput, EchoSink,
    ExtendedAttributes, FirstReads, MachineState, NetworkAccess, Protocol, RunRequest, RunResult,
    Termination, TraceError, Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The nameserver of the system in these tests.
const NAMESERVER: &str = "192.0.2.53";

/// A server that is neither a nameserver of the system nor an extra server.
const OTHER_SERVER: &str = "192.0.2.99";

/// The TTL of the fake resolver's answers.
const TTL: Duration = Duration::from_secs(300);

/// What the fake tracer saw while one command ran.
#[derive(Clone, Debug)]
struct Seen {
    /// The argument vector, joined with spaces.
    command: String,
    /// Whether the command was run traced.
    traced: bool,
    /// The endpoint that the request's redirect gave for UDP to the nameserver,
    /// or `None` when the request had no redirect or it gave none.
    endpoint: Option<SocketAddr>,
    /// The strong count of the endpoint that the factory opened last, without
    /// the count of the copy that reading it takes, or `None` when it opened none.
    references: Option<usize>,
    /// The number of endpoints that the factory had opened.
    opened: usize,
    /// The verdict for an A question for `a.example` sent to the nameserver,
    /// and for one sent to [`OTHER_SERVER`].
    verdicts: Option<(Verdict, Verdict)>,
    /// Whether the command's live list allowed `a.example`'s address after the
    /// questions, on TCP port 443.
    granted: bool,
}

/// A tracer that runs nothing and notes what each run saw of its endpoint.
struct FakeTracer<'f> {
    /// The factory whose endpoints the engine opens.
    factory: &'f FakeEndpointFactory,
    /// What each run saw.
    seen: Mutex<Vec<Seen>>,
}

impl<'f> FakeTracer<'f> {
    /// A tracer that looks at the endpoints of `factory`.
    const fn new(factory: &'f FakeEndpointFactory) -> Self {
        Self {
            factory,
            seen: Mutex::new(Vec::new()),
        }
    }

    /// What every run so far saw.
    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What the run of `command` saw.
    fn run_of(
        &self,
        command: &str,
    ) -> TestResult<Seen> {
        self.seen()
            .into_iter()
            .find(|seen| seen.command == command)
            .ok_or_else(|| format!("`{command}` did not run").into())
    }

    /// Note what the run of `request` sees, and report it ran.
    fn note(
        &self,
        request: &RunRequest,
        traced: bool,
    ) -> RunResult {
        let command: Vec<String> = request
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let nameserver = SocketAddr::new(ip(NAMESERVER), 53);
        let endpoint = request
            .dns
            .as_ref()
            .and_then(|dns| dns.endpoint(Protocol::Udp, nameserver));
        let opened = self.factory.opened();
        let newest = opened.last();
        // `opened` holds one more reference to each endpoint.
        let references = newest.map(|endpoint| Arc::strong_count(endpoint).saturating_sub(1));
        let verdicts = newest.map(|endpoint| {
            let question = Question::new("a.example", RecordType::A);
            let other = SocketAddr::new(ip(OTHER_SERVER), 53);
            (
                endpoint.query(nameserver, QueryTransport::Udp, &question),
                endpoint.query(other, QueryTransport::Udp, &question),
            )
        });
        let granted = match &request.network {
            NetworkAccess::Allow(live) => {
                live.allows(
                    CallKind::Connect,
                    Some(Protocol::Tcp),
                    SocketAddr::new(ip("192.0.2.1"), 443),
                )
            },
            NetworkAccess::Deny | NetworkAccess::AllowAll => false,
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                command: command.join(" "),
                traced,
                endpoint,
                references,
                opened: opened.len(),
                verdicts,
                granted,
            });
        let mut accesses = Accesses::new();
        let mut first_reads = FirstReads::new();
        first_reads.note_at(&request.program, &accesses);
        accesses.record(request.program.clone(), AccessKind::Exec);
        RunResult {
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
        }
    }
}

impl Tracer for FakeTracer<'_> {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Ok(self.note(request, true))
    }

    fn run_untraced(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Ok(self.note(request, false))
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

    /// One build of the tasks of target `ci` with `tracer`, whose engine opens
    /// endpoints with `factory` when it is given, and whose system nameserver is
    /// [`NAMESERVER`].
    fn build(
        &self,
        tracer: &FakeTracer<'_>,
        factory: Option<&FakeEndpointFactory>,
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
        let lookups: Vec<Arc<dyn NameLookup>> = vec![Arc::new(FakeLookup::new("fake").answer(
            &HostName::new("a.example")?,
            [ip("192.0.2.1")],
            TTL,
        ))];
        let nameservers = vec![ip(NAMESERVER)];
        let store = Store::open(self.cache.path())?;
        let engine = Engine::new(tracer, &store, &NoEcho, Cancellation::new(), None, &pool)
            .with_name_lookups(&lookups)
            .with_system_nameservers(&nameservers);
        let engine = match factory {
            Some(factory) => engine.with_dns_endpoints(factory, Vec::new()),
            None => engine,
        };
        let report = build(&engine, &tasks, &[], None, &caller, &NoPrint, &NoEvents)?;
        drop(engine);
        store.close()?;
        Ok(report)
    }
}

/// The address `text`; the tests give only valid ones.
fn ip(text: &str) -> IpAddr {
    text.parse().unwrap_or(IpAddr::from([0, 0, 0, 0]))
}

/// The fake endpoint's first address for an IPv4 server.
fn first_endpoint() -> SocketAddr {
    SocketAddr::new(ip("127.0.0.1"), FAKE_ENDPOINT_PORT)
}

/// What the one traced command of a build of `program` saw of its endpoint,
/// and the factory that opened the build's endpoints.
fn one_command(
    program: &str,
    command: &str,
) -> TestResult<(Seen, FakeEndpointFactory)> {
    let fixture = Fixture::new()?;
    fixture.kizz(&[("Only", program)])?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    let report = fixture.build(&tracer, Some(&factory))?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let seen = tracer.run_of(command)?;
    drop(tracer);
    Ok((seen, factory))
}

/// A traced command gets an endpoint, opened for a decider of its own step's
/// policy, which its request holds while it runs and which nothing else holds
/// once the build read its result; `network=False` refuses, `network=True`
/// forwards to the system nameserver only, and a list answers a listed name
/// from the cache whatever server is asked.
#[test]
fn a_traced_command_has_its_endpoint_while_it_runs() -> TestResult {
    let nameserver = SocketAddr::new(ip(NAMESERVER), 53);
    let (denied, denied_factory) = one_command("run(\"tool\", \"denied\")", "tool denied")?;
    let (open, open_factory) = one_command("run(\"tool\", \"open\", network = True)", "tool open")?;
    let (listed, listed_factory) = one_command(
        "run(\"tool\", \"listed\", network = [\"TCP:a.example:443\"])",
        "tool listed",
    )?;
    for seen in [&denied, &open, &listed] {
        assert!(seen.traced, "{seen:?}");
        assert_eq!(seen.endpoint, Some(first_endpoint()), "{seen:?}");
        assert_eq!(seen.opened, 1, "{seen:?}");
        // The factory's reference and the request's.
        assert_eq!(seen.references, Some(2), "{seen:?}");
    }
    let refused = Verdict::Refuse(RefusalReason::NetworkFalse);
    assert_eq!(denied.verdicts, Some((refused.clone(), refused)));
    assert_eq!(
        open.verdicts,
        Some((
            Verdict::Forward(nameserver),
            Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer),
        ))
    );
    let Some((Verdict::Answer(answered), Verdict::Answer(again))) = listed.verdicts.clone() else {
        panic!("a listed name is answered whatever server is asked: {listed:?}");
    };
    let addresses: Vec<IpAddr> = answered.iter().map(|answer| answer.address).collect();
    assert_eq!(addresses, vec![ip("192.0.2.1")]);
    assert_eq!(answered, again);
    assert!(
        answered
            .iter()
            .all(|answer: &AnsweredAddress| answer.ttl <= TTL)
    );
    assert!(
        listed.granted,
        "the answered address is allowed to the command"
    );

    // Once the build read the result, only the factory holds the endpoint.
    for factory in [denied_factory, open_factory, listed_factory] {
        let opened = factory.opened();
        assert_eq!(opened.len(), 1);
        for endpoint in &opened {
            assert_eq!(
                Arc::strong_count(endpoint),
                2,
                "the factory's and this copy's"
            );
        }
    }
    Ok(())
}

/// Each traced command of a build gets an endpoint of its own, and none is held
/// once the build ends.
#[test]
fn each_traced_command_gets_an_endpoint_of_its_own() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[
        ("Denied", "run(\"tool\", \"denied\")"),
        ("Open", "run(\"tool\", \"open\", network = True)"),
        (
            "Listed",
            "run(\"tool\", \"listed\", network = [\"TCP:a.example:443\"])",
        ),
    ])?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    let report = fixture.build(&tracer, Some(&factory))?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    assert_eq!(tracer.seen().len(), 3);
    let opened = factory.opened();
    assert_eq!(opened.len(), 3);
    for endpoint in &opened {
        assert_eq!(
            Arc::strong_count(endpoint),
            2,
            "the factory's and this copy's"
        );
    }
    Ok(())
}

/// The redirect gives no endpoint for a protocol other than UDP and TCP, and a
/// TCP call to the same server gets an endpoint of its own.
#[test]
fn only_udp_and_tcp_are_redirected() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[("Denied", "run(\"tool\", \"denied\")")])?;
    let factory = FakeEndpointFactory::new();
    let seen = Mutex::new(Vec::new());
    let tracer = Recording { seen: &seen };
    let pool = WorkerPool::new()?;
    let project = load(fixture.project.path(), &pool)?;
    let target: TargetExpr = "ci".parse()?;
    let mut tasks = Vec::new();
    for selected in target.select(&project.tasks) {
        tasks.push(TaskInfo::new(selected.task, &selected.selected)?);
    }
    let caller: BTreeMap<String, String> = [(
        "PATH".to_owned(),
        fixture.path("bin").to_string_lossy().into_owned(),
    )]
    .into();
    let store = Store::open(fixture.cache.path())?;
    let engine = Engine::new(&tracer, &store, &NoEcho, Cancellation::new(), None, &pool)
        .with_dns_endpoints(&factory, Vec::new());
    let report = build(&engine, &tasks, &[], None, &caller, &NoPrint, &NoEvents)?;
    drop(engine);
    store.close()?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let server = SocketAddr::new(ip(NAMESERVER), 53);
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(
        seen,
        vec![
            Some(SocketAddr::new(ip("127.0.0.1"), FAKE_ENDPOINT_PORT)),
            Some(SocketAddr::new(
                ip("127.0.0.1"),
                FAKE_ENDPOINT_PORT.saturating_add(1),
            )),
            None,
        ],
        "UDP, then TCP, to {server}, then another protocol"
    );
    Ok(())
}

/// A tracer that asks the request's redirect for UDP, TCP and another protocol
/// to the nameserver, in that order.
struct Recording<'s> {
    /// The answers of the redirect.
    seen: &'s Mutex<Vec<Option<SocketAddr>>>,
}

impl Tracer for Recording<'_> {
    fn run(
        &self,
        request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        let server = SocketAddr::new(ip(NAMESERVER), 53);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        for protocol in [Protocol::Udp, Protocol::Tcp, Protocol::Other(132)] {
            seen.push(
                request
                    .dns
                    .as_ref()
                    .and_then(|dns| dns.endpoint(protocol, server)),
            );
        }
        let mut accesses = Accesses::new();
        accesses.record(request.program.clone(), AccessKind::Exec);
        Ok(RunResult {
            termination: Termination::Exited(0),
            output: CapturedOutput::empty(request.capture),
            tree: None,
            accesses,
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

/// A cache hit opens no endpoint: the second build runs nothing and the factory
/// opens nothing more.
#[test]
fn a_cache_hit_opens_no_endpoint() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[(
        "Listed",
        "run(\"tool\", \"listed\", network = [\"TCP:a.example:443\"])",
    )])?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    assert_eq!(
        fixture.build(&tracer, Some(&factory))?.outcome,
        BuildOutcome::Succeeded
    );
    assert_eq!(factory.opened().len(), 1);
    assert_eq!(tracer.seen().len(), 1);

    assert_eq!(
        fixture.build(&tracer, Some(&factory))?.outcome,
        BuildOutcome::Succeeded
    );
    assert_eq!(tracer.seen().len(), 1, "the second build runs nothing");
    assert_eq!(factory.opened().len(), 1, "and opens no endpoint");
    Ok(())
}

/// An untraced command opens no endpoint and its request has no redirect.
#[test]
fn an_untraced_command_opens_no_endpoint() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[(
        "Untraced",
        "run(\"tool\", \"untraced\", network = True, untraced = True)",
    )])?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    let report = fixture.build(&tracer, Some(&factory))?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let seen = tracer.run_of("tool untraced")?;
    assert!(!seen.traced);
    assert_eq!(seen.endpoint, None);
    assert_eq!(seen.opened, 0);
    assert!(factory.opened().is_empty());
    Ok(())
}

/// An engine without a factory intercepts no DNS: no request has a redirect.
#[test]
fn an_engine_without_a_factory_intercepts_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.kizz(&[("Denied", "run(\"tool\", \"denied\")")])?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    let report = fixture.build(&tracer, None)?;
    assert_eq!(report.outcome, BuildOutcome::Succeeded);
    let seen = tracer.run_of("tool denied")?;
    assert!(seen.traced);
    assert_eq!(seen.endpoint, None);
    assert!(factory.opened().is_empty());
    Ok(())
}

/// `kizz execute` opens one endpoint for its command, as under `network=True`
/// with the given nameservers and no extra server, which lives until its result
/// is read; without a factory it intercepts nothing.
#[test]
fn execute_intercepts_as_network_true() -> TestResult {
    let fixture = Fixture::new()?;
    let factory = FakeEndpointFactory::new();
    let tracer = FakeTracer::new(&factory);
    let request = ExecuteRequest {
        args: vec![OsString::from("tool"), OsString::from("executed")],
        env: [(OsString::from("PATH"), fixture.path("bin").into_os_string())].into(),
        cwd: AbsolutePath::new(fixture.project.path())?,
        refused_sockets: BTreeSet::new(),
    };
    let executed = execute(
        &tracer,
        request.clone(),
        &Cancellation::new(),
        Some((&factory, vec![ip(NAMESERVER)])),
    );
    assert_eq!(executed.status, 0);
    let seen = tracer.run_of("tool executed")?;
    assert_eq!(seen.endpoint, Some(first_endpoint()));
    assert_eq!(seen.references, Some(2));
    assert_eq!(
        seen.verdicts,
        Some((
            Verdict::Forward(SocketAddr::new(ip(NAMESERVER), 53)),
            Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer),
        ))
    );
    let opened = factory.opened();
    assert_eq!(opened.len(), 1);
    assert!(
        opened
            .iter()
            .all(|endpoint| Arc::strong_count(endpoint) == 2)
    );

    let without = FakeEndpointFactory::new();
    let quiet = FakeTracer::new(&without);
    let executed = execute(&quiet, request, &Cancellation::new(), None);
    assert_eq!(executed.status, 0);
    assert_eq!(quiet.run_of("tool executed")?.endpoint, None);
    assert!(without.opened().is_empty());
    Ok(())
}
