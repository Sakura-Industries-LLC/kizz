// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of DNS interception through the built binary, which fill the
//! cases of the test matrix that the tests of the crates and of `network.rs` do
//! not hold: a single-label listed name that glibc's `getaddrinfo` looks up with
//! a search domain; a client that emulates musl, which sends one query to every
//! server from one unconnected UDP socket and keeps only the replies whose source
//! is a server it asked; a client that emulates Go's pure resolver, with a
//! connected UDP socket and `write` and `read`; DNS over TCP after a truncated
//! answer over UDP; the alias, SVCB-hint and CNAME cases of a listed name; a
//! resolver bypass to `8.8.8.8:53`; `kizz execute`'s refusal of the resolver
//! sockets; glibc's fallback to DNS when the `nscd` socket is refused; an IPv6
//! nameserver without `::1`; the step key, which no DNS server
//! or list changes; and two parallel builds on one cache.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an environment that holds only
//! `KIZZ_CACHE_DIR`, `PATH`, `KIZZ_TEST_RESOLV_CONF` and the variables that the
//! test names. `KIZZ_TEST_RESOLV_CONF` names the project's `resolv.conf`, whose
//! nameserver is `127.0.0.1` at the port of the test's own upstream DNS server
//! ([`upstream`]), over UDP and TCP. Every query that a command sends to port 53,
//! whatever its server, goes to the command's endpoint on loopback, so no packet
//! leaves the machine. The steps run this test executable as a helper program
//! ([`helper_process`]) in the mode that a test names.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "test code: the tests assert and print notices"
)]

