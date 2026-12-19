// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the default-deny network policy of `kizz build`, which
//! run the built binary with the real Linux tracer on fixture projects: a UDP
//! datagram of a step without `network` stops the build, a command with
//! `untraced = True` is not checked, and a cache hit of a step runs nothing, so
//! nothing is checked or denied. Lists of rules: blocks, an allowed step and a
//! later denied one in one build, two steps that are each denied the other's
//! destination, and, through `KIZZ_TEST_RESOLV_CONF`, host names that a DNS
//! server of the test resolves. DNS
//! interception: a helper's glibc `getaddrinfo` of a listed name is answered by
//! the command's endpoint, and a cache hit opens none; under `network=False` the
//! lookup fails without stopping the build; under `network=True` a query is
//! forwarded only to the nameserver of `resolv.conf`; and `kizz why` shows the
//! names that a step looked up, the name of each connection, and the count of
//! the lookups past the cap. The observation reports of `kizz run --output` and
//! `kizz execute --output` show the same names, the name of a connection and of
//! a denial, the count past the cap, and the soft refusal of port 853.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an environment that holds only
//! `KIZZ_CACHE_DIR`, `PATH` and `KIZZ_TEST_RESOLV_CONF`. That variable names the
//! project's `resolv.conf`, which by default names only the loopback nameserver
//! `127.0.0.1` at a port where nothing listens ([`UNUSED_PORT`]), and which a test
//! of names or of DNS rewrites. Every address that a packet
//! reaches is on the loopback interface: a query to another server goes to the
//! command's endpoint on loopback instead. No test reads the machine's resolver
//! configuration: the `getaddrinfo` helper binds the project's `resolv.conf` and
//! `nsswitch.conf` over those of `/etc` in a mount namespace of its own.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "test code: the tests assert"
)]

use std::{
    error::Error,
    ffi::CString,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    mem,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The port of the default test resolver configuration, where nothing listens.
const UNUSED_PORT: u16 = 1;

/// What one run of `kizz` produced.
#[derive(Debug)]
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output, with invalid UTF-8 replaced.
    stdout: String,
    /// Standard error, with invalid UTF-8 replaced.
    stderr: String,
}

/// A project and a cache, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

impl Project {
    /// An empty project, apart from its default `resolv.conf`, and an empty cache.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let project = Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        };
        project.resolv_conf(&["127.0.0.1"], UNUSED_PORT)?;
        Ok(project)
    }

    /// Write the `kizz.md` of the project with one task of target `ci` for each
    /// heading and body of `tasks`, in order; each body follows
    /// `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for (heading, body) in tasks {
            writeln!(
                content,
                "# {heading}\n\n```starlark {heading} tags=[ci]\nenv.inherit(\"PATH\")\n{body}\n```\n"
            )?;
        }
        fs::write(self.root.join("kizz.md"), content)?;
        Ok(())
    }

    /// Run `kizz --color never --no-banner build ci` in the project.
    fn build(&self) -> TestResult<Run> {
        self.build_with(&[])
    }

    /// Run `kizz --color never --no-banner build ci` in the project, with the
    /// variables `variables` besides `KIZZ_CACHE_DIR`, `PATH` and the default
    /// `KIZZ_TEST_RESOLV_CONF`, which `variables` may replace.
    fn build_with(
        &self,
        variables: &[(&str, &str)],
    ) -> TestResult<Run> {
        self.kizz(&["build", "ci"], variables)
    }

    /// Run `kizz --color never --no-banner` with `args` in the project, with the
    /// variables `variables` besides `KIZZ_CACHE_DIR`, `PATH` and the default
    /// `KIZZ_TEST_RESOLV_CONF`, which `variables` may replace.
    fn kizz(
        &self,
        args: &[&str],
        variables: &[(&str, &str)],
    ) -> TestResult<Run> {
        let default_resolv_conf =
            format!("{UNUSED_PORT}:{}", self.root.join("resolv.conf").display());
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner"])
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .env("KIZZ_TEST_RESOLV_CONF", default_resolv_conf)
            .envs(variables.iter().copied())
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Write the file `resolv.conf` of the project, naming the nameservers
    /// `nameservers`, and give the value of `KIZZ_TEST_RESOLV_CONF` that makes kizz
    /// ask them at `port`.
    fn resolv_conf(
        &self,
        nameservers: &[&str],
        port: u16,
    ) -> TestResult<String> {
        let file = self.root.join("resolv.conf");
        let mut text = String::new();
        for server in nameservers {
            writeln!(text, "nameserver {server}")?;
        }
        fs::write(&file, text)?;
        Ok(format!("{port}:{}", file.display()))
    }
}

/// A loopback TCP listener that never blocks, and its port.
fn tcp_listener() -> TestResult<(TcpListener, u16)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Whether `listener` has a connection waiting, which it accepts.
fn accepted(listener: &TcpListener) -> TestResult<bool> {
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A step without `network` that sends a UDP datagram to a loopback receiver
/// stops the build: the receiver gets nothing, the next task never runs, the
/// failure names the denial and the rules, and the exit status is 1.
#[test]
fn a_udp_datagram_with_network_unset_stops_the_build() -> TestResult {
    let project = Project::new()?;
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    receiver.set_nonblocking(true)?;
    let port = receiver.local_addr()?.port();
    project.kizz_md(&[
        (
            "Send",
            &format!(
                "run(\"bash\", \"-c\", \"echo datagram > /dev/udp/127.0.0.1/{port}\", \
                 inline_shell_reason = \"network test: the shell script is the step under test or the \
                 simplest stand-in for one\")"
            ),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \
                    \"network test: the shell script is the step under test or the simplest stand-in for \
                    one\")"),
    ])?;

    let run = project.build()?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout.contains(&format!(
            "network call denied: connect to UDP 127.0.0.1:{port}"
        )) && run
            .stdout
            .contains("the step's network rules: network=False"),
        "{run:?}"
    );
    assert!(
        support::final_line(&run.stdout).starts_with("build failed: 2 tasks, 1 failed"),
        "{run:?}"
    );
    assert!(!project.root.join("marker.txt").exists(), "{run:?}");
    let mut buffer = [0_u8; 64];
    assert!(
        run.stderr.contains("stopped at a denied network call"),
        "{run:?}"
    );
    assert!(
        matches!(receiver.recv(&mut buffer), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "the receiver got a datagram: {run:?}"
    );
    Ok(())
}

/// A command with `untraced = True` and `network` unset is not checked: its
/// connection reaches the loopback listener and the build succeeds.
#[test]
fn an_untraced_command_with_network_unset_connects() -> TestResult {
    let project = Project::new()?;
    let (listener, port) = tcp_listener()?;
    project.kizz_md(&[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", untraced = True, \
             expect = [0], inline_shell_reason = \"network test: the shell script is the step under \
             test or the simplest stand-in for one\")"
        ),
    )])?;

    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("denied"), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// D16: a step that connected with `network = True` is a cache hit once its
/// `network` is `False`, since `network` is in no step key; the hit runs
/// nothing, so nothing connects, and nothing is checked or denied. The task's
/// source stays the same, since it is part of the key: `network` is whether the
/// file `allow.txt` exists, which the test removes before the second build.
#[test]
fn a_cache_hit_of_a_step_is_not_checked_or_denied() -> TestResult {
    let project = Project::new()?;
    let (listener, port) = tcp_listener()?;
    let allow = project.root.join("allow.txt");
    fs::write(&allow, "")?;
    project.kizz_md(&[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = \
             fs.exists(\"allow.txt\"), expect = [0], inline_shell_reason = \"network test: the shell \
             script is the step under test or the simplest stand-in for one\")"
        ),
    )])?;
    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(accepted(&listener)?, "no connection: {first:?}");

    fs::remove_file(&allow)?;
    let hit = project.build()?;
    assert_eq!(hit.status, Some(0), "{hit:?}");
    assert!(!hit.stdout.contains("denied"), "{hit:?}");
    assert_eq!(
        support::final_line(&hit.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{hit:?}"
    );
    assert!(!accepted(&listener)?, "the hit connected: {hit:?}");
    Ok(())
}

