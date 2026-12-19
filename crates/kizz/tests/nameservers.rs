// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of DNS without the port 53 allowance, with the real Linux tracer: an
//! engine told that the nameserver is `127.0.0.1` gives no list of rules port 53
//! of it. Without a DNS redirect in the request, which only a test can ask for, a
//! UDP send to the nameserver's port 53 under an empty list is denied like any
//! other call; with the redirect of a fake DNS endpoint, the same send goes to the
//! endpoint, under an empty list and under `network=False`. An explicit rule for
//! port 53 still allows its server, and a UDP `connect` probe of the nameserver's
//! address on port 0 follows the probe rule from the rules alone.
//!
//! Each test writes a `kizz.md` into a temporary project directory, opens the store
//! in a temporary cache directory, and builds the one task of target `ci` with an
//! [`Engine`] whose nameservers the test gives, so no test reads the machine's
//! resolver configuration. The commands are `bash` writes to `/dev/udp` and
//! `/dev/tcp` on loopback addresses; a send needs no listener, a connect that the
//! kernel refuses is no denial, and the fake endpoint opens no socket.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    collections::BTreeMap,
    error::Error,
    ffi::OsStr,
    fs,
    io::{self, Write as _},
    net::{IpAddr, SocketAddr},
};

use kizz_core::{
    Engine, NoEvents, PrintSink, StepDenial, TargetExpr, TaskInfo, WorkerPool, build, load,
};
use kizz_resolve::{QueryTransport, fake::FakeEndpointFactory};
use kizz_store::Store;
use kizz_trace::{Cancellation, DenialReason, EchoSink};
use kizz_trace_linux::LinuxTracer;
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` that the task gives its commands.
const PATH: &str = "/usr/bin:/bin";

/// The variable that, set to `1`, lets a test accept a denial of a socket that the
/// tracer could not inspect, as when a seccomp filter installed before kizz's own
/// refuses `pidfd_getfd`.
const SKIP_VARIABLE: &str = "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS";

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

/// What a build of one task did, whose step runs `bash -c script` under
/// `network`, the text of the `network` argument, with the system nameserver
/// `127.0.0.1`: its denial, or `None` when the tracer denied nothing, and, when
/// the engine redirected DNS to fake endpoints, each pair of transport and
/// original server that the command's endpoint gave an address for.
struct Outcome {
    /// The denial, if any.
    denial: Option<StepDenial>,
    /// The pairs that the endpoint redirected.
    redirected: Vec<(QueryTransport, SocketAddr)>,
}

/// The outcome of a build of `script` under `network`, with the DNS redirect of a
/// fake endpoint when `redirect` is true, and with no redirect in the request
/// otherwise.
fn run(
    script: &str,
    network: &str,
    redirect: bool,
) -> TestResult<Outcome> {
    let project = TempDir::new()?;
    let cache = TempDir::new()?;
    let markdown = format!(
        "# Tasks\n\n## Probe\n\n```starlark probe tags=[ci]\nenv.inherit(\"PATH\")\nrun(\"bash\", \
         \"-c\", \"{script}; true\", network = {network}, inline_shell_reason = \"nameservers test: the \
         shell script is the step under test\")\n```\n"
    );
    fs::write(project.path().join("kizz.md"), markdown)?;
    let nameservers: Vec<IpAddr> = vec!["127.0.0.1".parse()?];
    let pool = WorkerPool::new()?;
    let loaded = load(project.path(), &pool)?;
    let target: TargetExpr = "ci".parse()?;
    let mut tasks = Vec::new();
    for selected in target.select(&loaded.tasks) {
        tasks.push(TaskInfo::new(selected.task, &selected.selected)?);
    }
    let caller: BTreeMap<String, String> = [("PATH".to_owned(), PATH.to_owned())].into();
    let store = Store::open(cache.path())?;
    let tracer = LinuxTracer::new();
    let endpoints = FakeEndpointFactory::new();
    let mut engine = Engine::new(&tracer, &store, &NoEcho, Cancellation::new(), None, &pool)
        .with_system_nameservers(&nameservers);
    if redirect {
        engine = engine.with_dns_endpoints(&endpoints, Vec::new());
    }
    build(&engine, &tasks, &[], None, &caller, &NoPrint, &NoEvents)?;
    let denial = engine.denial().cloned();
    drop(engine);
    store.close()?;
    let redirected = endpoints
        .opened()
        .iter()
        .flat_map(|endpoint| endpoint.redirects().into_keys())
        .collect();
    Ok(Outcome { denial, redirected })
}

