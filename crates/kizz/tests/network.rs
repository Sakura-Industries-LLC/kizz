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
//! server of the test resolves and the port 53 allowance of its nameservers.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an environment that holds only
//! `KIZZ_CACHE_DIR`, `PATH` and `KIZZ_TEST_RESOLV_CONF`. That variable names the
//! project's `resolv.conf`, which by default names only the loopback nameserver
//! `127.0.0.1` at a port where nothing listens ([`UNUSED_PORT`]), and which a test
//! of names or of the port 53 allowance rewrites. Every address is on the loopback
//! interface, and no test reads the machine's resolver configuration.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket},
    path::PathBuf,
    process::{Command, Stdio},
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
        let default_resolv_conf =
            format!("{UNUSED_PORT}:{}", self.root.join("resolv.conf").display());
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner", "build", "ci"])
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
            &format!("run(\"bash\", \"-c\", \"echo datagram > /dev/udp/127.0.0.1/{port}\")"),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\")"),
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
             expect = [0])"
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
             fs.exists(\"allow.txt\"), expect = [0])"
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
                 [\"{rule}\"], expect = [0])"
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
             [\"TCP:[::1/128]:{port}\"], expect = [0])"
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
         expect = [0])"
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
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\")"),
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

/// Q5 and D6 through the binary: with `KIZZ_TEST_RESOLV_CONF` naming the
/// nameserver 127.0.0.3, an empty list lets a step send a UDP datagram to
/// 127.0.0.3:53, which needs no listener, and denies one to 127.0.0.4:53, which
/// the file does not name; the allowance comes from the file of the variable, not
/// from `/etc/resolv.conf`.
#[test]
fn the_port_53_allowance_follows_the_test_resolver_configuration() -> TestResult {
    let send = |address: &str| -> TestResult<Run> {
        let project = Project::new()?;
        let resolv_conf = project.resolv_conf(&["127.0.0.3"], 53)?;
        project.kizz_md(&[(
            "Send",
            &format!(
                "run(\"bash\", \"-c\", \"echo query > /dev/udp/{address}/53\", network = [], \
                 expect = [0])"
            ),
        )])?;
        project.build_with(&[("KIZZ_TEST_RESOLV_CONF", &resolv_conf)])
    };

    let allowed = send("127.0.0.3")?;
    if skipped_uninspectable(&allowed)? {
        return Ok(());
    }
    assert_eq!(allowed.status, Some(0), "{allowed:?}");
    assert!(!allowed.stdout.contains("denied"), "{allowed:?}");

    let denied = send("127.0.0.4")?;
    assert_eq!(denied.status, Some(1), "{denied:?}");
    assert!(
        denied
            .stdout
            .contains("network call denied: connect to UDP 127.0.0.4:53"),
        "{denied:?}"
    );
    Ok(())
}