/// Whether a build `run` failed only because the tracer could not inspect the
/// socket, as when a seccomp filter installed before kizz's own refuses
/// `pidfd_getfd`, and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, which then skips
/// the test with a notice.
fn skipped_uninspectable(run: &Run) -> TestResult<bool> {
    let skip =
        std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
    if skip && run.status != Some(0) && run.stdout.contains("socket not inspected") {
        writeln!(
            io::stderr(),
            "NOTICE: the tracer could not inspect the socket, as when a seccomp filter \
             installed before kizz's own refuses `pidfd_getfd`, so \
             KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1 skipped the test"
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// A step whose list holds only a block that holds its destination,
/// `TCP:127.0.0.0/8:<port>`, connects to the loopback listener; a step whose
/// block does not hold it, `TCP:10.0.0.0/8:<port>`, is denied, reaches nothing,
/// and the failure names the block among the rules; `TCP:[::1/128]:<port>`
/// allows a connect to `::1`.
#[test]
fn a_block_rule_allows_only_the_addresses_in_it() -> TestResult {
    let (listener, port) = tcp_listener()?;
    let connect = |rule: &str| -> TestResult<Run> {
        let project = Project::new()?;
        project.kizz_md(&[(
            "Connect",
            &format!(
                "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = \
                 [\"{rule}\"], expect = [0], inline_shell_reason = \"network test: the shell script is \
                 the step under test or the simplest stand-in for one\")"
            ),
        )])?;
        project.build()
    };

    let inside = connect(&format!("TCP:127.0.0.0/8:{port}"))?;
    if skipped_uninspectable(&inside)? {
        return Ok(());
    }
    assert_eq!(inside.status, Some(0), "{inside:?}");
    assert!(!inside.stdout.contains("denied"), "{inside:?}");
    assert!(accepted(&listener)?, "no connection: {inside:?}");

    let outside = connect(&format!("tcp:10.0.0.0/8:{port}"))?;
    assert_eq!(outside.status, Some(1), "{outside:?}");
    assert!(
        outside.stdout.contains("network call denied: connect to ")
            && outside.stdout.contains(&format!("127.0.0.1:{port}"))
            && outside.stdout.contains(&format!(
                "the step's network rules: network=[\"TCP:10.0.0.0/8:{port}\"]"
            )),
        "{outside:?}"
    );
    assert!(
        !accepted(&listener)?,
        "the denied step connected: {outside:?}"
    );

    let Ok(listener) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
        writeln!(io::stderr(), "NOTICE: cannot listen on ::1, skipped")?;
        return Ok(());
    };
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let project = Project::new()?;
    project.kizz_md(&[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/::1/{port}\", network = \
             [\"TCP:[::1/128]:{port}\"], expect = [0], inline_shell_reason = \"network test: the shell \
             script is the step under test or the simplest stand-in for one\")"
        ),
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// A connect over TCP to `127.0.0.1:<port>` by `bash`, under the `network`
/// argument `network`, which must succeed.
fn connect_step(
    port: u16,
    network: &str,
) -> String {
    format!(
        "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = {network}, \
         expect = [0], inline_shell_reason = \"network test: the shell script is the step under test or \
         the simplest stand-in for one\")"
    )
}

/// Check that `run` failed with a denial of a TCP connect to `127.0.0.1:<port>`
/// under the rules `rules`, as the report shows them.
fn assert_denied_connect(
    run: &Run,
    port: u16,
    rules: &str,
) {
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout.contains(&format!(
            "network call denied: connect to TCP 127.0.0.1:{port}"
        )) && run
            .stdout
            .contains(&format!("the step's network rules: network={rules}")),
        "{run:?}"
    );
}

/// D32: in one task, a step whose rule allows its connect reaches the listener,
/// and the later step of the same build, whose connect goes to a port that its
/// rule does not name, is denied: the build stops, the next task never runs and
/// the second listener gets nothing.
#[test]
fn an_allowed_step_and_a_later_denied_step_in_one_build() -> TestResult {
    let project = Project::new()?;
    let (allowed, allowed_port) = tcp_listener()?;
    let (refused, refused_port) = tcp_listener()?;
    let rules = format!("[\"TCP:127.0.0.1:{allowed_port}\"]");
    project.kizz_md(&[
        (
            "Connect",
            &format!(
                "{}\n{}",
                connect_step(allowed_port, &rules),
                connect_step(refused_port, &rules)
            ),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \
                    \"network test: the shell script is the step under test or the simplest stand-in for \
                    one\")"),
    ])?;

    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert!(
        accepted(&allowed)?,
        "the allowed step did not connect: {run:?}"
    );
    assert_denied_connect(
        &run,
        refused_port,
        &format!("[\"TCP:127.0.0.1:{allowed_port}\"]"),
    );
    assert!(!accepted(&refused)?, "the denied step connected: {run:?}");
    assert!(!project.root.join("marker.txt").exists(), "{run:?}");
    Ok(())
}

/// D32, per-step scoping: two steps with different lists each reach their own
/// listener in one build, and a step with either list is denied the other's
/// destination, also right after a step whose list allows that destination
/// reached it in the same build.
#[test]
fn each_step_is_denied_the_destination_of_the_other() -> TestResult {
    let (first, first_port) = tcp_listener()?;
    let (second, second_port) = tcp_listener()?;
    let first_rules = format!("[\"TCP:127.0.0.1:{first_port}\"]");
    let second_rules = format!("[\"TCP:127.0.0.1:{second_port}\"]");

    let both = Project::new()?;
    both.kizz_md(&[(
        "Both",
        &format!(
            "{}\n{}",
            connect_step(first_port, &first_rules),
            connect_step(second_port, &second_rules)
        ),
    )])?;
    let run = both.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&first)? && accepted(&second)?, "{run:?}");

    for (rules, ran, port, listener) in [
        (&first_rules, &second_rules, second_port, &second),
        (&second_rules, &first_rules, first_port, &first),
    ] {
        let project = Project::new()?;
        // The second command differs from the first, so that it is a step of its own.
        let denied = connect_step(port, rules).replacen("exec 3", "true; exec 3", 1);
        project.kizz_md(&[("Swapped", &format!("{}\n{denied}", connect_step(port, ran)))])?;
        let run = project.build()?;
        assert_denied_connect(&run, port, rules);
        assert!(
            accepted(listener)?,
            "the allowed step did not connect: {run:?}"
        );
        assert!(!accepted(listener)?, "the denied step connected: {run:?}");
    }
    Ok(())
}

/// The answer of the test's DNS server to the query `query`: the address
/// 127.0.0.1 for an A query of `svc.kizz.test`, no record for its AAAA query, and
/// `NXDOMAIN` for every other name; `None` for what is no query.
fn dns_answer(query: &[u8]) -> Option<Vec<u8>> {
    let id = query.get(..2)?;
    let mut end: usize = 12;
    let mut labels = Vec::new();
    loop {
        let length = usize::from(*query.get(end)?);
        end = end.checked_add(1)?;
        if length == 0 {
            break;
        }
        let label_end = end.checked_add(length)?;
        labels.push(String::from_utf8_lossy(query.get(end..label_end)?).to_lowercase());
        end = label_end;
    }
    let kind = query.get(end..end.checked_add(2)?)?;
    let question = query.get(12..end.checked_add(4)?)?;
    let known = labels.join(".") == "svc.kizz.test";
    let a_record = known && kind == [0, 1];
    let mut reply = Vec::from(id);
    reply.extend([0x81, if known { 0x80 } else { 0x83 }]);
    reply.extend([0, 1, 0, u8::from(a_record), 0, 0, 0, 0]);
    reply.extend(question);
    if a_record {
        // A pointer to the name of the question, type A, class IN, TTL 60, and
        // the four bytes of 127.0.0.1.
        reply.extend([0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
    }
    Some(reply)
}

/// Start a DNS server of [`dns_answer`] on a loopback UDP port, which it gives,
/// on a thread that answers until the test process ends.
fn dns_server() -> TestResult<u16> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = socket.local_addr()?.port();
    std::thread::Builder::new()
        .name("dns server".to_owned())
        .spawn(move || {
            let mut buffer = [0_u8; 1500];
            while let Ok((length, peer)) = socket.recv_from(&mut buffer) {
                if let Some(reply) = buffer.get(..length).and_then(dns_answer) {
                    drop(socket.send_to(&reply, peer));
                }
            }
        })?;
    Ok(port)
}

/// Q5, D32 with names through the binary: with `KIZZ_TEST_RESOLV_CONF` naming a
/// DNS server of the test, a step whose rule names `svc.kizz.test`, which the
/// server resolves to 127.0.0.1, connects to the listener; a step whose rule
/// names a name that the server does not know fails before its command starts,
/// so its listener gets nothing, and the failure names the name.
#[test]
fn names_resolve_through_the_test_resolver_configuration() -> TestResult {
    let dns_port = dns_server()?;
    let (listener, port) = tcp_listener()?;

    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    project.kizz_md(&[(
        "Named",
        &connect_step(port, &format!("[\"TCP:svc.kizz.test:{port}\"]")),
    )])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");

    let unknown = Project::new()?;
    let resolv_conf = unknown.resolv_conf(&["127.0.0.1"], dns_port)?;
    unknown.kizz_md(&[(
        "Unknown",
        &connect_step(port, &format!("[\"TCP:nowhere.kizz.test:{port}\"]")),
    )])?;
    let run = unknown.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(run.stdout.contains("`nowhere.kizz.test`"), "{run:?}");
    assert!(
        !accepted(&listener)?,
        "the unresolved step connected: {run:?}"
    );
    Ok(())
}

/// Q5 and D6 through the binary, under DNS interception, which replaced the port
/// 53 allowance: with `KIZZ_TEST_RESOLV_CONF` naming the nameserver 127.0.0.3, an
/// empty list gives no port 53 to any server, yet a step's UDP datagram to
/// 127.0.0.3:53, and one to 127.0.0.4:53, which the file does not name, are not
/// denied: every datagram to port 53 goes to the command's own DNS endpoint.
#[test]
fn a_send_to_port_53_goes_to_the_endpoint_for_any_server() -> TestResult {
    let send = |address: &str| -> TestResult<Run> {
        let project = Project::new()?;
        let resolv_conf = project.resolv_conf(&["127.0.0.3"], 53)?;
        project.kizz_md(&[(
            "Send",
            &format!(
                "run(\"bash\", \"-c\", \"echo query > /dev/udp/{address}/53\", network = [], \
                 expect = [0], inline_shell_reason = \"network test: the shell script is the step under \
                 test or the simplest stand-in for one\")"
            ),
        )])?;
        project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])
    };

    for address in ["127.0.0.3", "127.0.0.4"] {
        let run = send(address)?;
        if skipped_uninspectable(&run)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{run:?}");
        assert!(!run.stdout.contains("denied"), "{run:?}");
    }
    Ok(())
}