/// Whether the tests accept a socket that the tracer could not inspect: only when
/// [`SKIP_VARIABLE`] is `1`.
fn skip_mode() -> bool {
    std::env::var_os(SKIP_VARIABLE).as_deref() == Some(OsStr::new("1"))
}

/// Check that a run of `script` under `network` is not denied. A denial of a
/// socket that the tracer could not inspect is accepted, with a notice, only in
/// skip mode; then `None` says that the run tells nothing more.
fn assert_allowed(
    script: &str,
    network: &str,
    redirect: bool,
) -> TestResult<Option<Outcome>> {
    let outcome = run(script, network, redirect)?;
    let Some(denial) = &outcome.denial else {
        return Ok(Some(outcome));
    };
    if matches!(
        denial.denial.reason,
        DenialReason::UninspectableSocket { .. }
    ) && skip_mode()
    {
        writeln!(
            io::stderr(),
            "NOTICE: `{script}` was denied because its socket could not be inspected, as when a \
             seccomp filter installed before kizz's own refuses `pidfd_getfd`, so {SKIP_VARIABLE}=1 \
             skipped its check"
        )?;
        return Ok(None);
    }
    Err(format!("`{script}` under {network} was denied: {denial}").into())
}

/// Check that a run of `script` under `network`, without a DNS redirect, is
/// denied by a call to `destination`.
fn assert_denied(
    script: &str,
    network: &str,
    destination: &str,
) -> TestResult {
    let denial = run(script, network, false)?
        .denial
        .ok_or_else(|| format!("`{script}` under {network} was not denied"))?;
    assert_eq!(
        denial.denial.destination,
        Some(destination.parse()?),
        "{denial}"
    );
    Ok(())
}

/// Without a DNS redirect, an empty list allows no port 53 of the nameserver: a
/// UDP send and a TCP connect to it are denied, as are another server's port 53
/// and another port of the nameserver.
#[test]
fn the_nameserver_port_53_is_denied_without_a_redirect() -> TestResult {
    assert_denied("echo query > /dev/udp/127.0.0.1/53", "[]", "127.0.0.1:53")?;
    assert_denied("exec 3<>/dev/tcp/127.0.0.1/53", "[]", "127.0.0.1:53")?;
    assert_denied("echo query > /dev/udp/127.0.0.2/53", "[]", "127.0.0.2:53")?;
    assert_denied(
        "echo query > /dev/udp/127.0.0.1/5353",
        "[]",
        "127.0.0.1:5353",
    )?;
    Ok(())
}

/// With the DNS redirect, a UDP send to the nameserver's port 53 goes to the
/// command's endpoint and is not denied, under an empty list and under
/// `network=False`.
#[test]
fn the_nameserver_port_53_reaches_the_endpoint_with_a_redirect() -> TestResult {
    let server: SocketAddr = "127.0.0.1:53".parse()?;
    for network in ["[]", "False"] {
        let Some(outcome) = assert_allowed("echo query > /dev/udp/127.0.0.1/53", network, true)?
        else {
            continue;
        };
        assert_eq!(
            outcome.redirected,
            vec![(QueryTransport::Udp, server)],
            "{network}"
        );
    }
    Ok(())
}

/// A UDP `connect` probe of the nameserver's address, which sends nothing,
/// follows the probe rule from the rules alone: port 0 is allowed for any address,
/// under an empty list as under a rule of another protocol; without a redirect,
/// port 53 is a probe only when a rule, here of TCP, gives that address and port.
#[test]
fn a_probe_of_the_nameserver_follows_the_rules_alone() -> TestResult {
    assert_denied("exec 3<>/dev/udp/127.0.0.1/53", "[]", "127.0.0.1:53")?;
    assert_allowed(
        "exec 3<>/dev/udp/127.0.0.1/53",
        "[\"TCP:127.0.0.1:53\"]",
        false,
    )?;
    assert_allowed("exec 3<>/dev/udp/127.0.0.1/0", "[]", false)?;
    assert_allowed(
        "exec 3<>/dev/udp/127.0.0.1/0",
        "[\"TCP:127.0.0.1:22\"]",
        false,
    )?;
    Ok(())
}

/// A DNS server that is not a nameserver of the system, as one that `--dns-server`
/// names, is denied to a command unless a rule names it.
#[test]
fn another_dns_server_needs_a_rule() -> TestResult {
    assert_denied(
        "echo query > /dev/udp/127.0.0.3/53",
        "[\"TCP:127.0.0.1:22\"]",
        "127.0.0.3:53",
    )?;
    assert_allowed(
        "echo query > /dev/udp/127.0.0.3/53",
        "[\"UDP:127.0.0.3:53\"]",
        false,
    )?;
    Ok(())
}