use std::{
    error::Error,
    ffi::CString,
    fmt::Write as _,
    fs,
    io::{self, Read as _, Write as _},
    mem,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::{
        fd::AsRawFd as _,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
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

/// The variable that makes [`helper_process`] act as a helper program, with the
/// mode that it names.
const HELPER_VARIABLE: &str = "KIZZ_DNS_TEST_HELPER";

/// The variable that gives a helper the queries that it sends, each as
/// `TYPE NAME SERVER`, separated by `;`.
const QUERIES_VARIABLE: &str = "KIZZ_DNS_TEST_QUERIES";

/// The variable that gives a helper the name that it looks up.
const NAME_VARIABLE: &str = "KIZZ_DNS_TEST_NAME";

/// The variable that gives a helper its DNS servers, `ADDRESS:PORT`, separated
/// by commas.
const SERVERS_VARIABLE: &str = "KIZZ_DNS_TEST_SERVERS";

/// The variable that gives a helper the addresses, `ADDRESS:PORT`, separated by
/// commas, to which it connects over TCP at its end, or the port at which the
/// `getaddrinfo` helper connects to the address that it found.
const CONNECT_VARIABLE: &str = "KIZZ_DNS_TEST_CONNECT";

/// The file in the project directory in which a helper writes what it found.
const OUTPUT_FILE: &str = "found.txt";

/// The variable that names another file than [`OUTPUT_FILE`] for a helper to
/// write, so that two steps of one project write files of their own.
const OUTPUT_VARIABLE: &str = "KIZZ_DNS_TEST_OUTPUT";

/// The variable that names a Unix socket to which the `sockets` helper also
/// connects.
const UNIX_VARIABLE: &str = "KIZZ_DNS_TEST_UNIX";

/// The variable that names a directory that the `getaddrinfo` helper binds over
/// `/var` in its mount namespace, so that glibc's `nscd` client finds the
/// test's stand-in socket at `/var/run/nscd/socket`.
const VAR_VARIABLE: &str = "KIZZ_DNS_TEST_VAR";

/// The path at which glibc's `nscd` client connects.
const NSCD_SOCKET: &str = "/var/run/nscd/socket";

/// The exit status of the `getaddrinfo` helper when the lookup fails.
const LOOKUP_FAILED: i32 = 3;

/// What the `getaddrinfo` helper writes, and then stops, when it may not make a
/// mount namespace in which to give itself the test's resolver configuration.
const NO_NAMESPACE: &str = "no mount namespace";

/// How long a helper waits for a reply.
const REPLY_WAIT: Duration = Duration::from_secs(10);

/// The record type A.
const TYPE_A: u16 = 1;
/// The record type CNAME.
const TYPE_CNAME: u16 = 5;
/// The record type SVCB.
const TYPE_SVCB: u16 = 64;
/// The record type HTTPS.
const TYPE_HTTPS: u16 = 65;

/// The number of A records of [`BIG_NAME`], too many for a UDP answer of 512
/// bytes.
const BIG_COUNT: u8 = 60;

/// The name whose answer is too large for UDP.
const BIG_NAME: &str = "big.kizz.test";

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

impl From<Output> for Run {
    fn from(output: Output) -> Self {
        Self {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

/// A project in a temporary directory, with the `resolv.conf` of the test's
/// upstream server, and the cache that its runs use.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: PathBuf,
    /// The value of `KIZZ_TEST_RESOLV_CONF` of every run.
    resolv_conf: String,
}

impl Project {
    /// An empty project whose `resolv.conf` names `127.0.0.1` at `port`, with
    /// the cache `cache`.
    fn new(
        port: u16,
        cache: &Path,
    ) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let file = root.join("resolv.conf");
        fs::write(&file, "nameserver 127.0.0.1\n")?;
        fs::write(root.join("nsswitch.conf"), "hosts: dns\n")?;
        Ok(Self {
            _dir: dir,
            resolv_conf: format!("{port}:{}", file.display()),
            root,
            cache: cache.to_owned(),
        })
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

    /// The command `kizz --color never --no-banner` with `args` in the project,
    /// with the variables `variables` besides `KIZZ_CACHE_DIR`, `PATH` and
    /// `KIZZ_TEST_RESOLV_CONF`, which `variables` may replace.
    fn command(
        &self,
        args: &[&str],
        variables: &[(&str, &str)],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(["--color", "never", "--no-banner"])
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", &self.cache)
            .env("PATH", PATH)
            .env("KIZZ_TEST_RESOLV_CONF", &self.resolv_conf)
            .envs(variables.iter().copied())
            .current_dir(&self.root)
            .stdin(Stdio::null());
        command
    }

    /// Run `kizz` with `args` and `variables`, as [`Project::command`] says.
    fn kizz(
        &self,
        args: &[&str],
        variables: &[(&str, &str)],
    ) -> TestResult<Run> {
        Ok(self.command(args, variables).output()?.into())
    }

    /// Run `kizz build ci` in the project, with `variables`.
    fn build_with(
        &self,
        variables: &[(&str, &str)],
    ) -> TestResult<Run> {
        self.kizz(&["build", "ci"], variables)
    }

    /// Run `kizz build ci` in the project.
    fn build(&self) -> TestResult<Run> {
        self.build_with(&[])
    }

    /// What the helper wrote, one entry for each line.
    fn found(&self) -> TestResult<Vec<String>> {
        Ok(fs::read_to_string(self.root.join(OUTPUT_FILE))?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

/// Whether a build `run` failed only because the tracer could not inspect the
/// socket, as when a seccomp filter installed before kizz's own refuses
/// `pidfd_getfd`, and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, which then skips
/// the test with a notice.
fn skipped_uninspectable(run: &Run) -> TestResult<bool> {
    let skip =
        std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
    let refused = |text: &str| text.contains("socket not inspected");
    if skip && run.status != Some(0) && (refused(&run.stdout) || refused(&run.stderr)) {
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

/// Whether `listener` has a connection waiting, which it accepts.
fn accepted(listener: &TcpListener) -> TestResult<bool> {
    listener.set_nonblocking(true)?;
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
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

// The wire format of DNS, as much as the tests need.

/// Append `name` to `out` as labels, ending with the root.
fn encode_name(
    name: &str,
    out: &mut Vec<u8>,
) {
    for label in name.split('.').filter(|label| !label.is_empty()) {
        out.push(u8::try_from(label.len()).unwrap_or(0));
        out.extend(label.as_bytes());
    }
    out.push(0);
}

/// A query of `kind` for `name` with the ID `id` and recursion desired.
fn query(
    id: u16,
    name: &str,
    kind: u16,
) -> Vec<u8> {
    let mut query = Vec::from(id.to_be_bytes());
    query.extend([0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    encode_name(name, &mut query);
    query.extend(kind.to_be_bytes());
    query.extend([0, 1]);
    query
}

/// The question of `message`: its name, lower-cased, its type, and the offset
/// just past it.
fn question(message: &[u8]) -> Option<(String, u16, usize)> {
    let mut at: usize = 12;
    let mut labels = Vec::new();
    loop {
        let length = usize::from(*message.get(at)?);
        at = at.checked_add(1)?;
        if length == 0 {
            break;
        }
        let end = at.checked_add(length)?;
        labels.push(String::from_utf8_lossy(message.get(at..end)?).to_lowercase());
        at = end;
    }
    let kind = u16::from_be_bytes(message.get(at..at.checked_add(2)?)?.try_into().ok()?);
    Some((labels.join("."), kind, at.checked_add(4)?))
}

/// The 16-bit number at `at` of `message`.
fn number_at(
    message: &[u8],
    at: usize,
) -> Option<u16> {
    Some(u16::from_be_bytes(
        message.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

/// What a reply says: its response code, its number of answers, whether it is
/// truncated, and the IPv4 addresses of its A records.
#[derive(Debug)]
struct Reply {
    /// The response code.
    code: u8,
    /// The number of answers.
    answers: u16,
    /// Whether the truncation bit is set.
    truncated: bool,
    /// The addresses of its A records, in order.
    addresses: Vec<Ipv4Addr>,
}

impl Reply {
    /// Read `message`, a reply to one question.
    fn read(message: &[u8]) -> Option<Self> {
        let flags = *message.get(2)?;
        let code = message.get(3)? & 0x0F;
        let answers = number_at(message, 6)?;
        let (_, _, mut at) = question(message)?;
        let mut addresses = Vec::new();
        for _ in 0..answers {
            // The owner: a pointer, or labels.
            if message.get(at)? & 0xC0 == 0xC0 {
                at = at.checked_add(2)?;
            } else {
                while *message.get(at)? != 0 {
                    at = at
                        .checked_add(usize::from(*message.get(at)?))?
                        .checked_add(1)?;
                }
                at = at.checked_add(1)?;
            }
            let kind = number_at(message, at)?;
            let length = usize::from(number_at(message, at.checked_add(8)?)?);
            let data = at.checked_add(10)?;
            let end = data.checked_add(length)?;
            if kind == TYPE_A {
                let octets: [u8; 4] = message.get(data..end)?.try_into().ok()?;
                addresses.push(Ipv4Addr::from(octets));
            }
            at = end;
        }
        Some(Self {
            code,
            answers,
            truncated: flags & 0x02 != 0,
            addresses,
        })
    }

    /// The reply as a helper writes it.
    fn text(&self) -> String {
        format!(
            "code={} answers={} tc={}",
            self.code,
            self.answers,
            u8::from(self.truncated)
        )
    }
}

/// The records of the test's upstream server for `name` and `kind`, each as
/// its type and data, or `None` for a name that it does not know.
fn records(
    name: &str,
    kind: u16,
) -> Option<Vec<(u16, Vec<u8>)>> {
    let address = |octets: [u8; 4]| vec![(TYPE_A, octets.to_vec())];
    let records = match (name, kind) {
        ("svc" | "svc.kizz.test", TYPE_A) => address([127, 0, 0, 1]),
        ("cname-target.kizz.test", TYPE_A) => address([127, 0, 0, 3]),
        ("alias-target.kizz.test", TYPE_A) => address([127, 0, 0, 4]),
        (BIG_NAME, TYPE_A) => {
            (0..BIG_COUNT)
                .map(|index| (TYPE_A, vec![127, 0, 1, index]))
                .collect()
        },
        ("svc.kizz.test", TYPE_CNAME) => {
            let mut target = Vec::new();
            encode_name("cname-target.kizz.test", &mut target);
            vec![(TYPE_CNAME, target)]
        },
        ("svc.kizz.test", TYPE_HTTPS) => {
            // Priority 1, the target `.`, and the `ipv4hint` 127.0.0.2.
            vec![(TYPE_HTTPS, vec![0, 1, 0, 0, 4, 0, 4, 127, 0, 0, 2])]
        },
        ("svc.kizz.test", TYPE_SVCB) => {
            // Priority 0, the alias form, with its target.
            let mut data = vec![0, 0];
            encode_name("alias-target.kizz.test", &mut data);
            vec![(TYPE_SVCB, data)]
        },
        (
            "svc"
            | "svc.kizz.test"
            | "cname-target.kizz.test"
            | "alias-target.kizz.test"
            | BIG_NAME,
            _,
        ) => Vec::new(),
        _ => return None,
    };
    Some(records)
}

/// The answer of the test's upstream server to `query`, over UDP when `udp`:
/// the records of [`records`], each with the TTL 60, `NXDOMAIN` for a name
/// that it does not know, and, over UDP, an empty truncated answer for
/// [`BIG_NAME`]; `None` for what is no query.
fn upstream_answer(
    query: &[u8],
    udp: bool,
) -> Option<Vec<u8>> {
    let id = query.get(..2)?;
    let (name, kind, end) = question(query)?;
    let found = records(&name, kind);
    let truncated = udp && name == BIG_NAME && kind == TYPE_A;
    let answers = if truncated {
        Vec::new()
    } else {
        found.clone().unwrap_or_default()
    };
    let mut reply = Vec::from(id);
    reply.push(if truncated { 0x83 } else { 0x81 });
    reply.push(if found.is_some() { 0x80 } else { 0x83 });
    reply.extend([0, 1]);
    reply.extend(u16::try_from(answers.len()).ok()?.to_be_bytes());
    reply.extend([0, 0, 0, 0]);
    reply.extend(query.get(12..end)?);
    for (kind, data) in answers {
        reply.extend([0xC0, 12]);
        reply.extend(kind.to_be_bytes());
        reply.extend([0, 1, 0, 0, 0, 60]);
        reply.extend(u16::try_from(data.len()).ok()?.to_be_bytes());
        reply.extend(data);
    }
    Some(reply)
}

/// Answer the DNS messages of one TCP connection of the upstream server, each
/// with its two-byte length, until the client closes it.
fn serve_tcp_connection(mut stream: TcpStream) -> io::Result<()> {
    loop {
        let mut length = [0_u8; 2];
        if stream.read_exact(&mut length).is_err() {
            return Ok(());
        }
        let mut message = vec![0_u8; usize::from(u16::from_be_bytes(length))];
        stream.read_exact(&mut message)?;
        let Some(reply) = upstream_answer(&message, false) else {
            return Ok(());
        };
        let length = u16::try_from(reply.len()).map_err(io::Error::other)?;
        stream.write_all(&length.to_be_bytes())?;
        stream.write_all(&reply)?;
    }
}

/// Start the test's upstream DNS server of [`upstream_answer`] on one loopback
/// port, over UDP and TCP, on threads that answer until the test process ends;
/// give the port and the count of the queries that it got over UDP.
fn upstream() -> TestResult<(u16, Arc<AtomicUsize>)> {
    let (socket, listener) = (0..20)
        .find_map(|_| {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
            let port = socket.local_addr().ok()?.port();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok()?;
            Some((socket, listener))
        })
        .ok_or("no port free for both UDP and TCP")?;
    let port = socket.local_addr()?.port();
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    std::thread::Builder::new()
        .name("upstream dns over udp".to_owned())
        .spawn(move || {
            let mut buffer = [0_u8; 1500];
            while let Ok((length, peer)) = socket.recv_from(&mut buffer) {
                counted.fetch_add(1, Ordering::SeqCst);
                if let Some(reply) = buffer
                    .get(..length)
                    .and_then(|query| upstream_answer(query, true))
                {
                    drop(socket.send_to(&reply, peer));
                }
            }
        })?;
    std::thread::Builder::new()
        .name("upstream dns over tcp".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(std::thread::spawn(move || serve_tcp_connection(stream)));
            }
        })?;
    Ok((port, count))
}

/// Three TCP listeners at one port, on `127.0.0.2`, `127.0.0.3` and
/// `127.0.0.4`, and the port.
fn listeners_at_one_port() -> TestResult<([TcpListener; 3], u16)> {
    for _ in 0..20 {
        let first = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), 0))?;
        let port = first.local_addr()?.port();
        let others = [3, 4].map(|last| TcpListener::bind((Ipv4Addr::new(127, 0, 0, last), port)));
        if let [Ok(second), Ok(third)] = others {
            return Ok(([first, second, third], port));
        }
    }
    Err("no port free on 127.0.0.2, 127.0.0.3 and 127.0.0.4".into())
}

// The helper programs.

/// Act as a helper program when [`HELPER_VARIABLE`] says so, and do nothing
/// otherwise; see the function of each mode.
#[test]
fn helper_process() {
    let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
        return;
    };
    let outcome = match mode.to_str() {
        Some("getaddrinfo") => {
            let status = helper_getaddrinfo();
            drop(io::stderr().flush());
            // SAFETY: `_exit` ends the helper at once with its status.
            unsafe { libc::_exit(status) };
        },
        Some("udp") => helper_udp(),
        Some("musl") => helper_musl(),
        Some("go") => helper_go(),
        Some("tcp") => helper_tcp(),
        Some("sockets") => helper_sockets(),
        _ => Err("unknown helper mode".into()),
    };
    let status = match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("helper {mode:?}: {error}");
            1
        },
    };
    drop(io::stderr().flush());
    // SAFETY: `_exit` ends the helper at once with its status, without running
    // the test harness's handlers, which the helper does not need.
    unsafe { libc::_exit(status) };
}

/// Write `lines` to the file of [`OUTPUT_VARIABLE`], or to [`OUTPUT_FILE`],
/// then connect over TCP to each address of [`CONNECT_VARIABLE`].
fn finish(lines: &[String]) -> TestResult {
    let output = std::env::var(OUTPUT_VARIABLE).unwrap_or_else(|_| OUTPUT_FILE.to_owned());
    fs::write(output, lines.join("\n"))?;
    let targets = std::env::var(CONNECT_VARIABLE).unwrap_or_default();
    for target in targets.split(',').filter(|target| !target.is_empty()) {
        TcpStream::connect(target.parse::<SocketAddr>()?)?;
    }
    Ok(())
}

/// An unconnected UDP socket of the family of `server`, on any port.
fn socket_for(server: SocketAddr) -> io::Result<UdpSocket> {
    let socket = if server.is_ipv4() {
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?
    } else {
        UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))?
    };
    socket.set_read_timeout(Some(REPLY_WAIT))?;
    Ok(socket)
}

/// The `udp` helper: for each query of [`QUERIES_VARIABLE`], send it with
/// `sendto` from an unconnected UDP socket to its server and wait for the reply,
/// and write `TYPE NAME: code=R answers=N tc=T from=SOURCE`, or
/// `TYPE NAME: send failed with errno E` when the send fails; then connect.
fn helper_udp() -> TestResult {
    let queries = std::env::var(QUERIES_VARIABLE)?;
    let mut lines = Vec::new();
    for (index, entry) in queries.split(';').enumerate() {
        let mut fields = entry.split(' ');
        let (Some(kind), Some(name), Some(server)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("malformed query {entry}").into());
        };
        let server: SocketAddr = server.parse()?;
        let socket = socket_for(server)?;
        let id = u16::try_from(index)?;
        if let Err(error) = socket.send_to(&query(id, name, kind.parse()?), server) {
            let errno = error.raw_os_error().unwrap_or(0);
            lines.push(format!("{kind} {name}: send failed with errno {errno}"));
            continue;
        }
        let mut buffer = [0_u8; 1500];
        let (length, source) = socket.recv_from(&mut buffer)?;
        let reply = buffer
            .get(..length)
            .and_then(Reply::read)
            .ok_or("an unreadable reply")?;
        lines.push(format!("{kind} {name}: {} from={source}", reply.text()));
    }
    finish(&lines)
}

/// The `musl` helper, which does what musl's resolver does: send one A query
/// for [`NAME_VARIABLE`] with `sendto` from one unconnected UDP socket to every
/// server of [`SERVERS_VARIABLE`], then receive one reply for each with
/// `recvfrom` and keep it only when its source is a server that it asked;
/// write `code=R answers=N tc=T from=SOURCE kept` or `… dropped` for each;
/// then connect.
fn helper_musl() -> TestResult {
    let name = std::env::var(NAME_VARIABLE)?;
    let servers: Vec<SocketAddr> = std::env::var(SERVERS_VARIABLE)?
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_read_timeout(Some(REPLY_WAIT))?;
    let message = query(0x6D75, &name, TYPE_A);
    for server in &servers {
        socket.send_to(&message, server)?;
    }
    let mut lines = Vec::new();
    for _ in &servers {
        let mut buffer = [0_u8; 1500];
        let (length, source) = socket.recv_from(&mut buffer)?;
        let reply = buffer
            .get(..length)
            .and_then(Reply::read)
            .ok_or("an unreadable reply")?;
        let verdict = if servers.contains(&source) {
            "kept"
        } else {
            "dropped"
        };
        lines.push(format!("{} from={source} {verdict}", reply.text()));
    }
    lines.sort_unstable();
    finish(&lines)
}

/// The `go` helper, which does what Go's pure resolver does: `connect` a UDP
/// socket to the first server of [`SERVERS_VARIABLE`], send one A query for
/// [`NAME_VARIABLE`] with `write`, and read the reply with `read`; write
/// `code=R answers=N tc=T address=ADDRESS`; then connect.
fn helper_go() -> TestResult {
    let name = std::env::var(NAME_VARIABLE)?;
    let server: SocketAddr = std::env::var(SERVERS_VARIABLE)?.parse()?;
    let socket = socket_for(server)?;
    socket.connect(server)?;
    let message = query(0x676F, &name, TYPE_A);
    let fd = socket.as_raw_fd();
    // SAFETY: `message` is readable for its length, and `fd` is the socket's.
    let written = unsafe { libc::write(fd, message.as_ptr().cast(), message.len()) };
    if usize::try_from(written).ok() != Some(message.len()) {
        return Err(io::Error::last_os_error().into());
    }
    let mut buffer = [0_u8; 1500];
    // SAFETY: `buffer` is writable for its length, and `fd` is the socket's.
    let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    let length = usize::try_from(read).map_err(|_| io::Error::last_os_error())?;
    let reply = buffer
        .get(..length)
        .and_then(Reply::read)
        .ok_or("an unreadable reply")?;
    let address = reply
        .addresses
        .first()
        .map_or_else(|| "none".to_owned(), ToString::to_string);
    finish(&[format!("{} address={address}", reply.text())])
}

/// The `tcp` helper: send one A query for [`NAME_VARIABLE`] over UDP to the
/// server of [`SERVERS_VARIABLE`], then the same query over TCP, as a resolver
/// does after a truncated answer; write `udp code=R answers=N tc=T` and
/// `tcp code=R answers=N tc=T addresses=COUNT`; then connect.
fn helper_tcp() -> TestResult {
    let name = std::env::var(NAME_VARIABLE)?;
    let server: SocketAddr = std::env::var(SERVERS_VARIABLE)?.parse()?;
    let message = query(0x7463, &name, TYPE_A);
    let socket = socket_for(server)?;
    socket.send_to(&message, server)?;
    let mut buffer = [0_u8; 1500];
    let (length, _) = socket.recv_from(&mut buffer)?;
    let over_udp = buffer
        .get(..length)
        .and_then(Reply::read)
        .ok_or("an unreadable reply over UDP")?;

    let mut stream = TcpStream::connect(server)?;
    stream.set_read_timeout(Some(REPLY_WAIT))?;
    stream.write_all(&u16::try_from(message.len())?.to_be_bytes())?;
    stream.write_all(&message)?;
    let mut length = [0_u8; 2];
    stream.read_exact(&mut length)?;
    let mut whole = vec![0_u8; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut whole)?;
    let over_tcp = Reply::read(&whole).ok_or("an unreadable reply over TCP")?;
    finish(&[
        format!("udp {}", over_udp.text()),
        format!(
            "tcp {} addresses={}",
            over_tcp.text(),
            over_tcp.addresses.len()
        ),
    ])
}

/// The `sockets` helper: connect to the sockets of `systemd-resolved` and of
/// `nscd`, whatever the result, as glibc's `nss-resolve` and `nscd` client do,
/// and then to the Unix socket of [`UNIX_VARIABLE`] when it is set.
fn helper_sockets() -> TestResult {
    let mut lines = Vec::new();
    let other = std::env::var(UNIX_VARIABLE).ok();
    for path in [
        "/run/systemd/resolve/io.systemd.Resolve",
        "/run/nscd/socket",
    ]
    .into_iter()
    .chain(other.as_deref())
    {
        let errno = UnixStream::connect(path)
            .err()
            .and_then(|error| error.raw_os_error())
            .unwrap_or(0);
        lines.push(format!("{path}: errno {errno}"));
    }
    finish(&lines)
}

/// The `getaddrinfo` helper: the work runs in a child process, which has a
/// single thread, as `unshare` needs, and whose status this returns. The child
/// binds the files `resolv.conf` and `nsswitch.conf` of its working directory
/// over those of `/etc`, in a mount namespace of its own, so that glibc asks the
/// test's nameserver by DNS alone, with the search domain of `LOCALDOMAIN` in
/// its environment.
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
        drop(io::stderr().flush());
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
    source: &Path,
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

/// The work of [`helper_getaddrinfo`] in its child process, and its status:
/// look [`NAME_VARIABLE`] up with `getaddrinfo`, write the address found, and
/// connect over TCP to it at the port of [`CONNECT_VARIABLE`]; or
/// [`LOOKUP_FAILED`], after writing the error, when the lookup fails.
fn resolve_in_own_namespace() -> TestResult<i32> {
    let port: u16 = std::env::var(CONNECT_VARIABLE)?.parse()?;
    let name = CString::new(std::env::var(NAME_VARIABLE)?)?;
    let cwd = std::env::current_dir()?;
    if !own_mount_namespace() {
        fs::write(cwd.join(NO_NAMESPACE), "")?;
        return Ok(0);
    }
    bind_over(&cwd.join("resolv.conf"), "/etc/resolv.conf")?;
    bind_over(&cwd.join("nsswitch.conf"), "/etc/nsswitch.conf")?;
    if let Ok(var) = std::env::var(VAR_VARIABLE) {
        bind_over(Path::new(&var), "/var")?;
    }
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
        fs::write(cwd.join(OUTPUT_FILE), format!("failed: {ret}"))?;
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
    fs::write(cwd.join(OUTPUT_FILE), format!("found: {address}"))?;
    TcpStream::connect((address, port))?;
    Ok(0)
}

// The tests.

/// D10, glibc and Q13: a step whose list names the single-label name `svc`
/// runs a helper whose glibc `getaddrinfo` looks `svc` up with the search
/// domain `kizz.test` of `LOCALDOMAIN` in the helper's environment. glibc asks
/// `svc.kizz.test` first, which the list does not name, and then `svc`, which
/// the command's endpoint answers from kizz's name cache; the helper connects
/// to the address.
#[test]
fn a_single_label_listed_name_resolves_with_a_search_domain() -> TestResult {
    let (port, _) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port().to_string();
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Search",
        &helper_step(
            "getaddrinfo",
            &[
                (NAME_VARIABLE, "svc"),
                (CONNECT_VARIABLE, &target),
                ("LOCALDOMAIN", "kizz.test"),
            ],
            &format!("[\"TCP:svc:{target}\"]"),
            &format!("[0, {LOOKUP_FAILED}]"),
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? || skipped_no_namespace(&project)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(project.found()?, ["found: 127.0.0.1"], "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// D10, musl, and the reply-source rewrite: a helper that does what musl does
/// sends one query for the listed `svc.kizz.test` from one unconnected UDP
/// socket to `127.0.0.1:53` and `127.0.0.2:53`; each reaches an endpoint of the
/// command, whose reply reads as coming from the server that it was sent to, so
/// that the helper keeps both; the helper then connects to the answered address.
#[test]
fn a_musl_style_client_keeps_the_reply_of_every_server() -> TestResult {
    let (port, _) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port();
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Musl",
        &helper_step(
            "musl",
            &[
                (NAME_VARIABLE, "svc.kizz.test"),
                (SERVERS_VARIABLE, "127.0.0.1:53,127.0.0.2:53"),
                (CONNECT_VARIABLE, &format!("127.0.0.1:{target}")),
            ],
            &format!("[\"TCP:svc.kizz.test:{target}\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        project.found()?,
        [
            "code=0 answers=1 tc=0 from=127.0.0.1:53 kept",
            "code=0 answers=1 tc=0 from=127.0.0.2:53 kept",
        ],
        "{run:?}"
    );
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// D10, Go: a helper that does what Go's pure resolver does connects a UDP
/// socket to `127.0.0.1:53`, writes its query for the listed `svc.kizz.test`
/// and reads the answer, which the command's endpoint gives, and connects to
/// the answered address.
#[test]
fn a_go_style_client_reads_the_answer_on_a_connected_socket() -> TestResult {
    let (port, _) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port();
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Go",
        &helper_step(
            "go",
            &[
                (NAME_VARIABLE, "svc.kizz.test"),
                (SERVERS_VARIABLE, "127.0.0.1:53"),
                (CONNECT_VARIABLE, &format!("127.0.0.1:{target}")),
            ],
            &format!("[\"TCP:svc.kizz.test:{target}\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        project.found()?,
        ["code=0 answers=1 tc=0 address=127.0.0.1"],
        "{run:?}"
    );
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// D10, DNS over TCP: the upstream server truncates its UDP answer for the
/// listed `big.kizz.test`, whose 60 addresses need TCP, so kizz asks again over
/// TCP. The helper's UDP query to `127.0.0.1:53` gets a truncated answer from
/// the command's endpoint, and its query over TCP to the same server gets all
/// 60 addresses.
#[test]
fn a_large_answer_is_truncated_over_udp_and_whole_over_tcp() -> TestResult {
    let (port, _) = upstream()?;
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Big",
        &helper_step(
            "tcp",
            &[
                (NAME_VARIABLE, BIG_NAME),
                (SERVERS_VARIABLE, "127.0.0.1:53"),
            ],
            &format!("[\"TCP:{BIG_NAME}:9\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    let found = project.found()?;
    let [udp, tcp] = found.as_slice() else {
        return Err(format!("expected two lines: {found:?} {run:?}").into());
    };
    assert!(
        udp.starts_with("udp code=0 ") && udp.ends_with(" tc=1"),
        "{found:?}"
    );
    assert_eq!(
        tcp,
        &format!("tcp code=0 answers={BIG_COUNT} tc=0 addresses={BIG_COUNT}"),
        "{run:?}"
    );
    Ok(())
}

/// D10, the cases of a listed name end to end, under a list that names
/// `svc.kizz.test` at one port: its A query is answered; its HTTPS query is
/// forwarded to the nameserver, whose `ipv4hint` 127.0.0.2 becomes allowed; its
/// CNAME query is forwarded, and the CNAME target `cname-target.kizz.test`
/// becomes a name that the endpoint answers, with 127.0.0.3; its SVCB query is
/// forwarded, and the alias target `alias-target.kizz.test` likewise, with
/// 127.0.0.4; the unlisted `other.kizz.test` is refused. The helper then
/// connects to the three addresses at the listed port, which are allowed.
#[test]
fn listed_unlisted_alias_svcb_hint_and_cname_end_to_end() -> TestResult {
    let (port, _) = upstream()?;
    let (listeners, target) = listeners_at_one_port()?;
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    let queries = [
        (TYPE_A, "svc.kizz.test"),
        (TYPE_HTTPS, "svc.kizz.test"),
        (TYPE_CNAME, "svc.kizz.test"),
        (TYPE_A, "cname-target.kizz.test"),
        (TYPE_SVCB, "svc.kizz.test"),
        (TYPE_A, "alias-target.kizz.test"),
        (TYPE_A, "other.kizz.test"),
    ]
    .map(|(kind, name)| format!("{kind} {name} 127.0.0.1:53"))
    .join(";");
    let connect = format!("127.0.0.2:{target},127.0.0.3:{target},127.0.0.4:{target}");
    project.kizz_md(&[(
        "Cases",
        &helper_step(
            "udp",
            &[(QUERIES_VARIABLE, &queries), (CONNECT_VARIABLE, &connect)],
            &format!("[\"TCP:svc.kizz.test:{target}\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    let from = "tc=0 from=127.0.0.1:53";
    assert_eq!(
        project.found()?,
        [
            format!("1 svc.kizz.test: code=0 answers=1 {from}"),
            format!("65 svc.kizz.test: code=0 answers=1 {from}"),
            format!("5 svc.kizz.test: code=0 answers=1 {from}"),
            format!("1 cname-target.kizz.test: code=0 answers=1 {from}"),
            format!("64 svc.kizz.test: code=0 answers=1 {from}"),
            format!("1 alias-target.kizz.test: code=0 answers=1 {from}"),
            format!("1 other.kizz.test: code=5 answers=0 {from}"),
        ],
        "{run:?}"
    );
    for listener in &listeners {
        assert!(accepted(listener)?, "no connection: {run:?}");
    }
    Ok(())
}

/// D10, resolver bypass: under a list that names `svc.kizz.test`, a query to
/// `8.8.8.8:53` is redirected to the command's endpoint, which answers it from
/// kizz's resolvers, the test's upstream server, with a reply that reads as
/// coming from `8.8.8.8:53`; the unlisted `other.kizz.test` asked there is
/// refused. Nothing leaves the machine: the step is not denied, and the
/// helper connects to the answered address.
#[test]
fn a_bypass_to_another_server_is_answered_from_kizz_s_resolvers() -> TestResult {
    let (port, queries) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port();
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Bypass",
        &helper_step(
            "udp",
            &[
                (
                    QUERIES_VARIABLE,
                    "1 svc.kizz.test 8.8.8.8:53;1 other.kizz.test 8.8.8.8:53",
                ),
                (CONNECT_VARIABLE, &format!("127.0.0.1:{target}")),
            ],
            &format!("[\"TCP:svc.kizz.test:{target}\"]"),
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("denied"), "{run:?}");
    assert_eq!(
        project.found()?,
        [
            "1 svc.kizz.test: code=0 answers=1 tc=0 from=8.8.8.8:53",
            "1 other.kizz.test: code=5 answers=0 tc=0 from=8.8.8.8:53",
        ],
        "{run:?}"
    );
    assert!(queries.load(Ordering::SeqCst) > 0, "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// The targets of the soft refusals of resolver sockets in the JSON report
/// `report`.
fn refused_resolver_sockets(report: &str) -> TestResult<Vec<String>> {
    let report: serde_json::Value = serde_json::from_str(report)?;
    let refusals = report
        .pointer("/commands/0/refusals")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(refusals
        .iter()
        .filter(|refusal| refusal.get("kind") == Some(&serde_json::json!("resolver_socket")))
        .filter_map(|refusal| refusal.get("target")?.as_str().map(str::to_owned))
        .collect())
}

/// Q1 through `kizz execute`: a command's `connect` to the socket of
/// `systemd-resolved` and to that of `nscd` is refused softly, always, and the
/// report lists both as `resolver_socket` refusals; its `connect` to a socket that
/// the test bound in the project connects. The command ends normally. The
/// removed variables `KIZZ_ALLOW_NSS_RESOLVE` and `KIZZ_ALLOW_NSCD_SOCKETS` change
/// nothing.
#[test]
fn kizz_execute_refuses_both_resolver_sockets() -> TestResult {
    let (port, _) = upstream()?;
    let helper = std::env::current_exe()?;
    let helper = helper
        .to_str()
        .ok_or("the test executable's path is not UTF-8")?;
    for removed in [
        &[][..],
        &[
            ("KIZZ_ALLOW_NSS_RESOLVE", "1"),
            ("KIZZ_ALLOW_NSCD_SOCKETS", "1"),
        ][..],
    ] {
        let cache = tempfile::tempdir()?;
        let project = Project::new(port, cache.path())?;
        let other = project.root.join("other.sock");
        let listener = UnixListener::bind(&other)?;
        listener.set_nonblocking(true)?;
        let other = other.to_str().ok_or("the project's path is not UTF-8")?;
        let mut variables = vec![(HELPER_VARIABLE, "sockets"), (UNIX_VARIABLE, other)];
        variables.extend_from_slice(removed);
        let run = project.kizz(
            &[
                "execute",
                "--json",
                "--output=report.json",
                "--",
                helper,
                "helper_process",
                "--exact",
                "--test-threads=1",
            ],
            &variables,
        )?;
        assert_eq!(run.status, Some(0), "{removed:?}: {run:?}");
        let report = fs::read_to_string(project.root.join("report.json"))?;
        let mut found = refused_resolver_sockets(&report)?;
        found.sort_unstable();
        assert_eq!(
            found,
            [
                "/run/nscd/socket",
                "/run/systemd/resolve/io.systemd.Resolve"
            ],
            "{removed:?}: {report}"
        );
        assert!(
            project.found()?.contains(&format!("{other}: errno 0")),
            "{removed:?}: {run:?}"
        );
        assert!(
            listener.accept().is_ok(),
            "{removed:?}: the listener accepted nothing"
        );
    }
    Ok(())
}

/// S1's resolver fallback with glibc's `nscd` client, in the `getaddrinfo`
/// helper's own mount namespace, where a directory of the project is bound over
/// `/var` so that `/var/run/nscd/socket` is a stand-in socket that the test bound
/// and that accepts and closes each connection. With `sockets` unset, the
/// `connect` is refused softly, `kizz why` lists it, and glibc falls back to DNS,
/// which kizz intercepts: the listed name resolves and the helper connects. With
/// `sockets = ["/var/run/nscd/socket"]`, as `resolver_sockets()` allows it, the
/// stand-in is reached, so a real `nscd` would answer outside kizz's
/// interception; the stand-in answers nothing, and glibc again falls back to DNS.
///
/// A glibc built without the `nscd` client (as on Arch Linux) never connects to
/// the socket: nothing is refused, and the lookup goes straight to DNS. The test
/// runs the allowed case first and finds out from it, by
/// [`glibc_contacts_nscd`], whether glibc reached the stand-in. Where it did not,
/// the test prints a `NOTICE` and skips the two assertions specific to `nscd`:
/// the stand-in reached in the allowed case, and `kizz why` listing the refused
/// socket with `sockets` unset. In both cases it still asserts status 0,
/// `found: 127.0.0.1`, the connection to its listener, the stand-in not reached
/// with `sockets` unset, and `svc.kizz.test` answered in the names looked up of
/// `kizz why`. A refusal of the allowed socket always fails the test.
#[test]
fn glibc_falls_back_to_dns_when_the_nscd_socket_is_refused() -> TestResult {
    let test = "glibc_falls_back_to_dns_when_the_nscd_socket_is_refused";
    let (port, _) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port().to_string();
    let mut uses_nscd = false;
    for (sockets, allowed) in [("[\"/var/run/nscd/socket\"]", true), ("False", false)] {
        let cache = tempfile::tempdir()?;
        let project = Project::new(port, cache.path())?;
        let var = project.root.join("var");
        fs::create_dir_all(var.join("run/nscd"))?;
        let stand_in = UnixListener::bind(var.join("run/nscd/socket"))?;
        let reached = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reached);
        std::thread::spawn(move || {
            for stream in stand_in.incoming() {
                drop(stream);
                count.fetch_add(1, Ordering::SeqCst);
            }
        });
        let var = var.to_str().ok_or("the project's path is not UTF-8")?;
        let step = helper_step(
            "getaddrinfo",
            &[
                (NAME_VARIABLE, "svc.kizz.test"),
                (CONNECT_VARIABLE, &target),
                (VAR_VARIABLE, var),
            ],
            &format!("[\"TCP:svc.kizz.test:{target}\"]"),
            "[0]",
        )?
        .replace(", expect = ", &format!(", sockets = {sockets}, expect = "));
        project.kizz_md(&[("Nscd", &step)])?;
        let run = project.build()?;
        if skipped_uninspectable(&run)? || skipped_no_namespace(&project)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{sockets}: {run:?}");
        assert_eq!(project.found()?, ["found: 127.0.0.1"], "{sockets}: {run:?}");
        assert!(accepted(&listener)?, "{sockets}: no connection: {run:?}");
        let why = project.kizz(&["why", "kizz.md:3"], &[])?;
        assert_eq!(why.status, Some(0), "{sockets}: {why:?}");
        assert!(
            answered_svc(&why.stdout),
            "{sockets}: svc.kizz.test was not answered: {why:?}"
        );
        let refused = why.stdout.contains("sockets refused")
            && why.stdout.contains(&format!("Unix socket `{NSCD_SOCKET}`"));
        let stand_in_reached = reached.load(Ordering::SeqCst) > 0;
        if allowed {
            uses_nscd = glibc_contacts_nscd(stand_in_reached, refused)
                .map_err(|error| format!("{sockets}: {error}: {why:?}"))?;
            if uses_nscd {
                assert!(stand_in_reached, "{sockets}: {run:?}");
                assert!(!refused, "{sockets}: {why:?}");
            } else {
                writeln!(
                    io::stderr(),
                    "NOTICE: {test}: this glibc does not contact the nscd socket (it is built \
                     without the nscd client), so the test skipped the stand-in being reached \
                     with the socket allowed and `kizz why` listing the refused socket with \
                     `sockets` unset"
                )?;
            }
        } else {
            assert!(!stand_in_reached, "{sockets}: {run:?}");
            if uses_nscd {
                assert!(refused, "{sockets}: {why:?}");
            }
        }
    }
    Ok(())
}

/// Whether `text`, the output of `kizz why` for a step, lists `svc.kizz.test`
/// answered with `127.0.0.1` under `names looked up:`.
fn answered_svc(text: &str) -> bool {
    text.split_once("names looked up:")
        .is_some_and(|(_, names)| {
            names
                .lines()
                .any(|line| line.trim_start().starts_with("svc.kizz.test: 127.0.0.1"))
        })
}

/// The decision of `glibc_falls_back_to_dns_when_the_nscd_socket_is_refused`,
/// from the observations of its allowed case: whether the stand-in was reached,
/// and whether `kizz why` listed the `nscd` socket as refused. A refusal of the
/// allowed socket is a defect of kizz and an error, never a reason to skip.
/// Otherwise the `nscd` assertions apply exactly when glibc reached the stand-in.
fn glibc_contacts_nscd(
    reached: bool,
    refused: bool,
) -> Result<bool, String> {
    if refused {
        return Err(format!(
            "kizz refused `{NSCD_SOCKET}` although `sockets` allows it"
        ));
    }
    Ok(reached)
}

/// The decision of the `nscd` test: with this container's glibc, which reached
/// the stand-in, the `nscd` assertions apply; with a glibc without the `nscd`
/// client, which never connects, they are skipped; and a refusal of the allowed
/// socket is an error with or without the client.
#[test]
fn the_nscd_decision_skips_only_for_a_glibc_that_never_connects() {
    assert_eq!(glibc_contacts_nscd(true, false), Ok(true));
    assert_eq!(glibc_contacts_nscd(false, false), Ok(false));
    assert!(glibc_contacts_nscd(false, true).is_err());
    assert!(glibc_contacts_nscd(true, true).is_err());
}

/// D2 for an IPv6 nameserver when `::1` is not available: the helper's query to
/// `[2001:db8::1]:53` is refused softly, and its query to the next server,
/// `127.0.0.1:53`, is answered. Where the machine has `::1`, every IPv6 server
/// has an endpoint, so the case is shown only by the tests of the endpoint and
/// of the tracer, with a notice.
#[test]
fn an_ipv6_nameserver_without_ipv6_loopback_moves_to_the_next_server() -> TestResult {
    let test = "an_ipv6_nameserver_without_ipv6_loopback_moves_to_the_next_server";
    if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
        writeln!(
            io::stderr(),
            "NOTICE: {test}: this machine has ::1, so every IPv6 server gets an endpoint; the \
             case is shown at the level of the endpoint by \
             an_ipv6_server_without_ipv6_loopback_gets_no_address and of the tracer by \
             an_ipv6_server_without_an_endpoint_moves_the_resolver_to_the_next_server"
        )?;
        return Ok(());
    }
    let (port, _) = upstream()?;
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    project.kizz_md(&[(
        "Six",
        &helper_step(
            "udp",
            &[(
                QUERIES_VARIABLE,
                "1 svc.kizz.test [2001:db8::1]:53;1 svc.kizz.test 127.0.0.1:53",
            )],
            "[\"TCP:svc.kizz.test:9\"]",
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        project.found()?,
        [
            format!(
                "1 svc.kizz.test: send failed with errno {}",
                libc::ECONNREFUSED
            ),
            "1 svc.kizz.test: code=0 answers=1 tc=0 from=127.0.0.1:53".to_owned(),
        ],
        "{run:?}"
    );
    Ok(())
}

/// D8 and I1: DNS is in neither the step key nor the cache check. A step whose
/// list names `svc.kizz.test`, when `listed.txt` exists, looks it up and runs;
/// then the same build is a cache hit, which asks the upstream server nothing,
/// with another `resolv.conf` nameserver, with `KIZZ_DNS_SERVERS`, and with a
/// list that no longer names the name.
#[test]
fn no_dns_server_list_or_variable_changes_the_step_key() -> TestResult {
    let (port, queries) = upstream()?;
    let cache = tempfile::tempdir()?;
    let project = Project::new(port, cache.path())?;
    fs::write(project.root.join("listed.txt"), "")?;
    project.kizz_md(&[(
        "Keyed",
        &helper_step(
            "udp",
            &[(QUERIES_VARIABLE, "1 svc.kizz.test 127.0.0.1:53")],
            "[\"TCP:svc.kizz.test:9\"] if fs.exists(\"listed.txt\") else \
             [\"TCP:127.0.0.1:9\"]",
            "[0]",
        )?,
    )])?;
    let run = project.build()?;
    if skipped_uninspectable(&run)? {
        return Ok(());
    }
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        project.found()?,
        ["1 svc.kizz.test: code=0 answers=1 tc=0 from=127.0.0.1:53"],
        "{run:?}"
    );
    let asked = queries.load(Ordering::SeqCst);

    let other = project.root.join("other-resolv.conf");
    fs::write(&other, "nameserver 127.0.0.9\n")?;
    let other = format!("1:{}", other.display());
    let cases: [(&str, Vec<(&str, &str)>); 3] = [
        ("another nameserver", vec![(
            "KIZZ_TEST_RESOLV_CONF",
            other.as_str(),
        )]),
        ("KIZZ_DNS_SERVERS", vec![("KIZZ_DNS_SERVERS", "127.0.0.9")]),
        ("another list", Vec::new()),
    ];
    for (case, variables) in cases {
        if case == "another list" {
            fs::remove_file(project.root.join("listed.txt"))?;
        }
        let hit = project.build_with(&variables)?;
        assert_eq!(hit.status, Some(0), "{case}: {hit:?}");
        assert!(
            support::final_line(&hit.stdout).contains("0 ran, 1 cached"),
            "{case}: {hit:?}"
        );
        assert_eq!(queries.load(Ordering::SeqCst), asked, "{case}: {hit:?}");
    }
    Ok(())
}

/// D10, cache clones: two builds of two projects run at the same time on one
/// cache, each with two steps whose commands look `svc.kizz.test` up and
/// connect to the answered address; both succeed, every step reaches the
/// listener, and then each build again is a cache hit of both steps.
#[test]
fn two_parallel_builds_on_one_cache_look_names_up() -> TestResult {
    let (port, _) = upstream()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let target = listener.local_addr()?.port();
    let cache = tempfile::tempdir()?;
    let projects = [
        Project::new(port, cache.path())?,
        Project::new(port, cache.path())?,
    ];
    for (index, project) in projects.iter().enumerate() {
        let steps: Vec<String> = ["first", "second"]
            .iter()
            .map(|step| {
                helper_step(
                    "udp",
                    &[
                        (QUERIES_VARIABLE, "1 svc.kizz.test 127.0.0.1:53"),
                        (CONNECT_VARIABLE, &format!("127.0.0.1:{target}")),
                        (OUTPUT_VARIABLE, &format!("found-{index}-{step}.txt")),
                    ],
                    &format!("[\"TCP:svc.kizz.test:{target}\"]"),
                    "[0]",
                )
            })
            .collect::<Result<_, _>>()?;
        let [first, second] = steps.as_slice() else {
            return Err("two steps".into());
        };
        project.kizz_md(&[("First", first), ("Second", second)])?;
    }
    let children = projects
        .iter()
        .map(|project| {
            project
                .command(&["build", "ci"], &[])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let runs = children
        .into_iter()
        .map(|child| child.wait_with_output().map(Run::from))
        .collect::<Result<Vec<_>, _>>()?;
    for run in &runs {
        if skipped_uninspectable(run)? {
            return Ok(());
        }
        assert_eq!(run.status, Some(0), "{run:?}");
        assert!(
            support::final_line(&run.stdout).starts_with("build succeeded"),
            "{run:?}"
        );
    }
    let mut connections = 0_usize;
    while accepted(&listener)? {
        connections = connections.checked_add(1).ok_or("too many connections")?;
    }
    assert_eq!(connections, 4, "{runs:?}");
    for project in &projects {
        let hit = project.build()?;
        assert_eq!(hit.status, Some(0), "{hit:?}");
        assert!(
            support::final_line(&hit.stdout).contains("0 ran, 2 cached"),
            "{hit:?}"
        );
    }
    Ok(())
}