/// The variable that makes [`helper_process`] act as a helper program, with the
/// mode that it names.
const HELPER_VARIABLE: &str = "KIZZ_NETWORK_TEST_HELPER";

/// The variable that gives a helper the name it looks up.
const NAME_VARIABLE: &str = "KIZZ_NETWORK_TEST_NAME";

/// The variable that gives a helper the port it connects to, or the DNS server,
/// `ADDRESS:PORT`, that it asks.
const TARGET_VARIABLE: &str = "KIZZ_NETWORK_TEST_TARGET";

/// The variable that names the file in which a helper writes what it found.
const OUTPUT_VARIABLE: &str = "KIZZ_NETWORK_TEST_OUTPUT";

/// The exit status of the `getaddrinfo` helper when the lookup fails.
const LOOKUP_FAILED: i32 = 3;

/// What the `getaddrinfo` helper writes, and then stops, when it may not make a
/// mount namespace in which to give itself the test's resolver configuration.
const NO_NAMESPACE: &str = "no mount namespace";

/// The name that the DNS server of the test resolves.
const SERVED_NAME: &str = "svc.kizz.test";

/// Act as a helper program when [`HELPER_VARIABLE`] says so, and do nothing
/// otherwise. In mode `getaddrinfo`, look the name of [`NAME_VARIABLE`] up with
/// the C library's `getaddrinfo`, through the resolver configuration of the
/// working directory, and connect over TCP to `127.0.0.1` at the port of
/// [`TARGET_VARIABLE`]; exit with [`LOOKUP_FAILED`] when the lookup fails. In
/// mode `ask`, send one A query for [`SERVED_NAME`] to the DNS server of
/// [`TARGET_VARIABLE`] and write the reply's response code, its number of
/// answers and its source to the file of [`OUTPUT_VARIABLE`].
#[test]
fn helper_process() {
    let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
        return;
    };
    let status = match mode.to_str() {
        Some("getaddrinfo") => helper_getaddrinfo(),
        Some("lookups") => {
            match helper_lookups() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("lookups helper: {error}");
                    1
                },
            }
        },
        Some("ask") => {
            match helper_ask() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("ask helper: {error}");
                    1
                },
            }
        },
        _ => 1,
    };
    drop(io::stderr().flush());
    // SAFETY: `_exit` ends the helper at once with its status, without running
    // the test harness's handlers, which the helper does not need.
    unsafe { libc::_exit(status) };
}

/// The `getaddrinfo` helper: the work runs in a child process, which has a
/// single thread, as `unshare` needs, and whose status this returns. The child
/// binds the files `resolv.conf` and `nsswitch.conf` of its working directory
/// over those of `/etc`, in a mount namespace of its own, so that glibc asks the
/// test's nameserver by DNS alone.
fn helper_getaddrinfo() -> i32 {
    drop(io::stdout().flush());
    // SAFETY: the child only makes system calls and calls the C library before
    // it ends with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return 1;
    }
    if pid == 0 {
        let status = match resolve_in_own_namespace() {
            Ok(status) => status,
            Err(error) => {
                eprintln!("getaddrinfo helper: {error}");
                1
            },
        };
        // SAFETY: `_exit` ends the child at once, without running the parent's
        // exit handlers.
        unsafe { libc::_exit(status) };
    }
    let mut status = 0;
    // SAFETY: `status` is writable.
    if unsafe { libc::waitpid(pid, &raw mut status, 0) } != pid || !libc::WIFEXITED(status) {
        return 1;
    }
    libc::WEXITSTATUS(status)
}

/// Bind the file `source` over `target` with `mount`.
fn bind_over(
    source: &std::path::Path,
    target: &str,
) -> TestResult {
    let source = CString::new(source.as_os_str().as_encoded_bytes())?;
    let target = CString::new(target)?;
    // SAFETY: both paths are valid strings; the other arguments may be null.
    let ret = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            libc::MS_BIND,
            ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Give this process a mount namespace of its own, in a new user namespace when
/// it may not make one otherwise, in which nothing propagates to the parent's;
/// return whether it could.
fn own_mount_namespace() -> bool {
    // SAFETY: `unshare` takes plain flags and touches no memory.
    let unshared = unsafe { libc::unshare(libc::CLONE_NEWNS) } == 0
        // SAFETY: as above.
        || unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } == 0;
    // SAFETY: the paths are valid strings; the other arguments may be null.
    unshared
        && unsafe {
            libc::mount(
                c"none".as_ptr(),
                c"/".as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            )
        } == 0
}

