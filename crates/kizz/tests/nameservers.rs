// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the port 53 allowance for the system's nameservers, with the real
//! Linux tracer: an engine told that the nameserver is `127.0.0.1` lets every list
//! of rules, the empty one too, send to and connect to `127.0.0.1:53` over UDP and
//! TCP, and nothing else; `network=False` gets no allowance; any other DNS server,
//! such as one that `--dns-server` names, needs a rule.
//!
//! Each test writes a `kizz.md` into a temporary project directory, opens the store
//! in a temporary cache directory, and builds the one task of target `ci` with an
//! [`Engine`] whose nameservers the test gives, so no test reads the machine's
//! resolver configuration. The commands are `bash` writes to `/dev/udp` and
//! `/dev/tcp` on loopback addresses; a send to port 53 needs no listener, and a
//! connect that the kernel refuses is no denial.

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
    net::IpAddr,
};

use kizz_core::{
    Engine, NoEvents, PrintSink, StepDenial, TargetExpr, TaskInfo, WorkerPool, build, load,
};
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

/// The denial of a build of one task whose step runs `bash -c script` under
/// `network`, the text of the `network` argument, with the system nameservers
/// `nameservers`, or `None` when the tracer denied nothing.
fn denial(
    script: &str,
    network: &str,
    nameservers: &[&str],
) -> TestResult<Option<StepDenial>> {
    let project = TempDir::new()?;
    let cache = TempDir::new()?;
    let markdown = format!(
        "# Tasks\n\n## Probe\n\n```starlark probe tags=[ci]\nenv.inherit(\"PATH\")\nrun(\"bash\", \
         \"-c\", \"{script}; true\", network = {network})\n```\n"
    );
    fs::write(project.path().join("kizz.md"), markdown)?;
    let nameservers = nameservers
        .iter()
        .map(|text| text.parse())
        .collect::<Result<Vec<IpAddr>, _>>()?;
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
    let engine = Engine::new(&tracer, &store, &NoEcho, Cancellation::new(), None, &pool)
        .with_system_nameservers(&nameservers);
    build(&engine, &tasks, &[], None, &caller, &NoPrint, &NoEvents)?;
    let denial = engine.denial().cloned();
    drop(engine);
    store.close()?;
    Ok(denial)
}

/// Whether the tests accept a socket that the tracer could not inspect: only when
/// [`SKIP_VARIABLE`] is `1`.
fn skip_mode() -> bool {
    std::env::var_os(SKIP_VARIABLE).as_deref() == Some(OsStr::new("1"))
}

/// Check that a run of `script` under `network` with the nameserver `127.0.0.1` is
/// not denied. A denial of a socket that the tracer could not inspect is accepted,
/// with a notice, only in skip mode.
fn assert_allowed(
    script: &str,
    network: &str,
) -> TestResult {
    let Some(denial) = denial(script, network, &["127.0.0.1"])? else {
        return Ok(());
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
        return Ok(());
    }
    Err(format!("`{script}` under {network} was denied: {denial}").into())
}

/// Check that a run of `script` under `network` with the nameserver `127.0.0.1` is
/// denied by a call to `destination`.
fn assert_denied(
    script: &str,
    network: &str,
    destination: &str,
) -> TestResult {
    let denial = denial(script, network, &["127.0.0.1"])?
        .ok_or_else(|| format!("`{script}` under {network} was not denied"))?;
    assert_eq!(
        denial.denial.destination,
        Some(destination.parse()?),
        "{denial}"
    );
    Ok(())
}

/// Under an empty list, a UDP send and a TCP connect to the nameserver's port 53
/// are not denied.
#[test]
fn the_nameserver_port_53_is_allowed_under_an_empty_list() -> TestResult {
    assert_allowed("echo query > /dev/udp/127.0.0.1/53", "[]")?;
    assert_allowed("exec 3<>/dev/tcp/127.0.0.1/53", "[]")?;
    Ok(())
}

/// Under an empty list, another server's port 53 and another port of the
/// nameserver are denied.
#[test]
fn another_server_or_port_is_denied_under_an_empty_list() -> TestResult {
    assert_denied("echo query > /dev/udp/127.0.0.2/53", "[]", "127.0.0.2:53")?;
    assert_denied(
        "echo query > /dev/udp/127.0.0.1/5353",
        "[]",
        "127.0.0.1:5353",
    )?;
    Ok(())
}

/// Under `network=False`, the nameserver's port 53 is denied like everything else.
#[test]
fn the_nameserver_is_denied_under_false() -> TestResult {
    assert_denied(
        "echo query > /dev/udp/127.0.0.1/53",
        "False",
        "127.0.0.1:53",
    )?;
    assert_denied("exec 3<>/dev/tcp/127.0.0.1/53", "False", "127.0.0.1:53")?;
    assert_denied(
        "echo query > /dev/udp/127.0.0.2/53",
        "False",
        "127.0.0.2:53",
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
    )?;
    Ok(())
}