/// The work of [`helper_getaddrinfo`] in its child process, and its status.
fn resolve_in_own_namespace() -> TestResult<i32> {
    let port: u16 = std::env::var(TARGET_VARIABLE)?.parse()?;
    let name = CString::new(std::env::var(NAME_VARIABLE)?)?;
    let cwd = std::env::current_dir()?;
    if !own_mount_namespace() {
        fs::write(cwd.join(NO_NAMESPACE), "")?;
        return Ok(0);
    }
    bind_over(&cwd.join("resolv.conf"), "/etc/resolv.conf")?;
    bind_over(&cwd.join("nsswitch.conf"), "/etc/nsswitch.conf")?;
    // SAFETY: `addrinfo` is plain data, for which all zeros is a valid value.
    let mut hints: libc::addrinfo = unsafe { mem::zeroed() };
    hints.ai_family = libc::AF_INET;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut results: *mut libc::addrinfo = ptr::null_mut();
    // SAFETY: `name` is a valid string, the service may be null, `hints` is a
    // valid `addrinfo`, and `results` is writable.
    let ret = unsafe {
        libc::getaddrinfo(
            name.as_ptr(),
            ptr::null(),
            &raw const hints,
            &raw mut results,
        )
    };
    if ret != 0 {
        return Ok(LOOKUP_FAILED);
    }
    // SAFETY: `results` is the list that `getaddrinfo` returned, with at least
    // one entry, whose address is a `sockaddr_in` for `AF_INET`.
    let address = unsafe {
        let first = &*results;
        let inet = &*first.ai_addr.cast::<libc::sockaddr_in>();
        let address = Ipv4Addr::from(u32::from_be(inet.sin_addr.s_addr));
        libc::freeaddrinfo(results);
        address
    };
    TcpStream::connect((address, port))?;
    Ok(0)
}

/// An A query for [`SERVED_NAME`] with the ID `0x4b5a` and recursion desired.
fn served_name_query() -> Vec<u8> {
    let mut query = vec![0x4B, 0x5A, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in SERVED_NAME.split('.') {
        query.push(u8::try_from(label.len()).unwrap_or(0));
        query.extend(label.as_bytes());
    }
    query.extend([0, 0, 1, 0, 1]);
    query
}

/// The `ask` helper: send the query of [`served_name_query`] to the server of
/// [`TARGET_VARIABLE`] over UDP and write `code=R answers=N from=SOURCE` of the
/// reply, or `no reply`, to the file of [`OUTPUT_VARIABLE`].
fn helper_ask() -> TestResult {
    let server: SocketAddr = std::env::var(TARGET_VARIABLE)?.parse()?;
    let output = std::env::var(OUTPUT_VARIABLE)?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.send_to(&served_name_query(), server)?;
    let mut buffer = [0_u8; 1500];
    let text = match socket.recv_from(&mut buffer) {
        Ok((length, source)) => {
            let reply = buffer.get(..length).unwrap_or_default();
            let code = reply.get(3).map_or(0, |flags| flags & 0x0F);
            let answers = reply
                .get(6..8)
                .and_then(|count| <[u8; 2]>::try_from(count).ok())
                .map_or(0, u16::from_be_bytes);
            format!("code={code} answers={answers} from={source}")
        },
        Err(error) => format!("no reply: {error}"),
    };
    fs::write(output, text)?;
    Ok(())
}

/// The variable that gives the `lookups` helper the number of further names,
/// `nN.many.kizz.test`, that it looks up.
const COUNT_VARIABLE: &str = "KIZZ_NETWORK_TEST_COUNT";

/// An A query for `name` with the ID `id` and recursion desired.
fn a_query(
    name: &str,
    id: u16,
) -> Vec<u8> {
    let mut query = Vec::from(id.to_be_bytes());
    query.extend([0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        query.push(u8::try_from(label.len()).unwrap_or(0));
        query.extend(label.as_bytes());
    }
    query.extend([0, 0, 1, 0, 1]);
    query
}

/// The first IPv4 address of the A records of `reply`, a reply to one question,
/// or `None` when it has none.
fn first_a_address(reply: &[u8]) -> Option<Ipv4Addr> {
    let answers = u16::from_be_bytes(reply.get(6..8)?.try_into().ok()?);
    if answers == 0 {
        return None;
    }
    let mut at: usize = 12;
    while *reply.get(at)? != 0 {
        at = at
            .checked_add(usize::from(*reply.get(at)?))?
            .checked_add(1)?;
    }
    // The question's final zero, type and class.
    at = at.checked_add(5)?;
    // The answer's name: a pointer, or labels.
    if reply.get(at)? & 0xC0 == 0xC0 {
        at = at.checked_add(2)?;
    } else {
        while *reply.get(at)? != 0 {
            at = at
                .checked_add(usize::from(*reply.get(at)?))?
                .checked_add(1)?;
        }
        at = at.checked_add(1)?;
    }
    let kind = reply.get(at..at.checked_add(2)?)?;
    let data = at.checked_add(10)?;
    let octets: [u8; 4] = reply.get(data..data.checked_add(4)?)?.try_into().ok()?;
    (kind == [0, 1]).then_some(Ipv4Addr::from(octets))
}

/// The `lookups` helper: send an A query over UDP to `127.0.0.1:53`, which the
/// tracer redirects to the command's endpoint, for each name of the
/// comma-separated [`NAME_VARIABLE`], or to port 53 of the address after its
/// `@`, as in `name@192.0.2.1`; then for each of the [`COUNT_VARIABLE`] names
/// `nN.many.kizz.test`, each waiting for its reply; then, when
/// [`TARGET_VARIABLE`] gives a port, connect over TCP to the first answered
/// address at that port.
fn helper_lookups() -> TestResult {
    let names = std::env::var(NAME_VARIABLE).unwrap_or_default();
    let count: usize = std::env::var(COUNT_VARIABLE).map_or(Ok(0), |count| count.parse())?;
    let many = (0..count).map(|index| format!("n{index}.many.kizz.test"));
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut answered = None;
    let mut buffer = [0_u8; 1500];
    let all = names
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .chain(many);
    for (index, entry) in all.enumerate() {
        let id = u16::try_from(index % 0xFFFF).unwrap_or(0);
        let (name, server) = match entry.split_once('@') {
            Some((name, server)) => (name.to_owned(), server.parse()?),
            None => (entry.clone(), Ipv4Addr::LOCALHOST),
        };
        socket.send_to(&a_query(&name, id), (server, 53))?;
        let (length, _) = socket.recv_from(&mut buffer)?;
        if answered.is_none() {
            answered = buffer.get(..length).and_then(first_a_address);
        }
    }
    if let Ok(port) = std::env::var(TARGET_VARIABLE) {
        let address = answered.ok_or("no name was answered")?;
        TcpStream::connect((address, port.parse::<u16>()?))?;
    }
    Ok(())
}

/// Run `kizz --color never --no-banner why` in `project`, with the environment
/// of its builds.
fn why(project: &Project) -> TestResult<Run> {
    let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
        .args(["--color", "never", "--no-banner", "why"])
        .env_clear()
        .env("KIZZ_CACHE_DIR", project.cache.path())
        .env("PATH", PATH)
        .current_dir(&project.root)
        .stdin(Stdio::null())
        .output()?;
    Ok(Run {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// The step that runs the test executable as the helper of `mode`, with the
/// variables `variables` besides the mode, under the `network` argument
/// `network` and the exit statuses `expect`.
fn helper_step(
    mode: &str,
    variables: &[(&str, &str)],
    network: &str,
    expect: &str,
) -> TestResult<String> {
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    let mut env = format!("\"{HELPER_VARIABLE}\": \"{mode}\"");
    for (name, value) in variables {
        write!(env, ", \"{name}\": \"{value}\"")?;
    }
    Ok(format!(
        "run(\"{helper}\", \"helper_process\", \"--exact\", \"--test-threads=1\", env = \
         {{{env}}}, network = {network}, expect = {expect})"
    ))
}

/// Start a DNS server of [`dns_answer`] on a loopback UDP port, which it gives,
/// with the count of the queries that it got, on a thread that answers until the
/// test process ends.
fn counting_dns_server() -> TestResult<(u16, Arc<AtomicUsize>)> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = socket.local_addr()?.port();
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    std::thread::Builder::new()
        .name("counting dns server".to_owned())
        .spawn(move || {
            let mut buffer = [0_u8; 1500];
            while let Ok((length, peer)) = socket.recv_from(&mut buffer) {
                counted.fetch_add(1, Ordering::SeqCst);
                if let Some(reply) = buffer.get(..length).and_then(dns_answer) {
                    drop(socket.send_to(&reply, peer));
                }
            }
        })?;
    Ok((port, count))
}

/// Write the `nsswitch.conf` of the project, which looks host names up by DNS
/// alone, for the `getaddrinfo` helper.
fn dns_only_nsswitch(project: &Project) -> TestResult {
    fs::write(project.root.join("nsswitch.conf"), "hosts: dns\n")?;
    Ok(())
}

/// Whether the `getaddrinfo` helper of `project` could not make its mount
/// namespace, which skips the test with a notice.
fn skipped_no_namespace(project: &Project) -> TestResult<bool> {
    if project.root.join(NO_NAMESPACE).exists() {
        writeln!(
            io::stderr(),
            "NOTICE: the getaddrinfo helper may not make a mount namespace, so the test was \
             skipped"
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// D1 to D3 end to end: a step whose rule names `svc.kizz.test` runs a helper
/// whose glibc `getaddrinfo` asks the nameserver of `resolv.conf`, where nothing
/// listens, by DNS; the query goes to the command's own endpoint, which answers it
/// from kizz's name cache, and the helper connects to the address.
#[test]
fn a_listed_name_is_answered_through_the_endpoint() -> TestResult {
    let (dns_port, queries) = counting_dns_server()?;
    let (listener, port) = tcp_listener()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    dns_only_nsswitch(&project)?;
    let port_text = port.to_string();
    project.kizz_md(&[(
        "Named",
        &helper_step(
            "getaddrinfo",
            &[(NAME_VARIABLE, SERVED_NAME), (TARGET_VARIABLE, &port_text)],
            &format!("[\"TCP:{SERVED_NAME}:{port}\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? || skipped_no_namespace(&project)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    assert!(
        queries.load(Ordering::SeqCst) > 0,
        "kizz looked the listed name up: {run:?}"
    );
    Ok(())
}

/// A cache hit opens no endpoint and looks nothing up: the second build of a
/// step whose rule names `svc.kizz.test` runs nothing, connects nowhere, and
/// the DNS server of the test gets no further query.
#[test]
fn a_cache_hit_looks_nothing_up() -> TestResult {
    let (dns_port, queries) = counting_dns_server()?;
    let (listener, port) = tcp_listener()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    project.kizz_md(&[(
        "Named",
        &connect_step(port, &format!("[\"TCP:{SERVED_NAME}:{port}\"]")),
    )])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    let asked = queries.load(Ordering::SeqCst);
    assert!(asked > 0, "kizz looked the listed name up: {run:?}");

    let again = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert!(
        support::final_line(&again.stdout).contains("0 ran, 1 cached"),
        "{again:?}"
    );
    assert_eq!(queries.load(Ordering::SeqCst), asked, "{again:?}");
    assert!(!accepted(&listener)?, "the cache hit connected: {again:?}");
    Ok(())
}

/// D3 under `network=False`: the helper's lookup is refused, not denied, so the
/// command is not stopped and exits with its own status, which its step
/// expects; the build goes on to the next task, and nothing is forwarded.
#[test]
fn a_lookup_under_network_false_fails_without_stopping_the_build() -> TestResult {
    let (dns_port, queries) = counting_dns_server()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    dns_only_nsswitch(&project)?;
    project.kizz_md(&[
        (
            "Lookup",
            &helper_step(
                "getaddrinfo",
                &[(NAME_VARIABLE, SERVED_NAME), (TARGET_VARIABLE, "9")],
                "False",
                &format!("[{LOOKUP_FAILED}]"),
            )?,
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\", inline_shell_reason = \
                    \"network test: the shell script is the step under test or the simplest stand-in for \
                    one\")"),
    ])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? || skipped_no_namespace(&project)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("denied"), "{run:?}");
    assert!(project.root.join("marker.txt").exists(), "{run:?}");
    assert_eq!(queries.load(Ordering::SeqCst), 0, "{run:?}");
    Ok(())
}

/// D3 under `network=True`: a query to the nameserver of `resolv.conf` is
/// forwarded to it, at the port of `KIZZ_TEST_RESOLV_CONF`, and its answer comes
/// back from the address that the helper asked; a query to `192.0.2.1:53`, which
/// is no allowed DNS server, is answered REFUSED, from that address too.
#[test]
fn under_network_true_only_an_allowed_server_is_forwarded() -> TestResult {
    let (dns_port, queries) = counting_dns_server()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    project.kizz_md(&[
        (
            "Allowed",
            &helper_step(
                "ask",
                &[
                    (TARGET_VARIABLE, "127.0.0.1:53"),
                    (OUTPUT_VARIABLE, "allowed.txt"),
                ],
                "True",
                "[0]",
            )?,
        ),
        (
            "Other",
            &helper_step(
                "ask",
                &[
                    (TARGET_VARIABLE, "192.0.2.1:53"),
                    (OUTPUT_VARIABLE, "other.txt"),
                ],
                "True",
                "[0]",
            )?,
        ),
    ])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        fs::read_to_string(project.root.join("allowed.txt"))?,
        "code=0 answers=1 from=127.0.0.1:53",
        "{run:?}"
    );
    assert_eq!(
        fs::read_to_string(project.root.join("other.txt"))?,
        "code=5 answers=0 from=192.0.2.1:53",
        "{run:?}"
    );
    assert_eq!(queries.load(Ordering::SeqCst), 1, "{run:?}");
    Ok(())
}

/// D8 through `kizz why`: a step whose list names `svc.kizz.test` looks it up
/// once and `other.kizz.test` twice, then connects to the answered address. Its
/// record keeps both names, which `kizz why` shows with the address, the reason
/// and the count, and the connection with its name. When the list no longer
/// names `svc.kizz.test`, the step is still a cache hit, since DNS is in neither
/// the step key nor the cache check, and `kizz why` still shows the names of the
/// recorded run.
#[test]
fn why_shows_the_names_looked_up_and_the_connection_name() -> TestResult {
    let dns_port = dns_server()?;
    let (listener, port) = tcp_listener()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    fs::write(project.root.join("listed.txt"), "")?;
    let port_text = port.to_string();
    let step = helper_step(
        "lookups",
        &[
            (
                NAME_VARIABLE,
                "svc.kizz.test,other.kizz.test,other.kizz.test",
            ),
            (TARGET_VARIABLE, &port_text),
        ],
        &format!(
            "[\"TCP:svc.kizz.test:{port}\"] if fs.exists(\"listed.txt\") else \
             [\"TCP:127.0.0.1:{port}\"]"
        ),
        "[0]",
    )?;
    project.kizz_md(&[("Named", &step)])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    let expected = [
        format!("      127.0.0.1:{port} (svc.kizz.test)\n"),
        "    names looked up:\n      other.kizz.test: refused, unlisted (2 lookups)\n      \
         svc.kizz.test: 127.0.0.1\n"
            .to_owned(),
    ];
    let shown = why(&project)?;
    assert_eq!(shown.status, Some(0), "{shown:?}");
    for text in &expected {
        assert!(shown.stdout.contains(text.as_str()), "{text}\n{shown:?}");
    }
    assert!(!shown.stdout.contains("more lookup"), "{shown:?}");

    fs::remove_file(project.root.join("listed.txt"))?;
    let hit = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    assert_eq!(hit.status, Some(0), "{hit:?}");
    assert!(
        support::final_line(&hit.stdout).contains("0 ran, 1 cached"),
        "{hit:?}"
    );
    let shown = why(&project)?;
    for text in &expected {
        assert!(shown.stdout.contains(text.as_str()), "{text}\n{shown:?}");
    }
    Ok(())
}

/// The record of a step's names is capped: a step that looks up more than 1024
/// distinct names keeps 1024 of them, and `kizz why` shows the count of the
/// lookups past the cap on one line after them.
#[test]
fn why_shows_the_lookups_past_the_cap() -> TestResult {
    let project = Project::new()?;
    let step = helper_step(
        "lookups",
        &[(NAME_VARIABLE, "first.kizz.test"), (COUNT_VARIABLE, "1026")],
        "False",
        "[0]",
    )?;
    project.kizz_md(&[("Many", &step)])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    let shown = why(&project)?;
    assert_eq!(shown.status, Some(0), "{shown:?}");
    let names = shown
        .stdout
        .lines()
        .filter(|line| line.ends_with(": refused, network=False"))
        .count();
    assert_eq!(names, 1024, "{shown:?}");
    assert!(
        shown
            .stdout
            .contains("      +3 more lookups of names past the first 1024\n"),
        "{shown:?}"
    );
    Ok(())
}

/// The value at the JSON pointer `pointer` of `value`, or `null` when there is
/// none.
fn at<'a>(
    value: &'a serde_json::Value,
    pointer: &str,
) -> &'a serde_json::Value {
    static NULL: serde_json::Value = serde_json::Value::Null;
    value.pointer(pointer).unwrap_or(&NULL)
}

/// Write the `kizz.md` of `project` with one runnable task, `named`, whose body
/// `body` follows `env.inherit("PATH")`.
fn runnable(
    project: &Project,
    body: &str,
) -> TestResult {
    fs::write(
        project.root.join("kizz.md"),
        format!("# Named\n\n```starlark named runnable\nenv.inherit(\"PATH\")\n{body}\n```\n"),
    )?;
    Ok(())
}

/// Run `kizz run` with `flags` and `--output=` `output` of the task `named` in
/// `project`, with the variables `variables`; give the run and the report that
/// it wrote.
fn run_report(
    project: &Project,
    flags: &[&str],
    output: &str,
    variables: &[(&str, &str)],
) -> TestResult<(Run, String)> {
    let option = format!("--output={output}");
    let args: Vec<&str> = ["run"]
        .into_iter()
        .chain(flags.iter().copied())
        .chain([option.as_str(), "named"])
        .collect();
    let run = project.kizz(&args, variables)?;
    let report = fs::read_to_string(project.root.join(output))?;
    Ok((run, report))
}

/// Run `kizz execute` with `flags` and `--output=` `output` of the `lookups`
/// helper in `project`, with the variables `variables`, which the helper
/// inherits; give the run and the report that it wrote.
fn execute_report(
    project: &Project,
    flags: &[&str],
    output: &str,
    variables: &[(&str, &str)],
) -> TestResult<(Run, String)> {
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    let option = format!("--output={output}");
    let args: Vec<&str> = ["execute"]
        .into_iter()
        .chain(flags.iter().copied())
        .chain([
            option.as_str(),
            "--",
            helper,
            "helper_process",
            "--exact",
            "--test-threads=1",
        ])
        .collect();
    let mut variables = variables.to_vec();
    variables.push((HELPER_VARIABLE, "lookups"));
    let run = project.kizz(&args, &variables)?;
    let report = fs::read_to_string(project.root.join(output))?;
    Ok((run, report))
}

/// Whether a run that wrote `report` failed only because the tracer could not
/// inspect a socket, which skips the test as [`skipped_uninspectable`] says.
fn skipped_report(
    run: &Run,
    report: &str,
) -> TestResult<bool> {
    let failed = Run {
        status: run.status,
        stdout: if report.contains("uninspectable_socket") {
            format!("{}\nsocket not inspected", run.stdout)
        } else {
            format!("{}\n{report}", run.stdout)
        },
        stderr: String::new(),
    };
    skipped_uninspectable(&failed)
}

/// The connections of the JSON report `report`: in a hierarchical report those
/// of every program of every process of every command, in a compact one its
/// top-level `connections`.
fn report_connections(report: &serde_json::Value) -> Vec<serde_json::Value> {
    let elements = |value: &serde_json::Value, key: &str| -> Vec<serde_json::Value> {
        value
            .get(key)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    if report.get("mode").and_then(serde_json::Value::as_str) == Some("compact") {
        return elements(report, "connections");
    }
    elements(report, "commands")
        .iter()
        .flat_map(|command| elements(command, "processes"))
        .flat_map(|process| elements(&process, "programs"))
        .flat_map(|program| elements(&program, "connections"))
        .collect()
}

/// The renderings of a report, by their flags and the file that each writes.
const RENDERINGS: [(&[&str], &str); 4] = [
    (&["--json"], "report.json"),
    (&["--json", "--compact"], "report.json"),
    (&[], "report.txt"),
    (&["--compact"], "report.txt"),
];

/// D8 through the report of `kizz run --output`: a step whose list names
/// `svc.kizz.test` looks it up once and `other.kizz.test` twice, then connects
/// to the answered address. In every rendering, the command shows both names,
/// with the address, the reason and the count, and the connection shows its
/// name; under the cap, `lookups_omitted` is 0 and text has no overflow line.
#[test]
fn run_reports_show_the_names_looked_up_and_the_connection_name() -> TestResult {
    let dns_port = dns_server()?;
    let (listener, port) = tcp_listener()?;
    let port_text = port.to_string();
    let step = helper_step(
        "lookups",
        &[
            (
                NAME_VARIABLE,
                "svc.kizz.test,other.kizz.test,other.kizz.test",
            ),
            (TARGET_VARIABLE, &port_text),
        ],
        &format!("[\"TCP:svc.kizz.test:{port}\"]"),
        "[0]",
    )?;
    for (flags, output) in RENDERINGS {
        // Each rendering runs in a fresh project and cache, so that its step runs.
        let project = Project::new()?;
        let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
        runnable(&project, &step)?;
        let (run, report) = run_report(&project, flags, output, &[(
            "KIZZ_TEST_RESOLV_CONF",
            &resolv_conf,
        )])?;
        if skipped_report(&run, &report)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{flags:?}: {run:?}");
        assert!(accepted(&listener)?, "no connection: {run:?}");
        if output == "report.json" {
            let report: serde_json::Value = serde_json::from_str(&report)?;
            assert_eq!(
                at(&report, "/commands/0/lookups"),
                &serde_json::json!([
                    {
                        "name": "other.kizz.test",
                        "count": 2,
                        "addresses": [],
                        "result": "refused",
                        "reason": "unlisted",
                    },
                    {
                        "name": "svc.kizz.test",
                        "count": 1,
                        "addresses": ["127.0.0.1"],
                        "result": "answered",
                        "reason": null,
                    },
                ]),
                "{flags:?}: {report}"
            );
            assert_eq!(
                at(&report, "/commands/0/lookups_omitted"),
                &serde_json::json!(0),
                "{flags:?}: {report}"
            );
            let expected = serde_json::json!({
                "kind": "ip",
                "address": format!("127.0.0.1:{port}"),
                "protocol": "tcp",
                "hosts": ["svc.kizz.test"],
            });
            assert!(
                report_connections(&report).contains(&expected),
                "{flags:?}: {expected} in {report}"
            );
        } else {
            assert!(
                report.contains(
                    "\n  names looked up:\n    other.kizz.test: refused, unlisted (2 lookups)\n    \
                     svc.kizz.test: 127.0.0.1\n"
                ),
                "{flags:?}: {report}"
            );
            assert!(
                report.contains(&format!("ip TCP 127.0.0.1:{port} (svc.kizz.test)\n")),
                "{flags:?}: {report}"
            );
            assert!(!report.contains("more lookup"), "{flags:?}: {report}");
        }
    }
    Ok(())
}

/// D8 through the report of `kizz execute --output`, whose command runs under
/// `network=True`: the helper looks `svc.kizz.test` up at the nameserver of
/// `resolv.conf`, which answers it, and `other.kizz.test` at `192.0.2.1`, which
/// is no allowed DNS server, then connects to the answered address. In every
/// rendering, the command shows both names, with the address and the reason,
/// and the connection shows its name.
#[test]
fn execute_reports_show_the_names_looked_up_and_the_connection_name() -> TestResult {
    let dns_port = dns_server()?;
    let (listener, port) = tcp_listener()?;
    let port_text = port.to_string();
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    for (flags, output) in RENDERINGS {
        let (run, report) = execute_report(&project, flags, output, &[
            ("KIZZ_TEST_RESOLV_CONF", &resolv_conf),
            (NAME_VARIABLE, "svc.kizz.test,other.kizz.test@192.0.2.1"),
            (TARGET_VARIABLE, &port_text),
        ])?;
        assert_eq!(run.status, Some(0), "{flags:?}: {run:?}");
        assert!(accepted(&listener)?, "no connection: {run:?}");
        if output == "report.json" {
            let report: serde_json::Value = serde_json::from_str(&report)?;
            assert_eq!(
                at(&report, "/commands/0/lookups"),
                &serde_json::json!([
                    {
                        "name": "other.kizz.test",
                        "count": 1,
                        "addresses": [],
                        "result": "refused",
                        "reason": "not_an_allowed_dns_server",
                    },
                    {
                        "name": "svc.kizz.test",
                        "count": 1,
                        "addresses": ["127.0.0.1"],
                        "result": "answered",
                        "reason": null,
                    },
                ]),
                "{flags:?}: {report}"
            );
            assert_eq!(
                at(&report, "/commands/0/lookups_omitted"),
                &serde_json::json!(0),
                "{flags:?}: {report}"
            );
            let expected = serde_json::json!({
                "kind": "ip",
                "address": format!("127.0.0.1:{port}"),
                "protocol": null,
                "hosts": ["svc.kizz.test"],
            });
            assert!(
                report_connections(&report).contains(&expected),
                "{flags:?}: {expected} in {report}"
            );
        } else {
            assert!(
                report.contains(
                    "\n  names looked up:\n    other.kizz.test: refused, not an allowed DNS \
                     server\n    svc.kizz.test: 127.0.0.1\n"
                ),
                "{flags:?}: {report}"
            );
            assert!(
                report.contains(&format!("ip 127.0.0.1:{port} (svc.kizz.test)\n")),
                "{flags:?}: {report}"
            );
            assert!(!report.contains("more lookup"), "{flags:?}: {report}");
        }
    }
    Ok(())
}

/// A step whose list allows `svc.kizz.test` only at port 9 looks the name up
/// and connects to the answered address at another port, which is denied: the
/// denial of the report of `kizz run --output`, as JSON and as text, and the
/// failure block of the build name `svc.kizz.test` after the address.
#[test]
fn a_denial_names_the_name_that_answered_its_address() -> TestResult {
    let dns_port = dns_server()?;
    let (listener, port) = tcp_listener()?;
    let port_text = port.to_string();
    let step = helper_step(
        "lookups",
        &[
            (NAME_VARIABLE, "svc.kizz.test"),
            (TARGET_VARIABLE, &port_text),
        ],
        "[\"TCP:svc.kizz.test:9\"]",
        "[0]",
    )?;
    let named = format!("127.0.0.1:{port} (svc.kizz.test) by /");
    for (flags, output) in RENDERINGS {
        let project = Project::new()?;
        let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
        runnable(&project, &step)?;
        let (run, report) = run_report(&project, flags, output, &[(
            "KIZZ_TEST_RESOLV_CONF",
            &resolv_conf,
        )])?;
        if skipped_report(&run, &report)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(1), "{flags:?}: {run:?}");
        if output == "report.json" {
            let report: serde_json::Value = serde_json::from_str(&report)?;
            assert_eq!(
                at(&report, "/commands/0/denial/port"),
                &serde_json::json!(port),
                "{report}"
            );
            assert_eq!(
                at(&report, "/commands/0/denial/hosts"),
                &serde_json::json!(["svc.kizz.test"]),
                "{report}"
            );
        } else {
            let lines: Vec<&str> = report
                .lines()
                .filter(|line| line.starts_with("  denied"))
                .collect();
            let [line] = lines.as_slice() else {
                return Err(format!("expected one denial line in {report}").into());
            };
            assert!(
                line.contains(&format!(": connect to TCP {named}")),
                "{report}"
            );
        }
    }
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    project.kizz_md(&[("Named", &step)])?;
    let run = project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout
            .contains(&format!("network call denied: connect to TCP {named}")),
        "{run:?}"
    );
    assert!(!accepted(&listener)?, "a denied step connected: {run:?}");
    Ok(())
}

/// A `connect` to port 853, of encrypted DNS, is refused softly, and the report
/// of `kizz execute --output` lists it among the command's refusals, as JSON with
/// its kind and target, and as text.
#[test]
fn a_refused_call_to_port_853_is_in_the_report() -> TestResult {
    let project = Project::new()?;
    let script = "(exec 3<>/dev/tcp/127.0.0.1/853) 2>/dev/null; true";
    for (flags, output) in RENDERINGS {
        let option = format!("--output={output}");
        let args: Vec<&str> = ["execute"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain([option.as_str(), "--", "bash", "-c", script])
            .collect();
        let run = project.kizz(&args, &[])?;
        assert_eq!(run.status, Some(0), "{flags:?}: {run:?}");
        let report = fs::read_to_string(project.root.join(output))?;
        if output == "report.json" {
            let report: serde_json::Value = serde_json::from_str(&report)?;
            let refusals = at(&report, "/commands/0/refusals")
                .as_array()
                .ok_or("no refusals")?;
            assert!(
                refusals.contains(&serde_json::json!({
                    "kind": "encrypted_dns",
                    "target": "127.0.0.1:853",
                })),
                "{flags:?}: {report}"
            );
        } else {
            assert!(
                report.contains("\n  refused softly:\n    "),
                "{flags:?}: {report}"
            );
            assert!(
                report.contains("127.0.0.1:853: encrypted DNS\n"),
                "{flags:?}: {report}"
            );
        }
    }
    Ok(())
}

/// Check that the report `report` of one command that looked up 1027 distinct
/// names, in the rendering of `output`, shows exactly 1024 names, each ending
/// as `ending` says in text, and the 3 lookups past the cap: as
/// `lookups_omitted` in JSON, and as the overflow line of `kizz why` in text.
fn assert_capped(
    output: &str,
    report: &str,
    ending: &str,
) -> TestResult {
    if output == "report.json" {
        let report: serde_json::Value = serde_json::from_str(report)?;
        let lookups = at(&report, "/commands/0/lookups")
            .as_array()
            .ok_or("no lookups")?;
        assert_eq!(lookups.len(), 1024, "{report}");
        assert_eq!(
            at(&report, "/commands/0/lookups_omitted"),
            &serde_json::json!(3),
            "{report}"
        );
    } else {
        let names = report
            .lines()
            .filter(|line| line.starts_with("    ") && line.ends_with(ending))
            .count();
        assert_eq!(names, 1024, "{report}");
        assert!(
            report.contains("\n    +3 more lookups of names past the first 1024\n"),
            "{report}"
        );
    }
    Ok(())
}

/// The names of a command's report are capped as its record is: a command that
/// looks up 1027 distinct names shows 1024 of them and the 3 lookups past the
/// cap, from `kizz run --output`, under `network=False`, and from
/// `kizz execute --output`, whose lookups are forwarded, as JSON and as text.
#[test]
fn reports_show_the_lookups_past_the_cap() -> TestResult {
    let step = helper_step(
        "lookups",
        &[(NAME_VARIABLE, "first.kizz.test"), (COUNT_VARIABLE, "1026")],
        "False",
        "[0]",
    )?;
    for (flags, output) in RENDERINGS {
        let project = Project::new()?;
        runnable(&project, &step)?;
        let (run, report) = run_report(&project, flags, output, &[])?;
        if skipped_report(&run, &report)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{flags:?}: {run:?}");
        assert_capped(output, &report, ": refused, network=False")?;
    }
    let dns_port = dns_server()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    for (flags, output) in RENDERINGS {
        let (run, report) = execute_report(&project, flags, output, &[
            ("KIZZ_TEST_RESOLV_CONF", &resolv_conf),
            (NAME_VARIABLE, "first.kizz.test"),
            (COUNT_VARIABLE, "1026"),
        ])?;
        assert_eq!(run.status, Some(0), "{flags:?}: {run:?}");
        assert_capped(output, &report, ": no address")?;
    }
    Ok(())
}

/// The step of the task `Lookup`, which looks up `svc.kizz.test` twice and
/// `other.kizz.test` once, under the `network` argument `network`.
fn lookup_step(network: &str) -> TestResult<String> {
    helper_step(
        "lookups",
        &[(NAME_VARIABLE, "svc.kizz.test,svc.kizz.test,other.kizz.test")],
        network,
        "[0]",
    )
}

/// The lines of `output` that start with `prefix`.
fn lines_with<'a>(
    output: &'a str,
    prefix: &str,
) -> Vec<&'a str> {
    output
        .lines()
        .filter(|line| line.starts_with(prefix))
        .collect()
}

/// Q12 under `network=False`: a step whose command looks names up ends
/// `build succeeded` with the one warning line of refused lookups; without
/// `--verbose` it prints no name line, and with it each name follows the step
/// line, prefixed like the step's output, and the warning's whole text, which
/// lists the names, follows the warning line. The same build again is a cache
/// hit, which prints no name line and gives no warning.
#[test]
fn live_output_shows_the_names_looked_up_and_warns_under_network_false() -> TestResult {
    let warning = "warning: 1 step with DNS lookups refused; first: kizz.md:3; details: kizz why \
                   kizz.md:3";
    let quiet = Project::new()?;
    quiet.kizz_md(&[("Lookup", &lookup_step("False")?)])?;
    let run = quiet.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        support::final_line(&run.stdout).starts_with("build succeeded"),
        "{run:?}"
    );
    assert_eq!(lines_with(&run.stdout, "warning: "), [warning], "{run:?}");
    assert!(!run.stdout.contains("looked up"), "{run:?}");

    let project = Project::new()?;
    project.kizz_md(&[("Lookup", &lookup_step("False")?)])?;
    let verbose = project.kizz(&["--verbose", "build", "ci"], &[])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    assert_eq!(
        lines_with(&verbose.stdout, "Lookup: looked up "),
        [
            "Lookup: looked up other.kizz.test: refused, network=False",
            "Lookup: looked up svc.kizz.test: refused, network=False (2 lookups)",
        ],
        "{verbose:?}"
    );
    assert!(!verbose.stdout.contains("more lookup"), "{verbose:?}");
    let shown: Vec<&str> = verbose
        .stdout
        .lines()
        .skip_while(|line| *line != warning)
        .take(4)
        .collect();
    let [_, reason, other, svc] = shown.as_slice() else {
        return Err(format!("no warning with its names: {verbose:?}").into());
    };
    assert!(
        reason.starts_with("  `") && reason.contains("looked up 2 names under `network = False`"),
        "{verbose:?}"
    );
    assert_eq!(*other, "    other.kizz.test: refused, network=False");
    assert_eq!(
        *svc,
        "    svc.kizz.test: refused, network=False (2 lookups)"
    );

    let cached = project.kizz(&["--verbose", "build", "ci"], &[])?;
    assert_eq!(cached.status, Some(0), "{cached:?}");
    assert!(
        support::final_line(&cached.stdout).contains("0 ran, 1 cached"),
        "{cached:?}"
    );
    assert!(!cached.stdout.contains("looked up"), "{cached:?}");
    assert!(!cached.stdout.contains("warning"), "{cached:?}");
    Ok(())
}

/// A name refused under a list, because the list does not name it, gives no
/// warning; `--verbose` still shows it with its reason.
#[test]
fn an_unlisted_name_under_a_list_gives_no_warning() -> TestResult {
    let dns_port = dns_server()?;
    let project = Project::new()?;
    let resolv_conf = project.resolv_conf(&["127.0.0.1"], dns_port)?;
    project.kizz_md(&[(
        "Lookup",
        &helper_step(
            "lookups",
            &[(NAME_VARIABLE, "other.kizz.test")],
            "[\"TCP:svc.kizz.test:9\"]",
            "[0]",
        )?,
    )])?;
    let run = project.kizz(&["--verbose", "build", "ci"], &[(
        "KIZZ_TEST_RESOLV_CONF",
        &resolv_conf,
    )])?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        lines_with(&run.stdout, "Lookup: looked up "),
        ["Lookup: looked up other.kizz.test: refused, unlisted"],
        "{run:?}"
    );
    assert_eq!(
        lines_with(&run.stdout, "warning: "),
        Vec::<&str>::new(),
        "{run:?}"
    );
    Ok(())
}

/// A step past the cap of names: `--verbose` prints 1024 name lines and then
/// the overflow line with its count, as `kizz why` words it; without
/// `--verbose`, no overflow line.
#[test]
fn live_output_shows_the_lookups_past_the_cap() -> TestResult {
    let step = helper_step(
        "lookups",
        &[(NAME_VARIABLE, "first.kizz.test"), (COUNT_VARIABLE, "1026")],
        "False",
        "[0]",
    )?;
    let quiet = Project::new()?;
    quiet.kizz_md(&[("Many", &step)])?;
    let run = quiet.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("more lookups"), "{run:?}");

    let project = Project::new()?;
    project.kizz_md(&[("Many", &step)])?;
    let verbose = project.kizz(&["--verbose", "build", "ci"], &[])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    let names = lines_with(&verbose.stdout, "Many: looked up ");
    assert_eq!(names.len(), 1024, "{verbose:?}");
    let after: Vec<&str> = verbose
        .stdout
        .lines()
        .skip_while(|line| !line.starts_with("Many: looked up "))
        .skip(1024)
        .take(1)
        .collect();
    assert_eq!(
        after,
        ["Many: +3 more lookups of names past the first 1024"],
        "{verbose:?}"
    );
    Ok(())
}

/// A soft refusal, a `connect` to port 853 of encrypted DNS, appears under
/// `--verbose` only, after the step line, prefixed like the step's output.
#[test]
fn a_soft_refusal_shows_under_verbose_only() -> TestResult {
    let body = "run(\"bash\", \"-c\", \"(exec 3<>/dev/tcp/127.0.0.1/853) 2>/dev/null; true\", \
                network = False, inline_shell_reason = \"network test: the shell script is the step under \
                test or the simplest stand-in for one\")";
    let quiet = Project::new()?;
    quiet.kizz_md(&[("Encrypted", body)])?;
    let run = quiet.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("refused softly"), "{run:?}");

    let project = Project::new()?;
    project.kizz_md(&[("Encrypted", body)])?;
    let verbose = project.kizz(&["--verbose", "build", "ci"], &[])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    // bash may also try the `nscd` socket, which is refused softly too.
    let refused = lines_with(&verbose.stdout, "Encrypted: refused softly: ");
    assert!(
        refused.contains(&"Encrypted: refused softly: ip TCP 127.0.0.1:853: encrypted DNS"),
        "{verbose:?}"
    );
    Ok(())
}
