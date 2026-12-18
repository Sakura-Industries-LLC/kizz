// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The Linux tracer checks the IPv4 and IPv6 network calls of the processes it
//! starts as the request's network access says: with `Deny`, a `connect`,
//! `sendto`, `sendmsg` or `sendmmsg` to an IPv4 or IPv6 destination is skipped,
//! the whole tree is killed at once, and the result names the denial with the
//! socket's protocol; with `Allow`, such a call runs only when the list allows
//! every destination of it on the socket's protocol, and is denied the same way
//! otherwise, except that a UDP `connect`, which sends nothing, passes as the
//! probe of glibc's `getaddrinfo` when the list allows its address on any port
//! for any protocol and the port is one of those ports or 0, and the tracer then
//! shuts its socket down for writing before the call runs, so that a socket
//! connected only as such a probe sends nothing; with `AllowAll`, the
//! same calls run and are recorded; Unix sockets,
//! `bind` and `listen` are never denied; and the untraced runner checks nothing.
//! The request's socket access governs Unix sockets instead: a `connect` or send
//! to one that it does not allow, and that the command's own tree did not bind,
//! is refused softly with `ECONNREFUSED`, in every network mode.
//!
//! Each test opens a listener or a receiver on a loopback address in the test
//! process, which no tracer follows, and runs this test executable again in a
//! helper mode that connects or sends to it: [`helper_process`] does nothing in a
//! normal test run, and does the work of its mode when the tracer starts the
//! executable with the helper variable set in the request's explicit environment.
//! No test sends a packet off the machine.
//!
//! A test of IPv6 needs the loopback address `::1`; where the test process cannot
//! listen on it, the test is skipped with a notice that starts with `NOTICE:`.
//!
//! A seccomp filter installed before kizz's own can refuse a non-native system
//! call before the tracer sees it. The test of a non-native network call fails
//! with a message that names [`SKIP_VARIABLE`] when the tracer never saw the call,
//! unless that variable is `1` in the test's environment, when it is skipped with
//! a notice. Such a filter can also refuse the tracer's own `pidfd_getfd`, with
//! which it learns a socket's protocol: then a denial names no protocol, and an
//! allowed call is denied as one whose socket could not be inspected; the tests
//! accept that, with a notice, only when that variable is `1`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert and print, and helper processes print"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read as _, Write as _},
    mem,
    net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::{
        fd::{AsRawFd as _, OwnedFd},
        unix::net::{UnixDatagram, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use kizz_trace::{
    AbsolutePath, AllowEntry, AllowList, AllowedProtocol, Cancellation, CaptureMode,
    CapturedOutput, Connection, DenialReason, DnsRedirect, LiveAllowList, NetworkAccess,
    NetworkDenial, Protocol, RefusalKind, RunRequest, RunResult, SocketAccess, SocketPolicy,
    SoftRefusal, Stdin, StdioEcho, Termination, TraceError, Tracer,
};
use kizz_trace_linux::LinuxTracer;

/// The variable that selects the helper mode of this test executable.
const HELPER_VARIABLE: &str = "KIZZ_TRACE_TEST_HELPER";
/// The variable that gives a socket helper the address that it connects or sends
/// to.
const TARGET_VARIABLE: &str = "KIZZ_TRACE_TEST_TARGET";
/// The variable that gives the `sendmmsg` helper of two destinations its second.
const SECOND_TARGET_VARIABLE: &str = "KIZZ_TRACE_TEST_SECOND_TARGET";
/// The variable that names the file to which a helper writes its process ID.
const PID_FILE_VARIABLE: &str = "KIZZ_TRACE_TEST_PID_FILE";
/// The variable that gives a refused-send helper the datagram it sends in place
/// of `kizz`: a payload unique to that run, so that a receiver on a port that
/// the host shares can tell the helper's datagram from those of other senders.
const PAYLOAD_VARIABLE: &str = "KIZZ_TRACE_TEST_PAYLOAD";
/// The search path of the shell commands in these tests.
const SEARCH_PATH: &str = "/usr/bin:/bin";
/// The variable that, set to `1` in the environment of the test process, makes
/// the test of a non-native call skip it, with a notice, when the tracer never saw
/// it, because a seccomp filter installed before kizz's own may have refused it;
/// and makes the tests of the protocol accept a socket that the tracer could not
/// inspect, because such a filter may refuse `pidfd_getfd`.
const SKIP_VARIABLE: &str = "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS";
/// How long a test waits for a datagram or a connection that must not arrive.
const QUIET: Duration = Duration::from_millis(200);

/// The longest that [`received_nothing_carrying`] drains a receiver.
const DRAIN_LIMIT: Duration = Duration::from_millis(800);

/// The x32 bit of a system call number.
const X32_SYSCALL_BIT: libc::c_long = 0x4000_0000;

/// The result of a test helper.
type Outcome<T> = Result<T, Box<dyn Error>>;

/// A temporary directory, known by its canonical path.
struct Workspace {
    /// The directory, removed when the workspace is dropped.
    _dir: tempfile::TempDir,
    /// The canonical path of the directory.
    root: PathBuf,
}

impl Workspace {
    /// A new empty workspace.
    fn new() -> Outcome<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self { _dir: dir, root })
    }

    /// The path of `relative` in the workspace.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        self.root.join(relative)
    }
}

/// The arguments that run this test executable in a helper mode.
const HELPER_ARGS: [&str; 6] = [
    "network",
    "--exact",
    "helper_process",
    "--nocapture",
    "--test-threads=1",
    "--quiet",
];

/// A request to run `program` with `args` in `cwd` under `network`, with only
/// `PATH` set.
fn request(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    network: NetworkAccess,
) -> Outcome<RunRequest> {
    Ok(RunRequest {
        program: AbsolutePath::new(program)?,
        args: args.iter().map(OsString::from).collect(),
        env: BTreeMap::from([(OsString::from("PATH"), OsString::from(SEARCH_PATH))]),
        cwd: AbsolutePath::new(cwd)?,
        stdin: Stdin::Null,
        capture: CaptureMode::Split,
        echo: false,
        tree: false,
        terminal: false,
        network,
        dns: None,
        refused_sockets: BTreeSet::new(),
        sockets: SocketAccess::AllowAll,
    })
}

/// A request to run this test executable in the helper mode `mode` in `cwd` under
/// `network`, with `target` in [`TARGET_VARIABLE`].
fn helper(
    mode: &str,
    cwd: &Path,
    target: &str,
    network: NetworkAccess,
) -> Outcome<RunRequest> {
    let executable = std::env::current_exe()?;
    let mut request = request(&executable, &HELPER_ARGS, cwd, network)?;
    request.env = BTreeMap::from([
        (OsString::from(HELPER_VARIABLE), OsString::from(mode)),
        (OsString::from(TARGET_VARIABLE), OsString::from(target)),
    ]);
    Ok(request)
}

/// Run a request with the tracer, without echo or cancellation.
fn run(request: &RunRequest) -> Result<RunResult, TraceError> {
    LinuxTracer::new().run(request, &StdioEcho, &Cancellation::new())
}

/// The path of this test executable, as `/proc/<pid>/exe` names it.
fn this_executable() -> Outcome<AbsolutePath> {
    Ok(AbsolutePath::new(fs::read_link("/proc/self/exe")?)?)
}

/// The connections of `result`, as text, in order.
fn connections(result: &RunResult) -> Vec<String> {
    result.connections.iter().map(ToString::to_string).collect()
}

/// Check that `result` is a run that the tracer killed for a denial of
/// `system_call` on a socket of `protocol` to `destination` by this test
/// executable, and return the denial.
///
/// When the tracer could not learn the protocol, because a seccomp filter
/// installed before kizz's own refused `pidfd_getfd`, the denial names no
/// protocol; that is accepted only when [`SKIP_VARIABLE`] is `1`.
fn assert_denied(
    result: &RunResult,
    system_call: &str,
    protocol: Protocol,
    destination: SocketAddr,
) -> Outcome<NetworkDenial> {
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.clone().ok_or("the run names no denial")?;
    assert_eq!(denial.system_call, system_call);
    assert_eq!(denial.destination, Some(destination));
    assert_protocol(&denial, protocol)?;
    assert_eq!(denial.peer, None);
    assert_eq!(denial.reason, DenialReason::NotAllowed);
    assert_eq!(denial.program, Some(this_executable()?));
    assert_ne!(denial.pid, 0);
    Ok(denial)
}

/// Check that `denial` names `protocol`; when it names none, because a seccomp
/// filter installed before kizz's own refused `pidfd_getfd`, accept it only when
/// [`SKIP_VARIABLE`] is `1`, with a notice.
fn assert_protocol(
    denial: &NetworkDenial,
    protocol: Protocol,
) -> io::Result<()> {
    if denial.protocol.is_none() && skip_mode() {
        write_notice(&format!(
            "NOTICE: the denial `{denial}` names no protocol, as when a seccomp filter installed \
             before kizz's own refuses `pidfd_getfd`, so {SKIP_VARIABLE}=1 skipped its check"
        ))
    } else {
        assert_eq!(denial.protocol, Some(protocol), "{denial}");
        Ok(())
    }
}

/// The protocol of `denial` as its text shows it before the destination, such
/// as `TCP `, or nothing when it names none.
fn protocol_word(denial: &NetworkDenial) -> String {
    denial
        .protocol
        .map_or_else(String::new, |protocol| format!("{protocol} "))
}

/// A UDP receiver on 127.0.0.1 that waits [`QUIET`] for a datagram.
fn receiver() -> Outcome<UdpSocket> {
    let receiver = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    receiver.set_read_timeout(Some(QUIET))?;
    Ok(receiver)
}

/// Checks that `receiver` got no datagram that carries `payload` before it was
/// quiet for [`QUIET`], or before [`DRAIN_LIMIT`] passed since the call
/// started, whichever comes first. Every datagram that arrives is drained, and
/// only one equal to `payload`, unique to one helper run, counts: other
/// processes of the host may send to a receiver on a well-known port of the
/// loopback, and the overall bound keeps a steady stranger from holding the
/// check open. A leaked datagram is caught all the same, because the loopback
/// queues it before the helper's call returns. A `recv` interrupted by a signal
/// (`EINTR`) goes on draining under the same deadline: with a read timeout set,
/// Linux never restarts `recv` after a signal handler runs, whatever
/// `SA_RESTART` says, and the test process has such handlers. The receiver's
/// read timeout is [`QUIET`] again after.
///
/// # Errors
///
/// A description of what the receiver saw instead: a datagram equal to
/// `payload`, with its length, or the error of `set_read_timeout` or `recv`,
/// with its kind and raw OS error.
fn received_nothing_carrying(
    receiver: &UdpSocket,
    payload: &[u8],
) -> Result<(), String> {
    let started = std::time::Instant::now();
    // One byte more than `payload`, so a longer datagram cannot match by truncation.
    let mut datagram = vec![0_u8; payload.len().saturating_add(1)];
    let described = |call: &str, error: &io::Error| {
        format!(
            "{call} failed: {error} (kind {:?}, OS error {:?})",
            error.kind(),
            error.raw_os_error()
        )
    };
    let seen = loop {
        let left = DRAIN_LIMIT.saturating_sub(started.elapsed());
        if left.is_zero() {
            break Ok(());
        }
        if let Err(error) = receiver.set_read_timeout(Some(left.min(QUIET))) {
            break Err(described("set_read_timeout", &error));
        }
        match receiver.recv(&mut datagram) {
            Ok(length) if datagram.get(..length) == Some(payload) => {
                break Err(format!(
                    "received a datagram of {length} bytes equal to the payload"
                ));
            },
            Ok(_) => {},
            Err(error) => {
                match error.kind() {
                    io::ErrorKind::Interrupted => {},
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => break Ok(()),
                    _ => break Err(described("recv", &error)),
                }
            },
        }
    };
    let restored = receiver
        .set_read_timeout(Some(QUIET))
        .map_err(|error| described("restoring the read timeout", &error));
    seen.and(restored)
}

/// Whether `receiver` got no datagram within [`QUIET`].
fn received_nothing(receiver: &UdpSocket) -> bool {
    let mut datagram = [0_u8; 16];
    matches!(
        receiver.recv(&mut datagram),
        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
    )
}

/// The datagram that a refused-send helper sends: the payload of
/// [`PAYLOAD_VARIABLE`] when it is set, or else `kizz`.
fn refused_payload() -> Vec<u8> {
    std::env::var_os(PAYLOAD_VARIABLE)
        .map_or_else(|| b"kizz".to_vec(), OsString::into_encoded_bytes)
}

/// Whether `listener` has no connection waiting to be accepted.
fn accepted_nothing(listener: &TcpListener) -> Outcome<bool> {
    listener.set_nonblocking(true)?;
    Ok(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ))
}

/// Whether a process has exited: it no longer exists, or it is a zombie that only
/// waits for its parent to collect it.
fn has_exited(pid: i32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.trim_start().chars().next());
    matches!(state, Some('Z' | 'X'))
}

/// The work of a helper mode, run by this test executable when the tracer starts
/// it with [`HELPER_VARIABLE`] set. In a normal test run it does nothing.
#[test]
fn helper_process() {
    let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
        return;
    };
    match mode.to_str().unwrap() {
        "tcp_connect" => helper_tcp_connect().unwrap(),
        "udp_sendto" => helper_udp_sendto().unwrap(),
        "udp_sendto_refused" => helper_udp_sendto_refused().unwrap(),
        "udp_sendmsg" => helper_udp_sendmsg().unwrap(),
        "udp_sendmmsg" => helper_udp_sendmmsg().unwrap(),
        "unix_stream" => helper_unix_stream().unwrap(),
        "unix_refused" => helper_unix_refused().unwrap(),
        "unix_script" => helper_unix_script().unwrap(),
        "abstract_other_namespace" => helper_abstract_other_namespace().unwrap(),
        "bind_listen" => helper_bind_listen().unwrap(),
        "x32_connect" => helper_x32_connect().unwrap(),
        "unread_connect" => helper_unread_connect().unwrap(),
        "unspecified_sendto" => helper_unspecified_sendto().unwrap(),
        "unspecified_connect" => helper_unspecified_connect().unwrap(),
        "udp_sendto_mapped" => helper_udp_sendto_mapped().unwrap(),
        "udp_sendmmsg_pair" => helper_udp_sendmmsg_pair().unwrap(),
        "unshared_sendto" => helper_unshared_sendto().unwrap(),
        "tcp_connect_nonblocking" => helper_tcp_connect_nonblocking(0).unwrap(),
        "tcp_connect_nonblocking_refused" => {
            helper_tcp_connect_nonblocking(libc::ECONNREFUSED).unwrap();
        },
        "tcp_connect_refused" => helper_tcp_connect_refused().unwrap(),
        "udp_connect" => helper_udp_connect().unwrap(),
        "racing_connect" => helper_racing_connect().unwrap(),
        "udp_probe" => helper_udp_probe().unwrap(),
        "udp_probe_send" => helper_udp_probe_send().unwrap(),
        "getaddrinfo" => helper_getaddrinfo().unwrap(),
        "gated_connect" => helper_gated_connect().unwrap(),
        "dns_tcp" => helper_dns_connect(libc::SOCK_STREAM, Memory::Stack, false).unwrap(),
        "dns_udp" => helper_dns_connect(libc::SOCK_DGRAM, Memory::ReadOnly, false).unwrap(),
        "dns_tcp_nonblocking" => {
            helper_dns_connect(libc::SOCK_STREAM, Memory::ReadOnly, true).unwrap();
        },
        "dns_refused" => helper_dns_refused().unwrap(),
        "dns_sendto" => helper_dns_send(SendCall::To).unwrap(),
        "dns_sendmsg" => helper_dns_send(SendCall::Msg).unwrap(),
        "dns_sendmmsg" => helper_dns_send(SendCall::Mmsg).unwrap(),
        "udp_sendmsg_refused" => helper_udp_send_refused(SendCall::Msg).unwrap(),
        "udp_sendmmsg_refused" => helper_udp_send_refused(SendCall::Mmsg).unwrap(),
        "dns_next_server" => helper_dns_next_server().unwrap(),
        "dns_two_servers" => helper_dns_two_servers().unwrap(),
        "dns_shared" => helper_dns_shared().unwrap(),
        "dns_overlap" => helper_dns_overlap().unwrap(),
        "dns_partial" => helper_dns_partial().unwrap(),
        "dns_reply_recvfrom" => helper_dns_reply(ReceiveCall::From, false).unwrap(),
        "dns_reply_batch" => helper_dns_reply(ReceiveCall::From, true).unwrap(),
        "dns_reply_recvmsg" => helper_dns_reply(ReceiveCall::Msg, false).unwrap(),
        "dns_reply_recvmmsg" => helper_dns_reply(ReceiveCall::Mmsg, true).unwrap(),
        "plain_receive" => helper_plain_receive().unwrap(),
        "swapped_connect" => helper_swapped_connect().unwrap(),
        "dns_overlap_race" => helper_dns_overlap_race().unwrap(),
        "dns_overlap_held" => helper_dns_overlap_held().unwrap(),
        other => panic!("unknown helper mode {other}"),
    }
}

/// The address that [`TARGET_VARIABLE`] gives.
fn target() -> Outcome<SocketAddr> {
    Ok(std::env::var(TARGET_VARIABLE)?.parse()?)
}

/// Write the process ID of this helper to the file that [`PID_FILE_VARIABLE`]
/// names, if it names one.
fn write_pid() -> Outcome<()> {
    if let Some(file) = std::env::var_os(PID_FILE_VARIABLE) {
        fs::write(file, format!("{}\n", std::process::id()))?;
    }
    Ok(())
}

/// Connect over TCP to the target, which must succeed.
fn helper_tcp_connect() -> Outcome<()> {
    write_pid()?;
    TcpStream::connect(target()?)?;
    Ok(())
}

/// Connect over TCP to the target, the gate, and wait for one byte from it; then
/// connect over TCP to the second target, which must succeed.
fn helper_gated_connect() -> Outcome<()> {
    let mut gate = TcpStream::connect(target()?)?;
    let mut byte = [0_u8; 1];
    gate.read_exact(&mut byte)?;
    let second: SocketAddr = std::env::var(SECOND_TARGET_VARIABLE)?.parse()?;
    TcpStream::connect(second)?;
    Ok(())
}

/// Connect over TCP to the target from a non-blocking socket: the `connect`
/// returns 0 or `EINPROGRESS`, and once the socket is writable, its pending
/// error must be `expected`, 0 for a connection that succeeded.
fn helper_tcp_connect_nonblocking(expected: libc::c_int) -> Outcome<()> {
    let (name, length) = sockaddr_of(target()?)?;
    let family = libc::c_int::from(name.ss_family);
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let socket = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    // SAFETY: `name` is a valid socket address of `length` bytes.
    let ret = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const name).cast::<libc::sockaddr>(),
            length,
        )
    };
    if ret != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error.into());
        }
    }
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `poll` is one valid `pollfd`.
    if unsafe { libc::poll(&raw mut poll, 1, 10_000) } != 1 {
        return Err("the socket did not become writable".into());
    }
    let mut error: libc::c_int = 0;
    let mut size = libc::socklen_t::try_from(mem::size_of::<libc::c_int>())?;
    // SAFETY: `error` is writable memory of `size` bytes, and `size` is
    // writable too.
    let ret = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut error).cast(),
            &raw mut size,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if error != expected {
        return Err(format!("the connection ended with error {error}, not {expected}").into());
    }
    Ok(())
}

/// Connect over TCP to the target, which must refuse the connection.
fn helper_tcp_connect_refused() -> Outcome<()> {
    match TcpStream::connect(target()?) {
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err("the connection was not refused".into()),
    }
}

/// Connect a UDP socket on the loopback address of the target's family to the
/// target, and send the datagram `kizz` on it without an address.
fn helper_udp_connect() -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    socket.connect(target)?;
    socket.send(b"kizz")?;
    Ok(())
}

/// Connect a UDP socket on the loopback address of the target's family to the
/// target, and send nothing: the probe that glibc's `getaddrinfo` makes.
fn helper_udp_probe() -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    match socket.connect(target) {
        Ok(()) => Ok(()),
        // On hosts without a non-loopback IPv6 route (such as CI runners),
        // probing an unreachable IPv6 address like `[::2]:0` returns ENETUNREACH
        // after the tracer has already allowed the call.
        Err(error) if error.raw_os_error() == Some(libc::ENETUNREACH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Connect a UDP socket on the loopback address of the target's family to the
/// target, and then try to send the datagram `kizz` on it without an address,
/// with `send`, `write`, `sendmsg` and `sendmmsg`: each must fail with `EPIPE`,
/// since the tracer shut the socket down for writing.
fn helper_udp_probe_send() -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    socket.connect(target)?;
    match socket.send(b"kizz") {
        Err(error) if error.raw_os_error() == Some(libc::EPIPE) => {},
        other => return Err(format!("`send` returned {other:?}, not EPIPE").into()),
    }
    // SAFETY: the buffer is 4 readable bytes, and the descriptor is the socket's.
    let ret = unsafe { libc::write(socket.as_raw_fd(), b"kizz".as_ptr().cast(), 4) };
    expect_epipe("write", ret)?;
    let mut bytes = *b"kizz";
    let mut payload = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let header = message(ptr::null_mut::<libc::sockaddr_in>(), 0, &mut payload);
    // SAFETY: the header points to one valid buffer and no address, which live
    // until the call returns.
    let ret = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const header, 0) };
    expect_epipe("sendmsg", ret)?;
    let mut messages = [libc::mmsghdr {
        msg_hdr: message(ptr::null_mut::<libc::sockaddr_in>(), 0, &mut payload),
        msg_len: 0,
    }];
    // SAFETY: the header points to one valid buffer and no address, which live
    // until the call returns.
    let ret = unsafe { libc::sendmmsg(socket.as_raw_fd(), messages.as_mut_ptr(), 1, 0) };
    expect_epipe("sendmmsg", ret.try_into()?)?;
    Ok(())
}

/// Check that the call `call` returned `ret`, -1, with the error `EPIPE`, which
/// the last error of this thread holds.
fn expect_epipe(
    call: &str,
    ret: isize,
) -> Outcome<()> {
    let error = io::Error::last_os_error();
    if ret != -1 || error.raw_os_error() != Some(libc::EPIPE) {
        return Err(format!("`{call}` returned {ret} ({error}), not EPIPE").into());
    }
    Ok(())
}

/// The variable that gives the `getaddrinfo` helper the service it asks for;
/// without it, the helper asks for no service.
const SERVICE_VARIABLE: &str = "KIZZ_TRACE_TEST_SERVICE";
/// The name that the test's own hosts data gives two addresses.
const PROBED_NAME: &str = "kizz-probe.test";
/// The line that the `getaddrinfo` helper prints, and then stops, when it cannot
/// give itself the test's hosts data, because it may not make a mount
/// namespace.
const NO_NAMESPACE: &str = "no mount namespace";

/// Bind the file `source` over `target` with `mount`.
fn bind_over(
    source: &Path,
    target: &str,
) -> Outcome<()> {
    let source = std::ffi::CString::new(source.as_os_str().as_encoded_bytes())?;
    let target = std::ffi::CString::new(target)?;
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

/// Call the real `getaddrinfo` of the C library for [`PROBED_NAME`], with the
/// service of [`SERVICE_VARIABLE`] or without one, then connect over TCP to the
/// target, which must succeed.
///
/// The work runs in a child process, which has a single thread, as `unshare`
/// needs: it binds the files `hosts` and `nsswitch.conf` of its working
/// directory over those of `/etc`, in a mount namespace of its own, so that the
/// test's own hosts data give the name two addresses; glibc then sorts them with
/// its UDP probe, a `connect` to each address with the port of the service, or
/// with port 0 without one.
fn helper_getaddrinfo() -> Outcome<()> {
    io::stdout().flush()?;
    // SAFETY: the child only makes system calls and calls the C library before
    // it ends with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if pid == 0 {
        let status = match resolve_in_own_namespace() {
            Ok(()) => 0,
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
    if unsafe { libc::waitpid(pid, &raw mut status, 0) } != pid {
        return Err(io::Error::last_os_error().into());
    }
    if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
        return Err(format!("the child ended with status {status:#x}").into());
    }
    Ok(())
}

/// The work of [`helper_getaddrinfo`] in its child process.
fn resolve_in_own_namespace() -> Outcome<()> {
    let target = target()?;
    let cwd = std::env::current_dir()?;
    if !own_mount_namespace() {
        let error = io::Error::last_os_error();
        let mut stdout = io::stdout();
        writeln!(stdout, "{NO_NAMESPACE}: {error}")?;
        stdout.flush()?;
        return Ok(());
    }
    bind_over(&cwd.join("hosts"), "/etc/hosts")?;
    bind_over(&cwd.join("nsswitch.conf"), "/etc/nsswitch.conf")?;
    let node = std::ffi::CString::new(PROBED_NAME)?;
    let service = std::env::var_os(SERVICE_VARIABLE)
        .map(|service| std::ffi::CString::new(service.into_encoded_bytes()))
        .transpose()?;
    // SAFETY: `addrinfo` is plain data, for which all zeros is a valid value.
    let mut hints: libc::addrinfo = unsafe { mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    let mut results: *mut libc::addrinfo = ptr::null_mut();
    // SAFETY: `node` and `service` are valid strings or null, `hints` is a
    // valid `addrinfo`, and `results` is writable.
    let ret = unsafe {
        libc::getaddrinfo(
            node.as_ptr(),
            service
                .as_ref()
                .map_or(ptr::null(), |service| service.as_ptr()),
            &raw const hints,
            &raw mut results,
        )
    };
    if ret != 0 {
        return Err(format!("getaddrinfo failed with {ret}").into());
    }
    // SAFETY: `results` is the list that `getaddrinfo` returned.
    unsafe { libc::freeaddrinfo(results) };
    TcpStream::connect(target)?;
    Ok(())
}

/// A `struct sockaddr_in` whose port one thread rewrites while the kernel reads
/// it for another thread's `connect`.
#[repr(C)]
struct RacingName {
    /// `AF_INET`.
    family: libc::sa_family_t,
    /// The port, in network byte order.
    port: AtomicU16,
    /// The IPv4 address, in network byte order.
    address: libc::in_addr,
    /// The padding of a `struct sockaddr_in`.
    zero: [u8; 8],
}

/// Connect over TCP, again and again, to an IPv4 address whose port another
/// thread flips without pause between the target's and that of
/// [`SECOND_TARGET_VARIABLE`], so that the tracer may read one port at the
/// entry of a `connect` and the kernel the other one after it. Each connection
/// is closed at once; the helper stops after a bounded number of them.
fn helper_racing_connect() -> Outcome<()> {
    let allowed = target()?;
    let other: SocketAddr = std::env::var(SECOND_TARGET_VARIABLE)?.parse()?;
    let plain = sockaddr_in(allowed)?;
    let name = Arc::new(RacingName {
        family: plain.sin_family,
        port: AtomicU16::new(plain.sin_port),
        address: plain.sin_addr,
        zero: plain.sin_zero,
    });
    let length = sockaddr_in_length()?;
    let (first, second) = (allowed.port().to_be(), other.port().to_be());
    let flipped = Arc::clone(&name);
    // The thread holds its own reference, so the address outlives it; the
    // process ends while it still runs.
    std::thread::spawn(move || {
        loop {
            flipped.port.store(second, Ordering::Relaxed);
            flipped.port.store(first, Ordering::Relaxed);
        }
    });
    for _ in 0..16 {
        // SAFETY: `socket` takes plain integers and touches no memory.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let socket = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        // SAFETY: `name` is a `struct sockaddr_in` of `length` bytes, which
        // `name` keeps alive during the call; the kernel only reads it.
        let ret = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                Arc::as_ptr(&name).cast::<libc::sockaddr>(),
                length,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

/// Send the datagram `kizz` with `sendto` from a UDP socket on the loopback
/// address of the target's family, 127.0.0.1 or `::1`, to the target.
fn helper_udp_sendto() -> Outcome<()> {
    let target = target()?;
    let local: SocketAddr = if target.is_ipv4() {
        SocketAddr::from(([127, 0, 0, 1], 0))
    } else {
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0))
    };
    let socket = UdpSocket::bind(local)?;
    socket.send_to(b"kizz", target)?;
    Ok(())
}

/// Send the datagram of [`refused_payload`] with `sendto` from a UDP socket on
/// the loopback address of the target's family to the target, which must fail
/// with `ECONNREFUSED`, and go on.
fn helper_udp_sendto_refused() -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    match socket.send_to(&refused_payload(), target) {
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            println!("went on after the refusal");
            Ok(())
        },
        Err(error) => Err(error.into()),
        Ok(_) => Err("the datagram was not refused".into()),
    }
}

/// Send the datagram `kizz` with `sendto` from an IPv6 UDP socket bound to `::`,
/// which also sends to IPv4 destinations, to the IPv4-mapped IPv6 address of the
/// target, an IPv4 address.
fn helper_udp_sendto_mapped() -> Outcome<()> {
    let SocketAddr::V4(target) = target()? else {
        return Err("the target is not an IPv4 address".into());
    };
    let socket = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))?;
    let mapped = SocketAddr::from((target.ip().to_ipv6_mapped(), target.port()));
    socket.send_to(b"kizz", mapped)?;
    Ok(())
}

/// The loopback address of the family of `target`, 127.0.0.1 or `::1`, with
/// any port.
fn loopback_like(target: SocketAddr) -> SocketAddr {
    if target.is_ipv4() {
        SocketAddr::from(([127, 0, 0, 1], 0))
    } else {
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0))
    }
}

/// The socket address of `address`, IPv4 or IPv6, for the raw socket calls, with
/// its length.
fn sockaddr_of(address: SocketAddr) -> Outcome<(libc::sockaddr_storage, libc::socklen_t)> {
    // SAFETY: `sockaddr_storage` is plain data, for which all zero bytes are a
    // valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let length = match address {
        SocketAddr::V4(_) => {
            let name = sockaddr_in(address)?;
            // SAFETY: `sockaddr_storage` is larger than `sockaddr_in` and
            // aligned for it.
            unsafe { ptr::write((&raw mut storage).cast::<libc::sockaddr_in>(), name) };
            mem::size_of::<libc::sockaddr_in>()
        },
        SocketAddr::V6(v6) => {
            // SAFETY: `sockaddr_in6` is plain data, for which all zero bytes are
            // a valid value.
            let mut name: libc::sockaddr_in6 = unsafe { mem::zeroed() };
            name.sin6_family = libc::sa_family_t::try_from(libc::AF_INET6)?;
            name.sin6_port = v6.port().to_be();
            name.sin6_addr.s6_addr = v6.ip().octets();
            // SAFETY: `sockaddr_storage` is larger than `sockaddr_in6` and
            // aligned for it.
            unsafe { ptr::write((&raw mut storage).cast::<libc::sockaddr_in6>(), name) };
            mem::size_of::<libc::sockaddr_in6>()
        },
    };
    Ok((storage, libc::socklen_t::try_from(length)?))
}

/// Send two messages with one `sendmmsg` from a UDP socket on the loopback
/// address of the target's family: the first to the target, the second to the
/// address that [`SECOND_TARGET_VARIABLE`] gives.
fn helper_udp_sendmmsg_pair() -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    let (mut first_name, first_length) = sockaddr_of(target)?;
    let (mut second_name, second_length) =
        sockaddr_of(std::env::var(SECOND_TARGET_VARIABLE)?.parse()?)?;
    let mut first = *b"kizz";
    let mut second = *b"kizz";
    let mut first_payload = libc::iovec {
        iov_base: first.as_mut_ptr().cast(),
        iov_len: first.len(),
    };
    let mut second_payload = libc::iovec {
        iov_base: second.as_mut_ptr().cast(),
        iov_len: second.len(),
    };
    let mut messages = [
        libc::mmsghdr {
            msg_hdr: message(&raw mut first_name, first_length, &mut first_payload),
            msg_len: 0,
        },
        libc::mmsghdr {
            msg_hdr: message(&raw mut second_name, second_length, &mut second_payload),
            msg_len: 0,
        },
    ];
    // SAFETY: both headers point to valid addresses and buffers, which live
    // until the call returns.
    let sent = unsafe {
        libc::sendmmsg(
            socket.as_raw_fd(),
            messages.as_mut_ptr(),
            u32::try_from(messages.len())?,
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Send the datagram `kizz` with `sendto` to the target from a thread that gave
/// itself a descriptor table of its own with `unshare(CLONE_FILES)` and then
/// opened its socket, so the descriptor of the socket in the thread's table is
/// not the same in the table of the process's leading thread, from which
/// `pidfd_getfd` copies.
fn helper_unshared_sendto() -> Outcome<()> {
    let target = target()?;
    let thread = std::thread::spawn(move || -> Result<(), String> {
        // SAFETY: `unshare` with `CLONE_FILES` only copies the calling thread's
        // descriptor table, and touches no memory.
        if unsafe { libc::unshare(libc::CLONE_FILES) } != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map_err(|error| error.to_string())?;
        socket
            .send_to(b"kizz", target)
            .map_err(|error| error.to_string())?;
        Ok(())
    });
    thread.join().map_err(|_| "the thread panicked")??;
    Ok(())
}

/// The IPv4 socket address of `address`, for the raw socket calls.
fn sockaddr_in(address: SocketAddr) -> Outcome<libc::sockaddr_in> {
    let SocketAddr::V4(address) = address else {
        return Err("the target is not an IPv4 address".into());
    };
    Ok(libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET)?,
        sin_port: address.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(address.ip().octets()),
        },
        sin_zero: [0; 8],
    })
}

/// The length of a `struct sockaddr_in`.
fn sockaddr_in_length() -> Outcome<libc::socklen_t> {
    Ok(libc::socklen_t::try_from(
        mem::size_of::<libc::sockaddr_in>(),
    )?)
}

/// A message header for `payload`, sent to `name` when it is not null.
fn message<T>(
    name: *mut T,
    name_length: libc::socklen_t,
    payload: &mut libc::iovec,
) -> libc::msghdr {
    // SAFETY: `msghdr` is plain data, for which all zero bytes are a valid value.
    let mut header: libc::msghdr = unsafe { mem::zeroed() };
    header.msg_name = name.cast();
    header.msg_namelen = name_length;
    header.msg_iov = ptr::from_mut(payload);
    header.msg_iovlen = 1;
    header
}

/// Send the datagram `kizz` with `sendmsg` from a UDP socket on 127.0.0.1 to the
/// target.
fn helper_udp_sendmsg() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let mut name = sockaddr_in(target()?)?;
    let mut bytes = *b"kizz";
    let mut payload = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let header = message(&raw mut name, sockaddr_in_length()?, &mut payload);
    // SAFETY: the header points to a valid address and one valid buffer, which
    // live until the call returns.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const header, 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Send two messages with one `sendmmsg` from a UDP socket on 127.0.0.1: the
/// first without an address, the second to the target.
fn helper_udp_sendmmsg() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let mut name = sockaddr_in(target()?)?;
    let mut first = *b"kizz";
    let mut second = *b"kizz";
    let mut first_payload = libc::iovec {
        iov_base: first.as_mut_ptr().cast(),
        iov_len: first.len(),
    };
    let mut second_payload = libc::iovec {
        iov_base: second.as_mut_ptr().cast(),
        iov_len: second.len(),
    };
    let mut messages = [
        libc::mmsghdr {
            msg_hdr: message(ptr::null_mut::<libc::sockaddr_in>(), 0, &mut first_payload),
            msg_len: 0,
        },
        libc::mmsghdr {
            msg_hdr: message(&raw mut name, sockaddr_in_length()?, &mut second_payload),
            msg_len: 0,
        },
    ];
    // SAFETY: both headers point to valid buffers, and the second to a valid
    // address, which live until the call returns.
    let sent = unsafe {
        libc::sendmmsg(
            socket.as_raw_fd(),
            messages.as_mut_ptr(),
            u32::try_from(messages.len())?,
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Connect to the Unix socket `server.sock` that the test listens on, and read a
/// file.
fn helper_unix_stream() -> Outcome<()> {
    UnixStream::connect("server.sock")?;
    fs::read("data.txt")?;
    Ok(())
}

/// Connect to the Unix socket `server.sock` that the test listens on, which
/// must be refused with `ECONNREFUSED`, then go on and read a file.
fn helper_unix_refused() -> Outcome<()> {
    match UnixStream::connect("server.sock") {
        Err(error) if error.raw_os_error() == Some(libc::ECONNREFUSED) => {},
        other => return Err(format!("the connect was not refused: {other:?}").into()),
    }
    fs::read("data.txt")?;
    Ok(())
}

/// The Unix socket address that `text` names in a script of
/// [`helper_unix_script`]: an abstract name after `@`, and otherwise a path,
/// absolute or relative.
fn unix_address(text: &str) -> Outcome<std::os::unix::net::SocketAddr> {
    use std::os::linux::net::SocketAddrExt as _;
    Ok(match text.strip_prefix('@') {
        Some(name) => std::os::unix::net::SocketAddr::from_abstract_name(name)?,
        None => std::os::unix::net::SocketAddr::from_pathname(text)?,
    })
}

/// The `struct sockaddr_un` of `text`, as [`unix_address`] reads it, and its
/// length: a path with its NUL byte, or a zero byte and an abstract name.
fn sockaddr_un(text: &str) -> Outcome<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: `sockaddr_un` is plain data, for which all zero bytes are valid.
    let mut name: libc::sockaddr_un = unsafe { mem::zeroed() };
    name.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX)?;
    // The bytes of `sun_path`: a zero byte and the name, or the path and its
    // NUL byte.
    let raw: Vec<u8> = match text.strip_prefix('@') {
        Some(abstract_name) => [&[0], abstract_name.as_bytes()].concat(),
        None => [text.as_bytes(), &[0]].concat(),
    };
    if raw.len() > name.sun_path.len() {
        return Err("the socket address is too long".into());
    }
    for (slot, byte) in name.sun_path.iter_mut().zip(&raw) {
        *slot = libc::c_char::from_ne_bytes([*byte]);
    }
    let length = mem::offset_of!(libc::sockaddr_un, sun_path)
        .checked_add(raw.len())
        .ok_or("the socket address is too long")?;
    Ok((name, libc::socklen_t::try_from(length)?))
}

/// Check that `result`, of a call that the script expects to be `ok` or
/// `refused` (with `ECONNREFUSED`), is that.
fn expected<T: std::fmt::Debug>(
    expect: &str,
    step: &str,
    result: &io::Result<T>,
) -> Outcome<()> {
    match (expect, result) {
        ("ok", Ok(_)) => Ok(()),
        ("refused", Err(error)) if error.raw_os_error() == Some(libc::ECONNREFUSED) => Ok(()),
        _ => Err(format!("{step}: expected {expect}, got {result:?}").into()),
    }
}

/// Run the script in [`TARGET_VARIABLE`]: steps separated by `;`, each of
/// which must succeed, on Unix socket addresses that [`unix_address`] reads.
///
/// * `listen:<address>` binds a stream listener, and `dgram:<address>` a datagram socket,
///   kept until the end.
/// * `connect:<ok|refused>:<address>` connects a stream socket, and
///   `sendto:<ok|refused>:<address>` and `sendmsg:<ok|refused>:<address>` send `kizz`
///   from an unbound datagram socket, with the given outcome.
/// * `accept:<address>` accepts a pending connection, and `recv:<address>` receives a
///   pending datagram, on a socket of the script, without waiting.
/// * `remove:<path>` removes a file, `signal:<path>` creates one, and `wait:<path>` waits
///   up to ten seconds for one to exist.
/// * `pair` makes a connected pair with `socketpair` and sends through it.
/// * `child:<step>` runs this executable again with the one step `<step>` and waits for
///   it to exit 0.
fn helper_unix_script() -> Outcome<()> {
    let script = std::env::var(TARGET_VARIABLE)?;
    let mut listeners = BTreeMap::new();
    let mut datagrams = BTreeMap::new();
    for step in script.split(';') {
        let (action, rest) = step.split_once(':').unwrap_or((step, ""));
        match action {
            "listen" => {
                listeners.insert(rest, UnixListener::bind_addr(&unix_address(rest)?)?);
            },
            "dgram" => {
                datagrams.insert(rest, UnixDatagram::bind_addr(&unix_address(rest)?)?);
            },
            "connect" | "sendto" | "sendmsg" => {
                let (expect, address) = rest.split_once(':').ok_or("no outcome")?;
                let result = match action {
                    "connect" => UnixStream::connect_addr(&unix_address(address)?).map(drop),
                    "sendto" => {
                        UnixDatagram::unbound()?
                            .send_to_addr(b"kizz", &unix_address(address)?)
                            .map(drop)
                    },
                    _ => send_message(address),
                };
                expected(expect, step, &result)?;
            },
            "accept" => {
                let listener = listeners.get(rest).ok_or("no such listener")?;
                listener.set_nonblocking(true)?;
                listener.accept()?;
            },
            "recv" => {
                let socket = datagrams.get(rest).ok_or("no such socket")?;
                socket.set_nonblocking(true)?;
                let mut buffer = [0_u8; 8];
                let received = socket.recv(&mut buffer)?;
                if buffer.get(..received) != Some(b"kizz".as_slice()) {
                    return Err("received another datagram".into());
                }
            },
            "remove" => fs::remove_file(rest)?,
            "signal" => fs::write(rest, b"")?,
            "wait" => {
                for _ in 0..1000 {
                    if Path::new(rest).exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !Path::new(rest).exists() {
                    return Err(format!("{rest} never appeared").into());
                }
            },
            "pair" => {
                let (mut left, mut right) = UnixStream::pair()?;
                left.write_all(b"kizz")?;
                let mut buffer = [0_u8; 4];
                right.read_exact(&mut buffer)?;
            },
            "child" => {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args(HELPER_ARGS)
                    .env_clear()
                    .env(HELPER_VARIABLE, "unix_script")
                    .env(TARGET_VARIABLE, rest)
                    .status()?;
                if !status.success() {
                    return Err(format!("{step}: the child ended with {status}").into());
                }
            },
            other => return Err(format!("unknown step {other}").into()),
        }
    }
    Ok(())
}

/// Send `kizz` with `sendmsg` from an unbound Unix datagram socket to the
/// address that `text` names, in the message's `msg_name`.
fn send_message(text: &str) -> io::Result<()> {
    let (mut name, length) =
        sockaddr_un(text).map_err(|error| io::Error::other(error.to_string()))?;
    let socket = UnixDatagram::unbound()?;
    let mut bytes = *b"kizz";
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: `msghdr` is plain data, for which all zero bytes are valid.
    let mut header: libc::msghdr = unsafe { mem::zeroed() };
    header.msg_name = (&raw mut name).cast();
    header.msg_namelen = length;
    header.msg_iov = &raw mut part;
    header.msg_iovlen = 1;
    // SAFETY: the header, its name and its buffer are valid until the call
    // returns.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const header, 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The line that [`helper_abstract_other_namespace`] prints when it could make no
/// network namespace.
const NO_NET_NAMESPACE: &str = "no network namespace";

/// A pipe, as its reading and its writing end, both closed on `exec`.
fn pipe() -> Outcome<(fs::File, fs::File)> {
    let mut ends = [0; 2];
    // SAFETY: `ends` is writable and holds two descriptors.
    if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let [read, write] = ends;
    // SAFETY: `pipe2` returned two new descriptors that nothing else owns.
    Ok(unsafe {
        (
            fs::File::from(<OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(read)),
            fs::File::from(<OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(write)),
        )
    })
}

/// Bind the abstract name of [`TARGET_VARIABLE`] in another network namespace
/// and connect to it there, then connect to the same name from the test's
/// namespace, which must get `ECONNREFUSED`.
///
/// A child process, which has a single thread, as `unshare` needs, enters a new
/// network namespace, in a new user namespace when it may not make one
/// otherwise; binds and listens at the name, connects to it and accepts; tells
/// the helper through a pipe; and keeps its socket open until the helper closes
/// the other pipe. When it could make no namespace, the helper prints
/// [`NO_NET_NAMESPACE`] and exits 0.
fn helper_abstract_other_namespace() -> Outcome<()> {
    let name = std::env::var(TARGET_VARIABLE)?;
    let address = unix_address(&format!("@{name}"))?;
    let (mut ready_read, mut ready_write) = pipe()?;
    let (mut release_read, release_write) = pipe()?;
    io::stdout().flush()?;
    // SAFETY: the child only makes system calls and plain library calls before
    // it ends with `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if pid == 0 {
        drop(ready_read);
        drop(release_write);
        // SAFETY: `unshare` takes plain flags and touches no memory.
        let unshared = unsafe { libc::unshare(libc::CLONE_NEWNET) } == 0
            // SAFETY: as above.
            || unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } == 0;
        let status = if unshared {
            let own = UnixListener::bind_addr(&address).and_then(|listener| {
                let stream = UnixStream::connect_addr(&address)?;
                let accepted = listener.accept()?;
                Ok((listener, stream, accepted))
            });
            match own {
                Ok(sockets) => {
                    let mut rest = Vec::new();
                    let told = ready_write.write_all(b"y").is_ok();
                    // The helper reads until the end of the pipe.
                    drop(ready_write);
                    let released = release_read.read_to_end(&mut rest).is_ok();
                    drop(sockets);
                    i32::from(!(told && released))
                },
                Err(error) => {
                    eprintln!("abstract_other_namespace child: {error}");
                    1
                },
            }
        } else {
            i32::from(ready_write.write_all(b"n").is_err())
        };
        // SAFETY: `_exit` ends the child at once, without running the parent's
        // exit handlers.
        unsafe { libc::_exit(status) };
    }
    drop(ready_write);
    drop(release_read);
    let mut answer = Vec::new();
    ready_read.read_to_end(&mut answer)?;
    let outcome: Outcome<()> = match answer.as_slice() {
        b"y" => {
            match UnixStream::connect_addr(&address) {
                Err(error) if error.raw_os_error() == Some(libc::ECONNREFUSED) => Ok(()),
                other => Err(format!("the outer connect ended with {other:?}").into()),
            }
        },
        b"n" => {
            println!("{NO_NET_NAMESPACE}");
            Ok(())
        },
        _ => Err("the child told nothing".into()),
    };
    drop(release_write);
    let mut status = 0;
    // SAFETY: `status` is writable.
    if unsafe { libc::waitpid(pid, &raw mut status, 0) } != pid {
        return Err(io::Error::last_os_error().into());
    }
    outcome?;
    if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
        return Err(format!("the child ended with status {status:#x}").into());
    }
    Ok(())
}

/// Bind a TCP listener and a UDP socket to 127.0.0.1, and listen on the first.
fn helper_bind_listen() -> Outcome<()> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    writeln!(
        io::stdout(),
        "bound {} and {}",
        listener.local_addr()?,
        socket.local_addr()?
    )?;
    Ok(())
}

/// Make a `connect` to the target through the x32 interface, and report what it
/// returned.
fn helper_x32_connect() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let name = sockaddr_in(target()?)?;
    // SAFETY: the address is valid for its length until the call returns; the
    // kernel either runs the call or rejects the x32 number with `ENOSYS`.
    let returned = unsafe {
        libc::syscall(
            X32_SYSCALL_BIT | libc::SYS_connect,
            socket.as_raw_fd(),
            &raw const name,
            sockaddr_in_length()?,
        )
    };
    writeln!(io::stderr(), "x32 connect returned {returned}")?;
    Ok(())
}

/// The address of the first page above the null pointer, which is never mapped:
/// a socket address there cannot be read, by the tracer or the kernel.
const UNMAPPED_ADDRESS: usize = 0x1000;

/// Make a `connect` whose socket address is not mapped, and report what it
/// returned: the kernel fails it with `EFAULT` when it runs.
fn helper_unread_connect() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    // SAFETY: the kernel reads the address itself and fails with `EFAULT` on
    // memory that is not mapped; nothing in this process is touched.
    let returned = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            ptr::without_provenance(UNMAPPED_ADDRESS),
            sockaddr_in_length()?,
        )
    };
    writeln!(
        io::stderr(),
        "connect returned {returned}: {}",
        io::Error::last_os_error()
    )?;
    Ok(())
}

/// The socket address of `address` with the unspecified family (`AF_UNSPEC`)
/// instead of `AF_INET`, which an IPv4 UDP socket sends to as an IPv4 address.
fn unspecified_sockaddr(address: SocketAddr) -> Outcome<libc::sockaddr_in> {
    let mut name = sockaddr_in(address)?;
    name.sin_family = libc::sa_family_t::try_from(libc::AF_UNSPEC)?;
    Ok(name)
}

/// Send the datagram `kizz` with `sendto` from a UDP socket on 127.0.0.1 to the
/// target, named with the family `AF_UNSPEC`, which must succeed.
fn helper_unspecified_sendto() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let name = unspecified_sockaddr(target()?)?;
    let bytes = *b"kizz";
    // SAFETY: the buffer and the address are valid for the lengths given, and
    // live until the call returns.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            0,
            (&raw const name).cast(),
            sockaddr_in_length()?,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Disconnect a UDP socket with a `connect` to an address of the family
/// `AF_UNSPEC`, as glibc does, which must succeed.
fn helper_unspecified_connect() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let name = unspecified_sockaddr(target()?)?;
    // SAFETY: the address is valid for the length given, and lives until the
    // call returns.
    let returned = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const name).cast(),
            sockaddr_in_length()?,
        )
    };
    if returned < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Write `notice`, which starts with `NOTICE:`, to the standard error of this
/// process through [`io::stderr`], which the test harness does not capture, so
/// the output of a passing run shows it.
fn write_notice(notice: &str) -> io::Result<()> {
    writeln!(io::stderr(), "{notice}")
}

/// A TCP `connect` to a listener on 127.0.0.1 under `Deny` never reaches it: the
/// tracer kills the command and names the call, the address and the program.
#[test]
fn a_tcp_connect_over_ipv4_is_denied() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    let denial = assert_denied(&result, "connect", Protocol::Tcp, address).unwrap();
    assert!(
        denial.to_string().starts_with(&format!(
            "connect to {}{address} by ",
            protocol_word(&denial)
        )),
        "{denial}"
    );
    assert!(accepted_nothing(&listener).unwrap());
}

/// The network access of an allow-list of one entry: `protocol` to `address`.
fn allow(
    protocol: AllowedProtocol,
    address: SocketAddr,
) -> NetworkAccess {
    NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new([
        AllowEntry::host(address.ip(), address.port(), protocol),
    ]))))
}

/// A TCP listener and a UDP receiver on the same port of `ip`, or `None` when
/// the test process cannot listen on `ip` or finds no such port.
fn listener_and_receiver(ip: IpAddr) -> Option<(TcpListener, UdpSocket)> {
    for _ in 0..32 {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        if let Ok(receiver) = UdpSocket::bind(SocketAddr::new(ip, port)) {
            receiver.set_read_timeout(Some(QUIET)).ok()?;
            return Some((listener, receiver));
        }
    }
    None
}

/// Whether `receiver` got the datagram `kizz` within [`QUIET`].
fn received_kizz(receiver: &UdpSocket) -> bool {
    let mut datagram = [0_u8; 16];
    receiver
        .recv(&mut datagram)
        .is_ok_and(|length| datagram.get(..length) == Some(&b"kizz"[..]))
}

/// Whether `test` must stop because the tracer could not inspect the socket of
/// the run's call, as when a seccomp filter installed before kizz's own refuses
/// `pidfd_getfd`, and [`SKIP_VARIABLE`] says to skip it, with a notice.
fn skipped_uninspectable(
    test: &str,
    result: &RunResult,
) -> Outcome<bool> {
    let Some(NetworkDenial {
        reason: DenialReason::UninspectableSocket { detail },
        ..
    }) = &result.denial
    else {
        return Ok(false);
    };
    if !skip_mode() {
        return Ok(false);
    }
    write_notice(&format!(
        "NOTICE: {test}: the tracer could not inspect the socket ({detail}), as when a seccomp \
         filter installed before kizz's own refuses `pidfd_getfd`, so {SKIP_VARIABLE}=1 \
         skipped the test"
    ))?;
    Ok(true)
}

/// Check that `result` is a run that ended normally, with no denial, and that
/// recorded the connection to `destination` with the protocol of its socket,
/// which a run with a list learns; or return `false` when
/// [`skipped_uninspectable`] skips `test`.
fn assert_allowed(
    test: &str,
    result: &RunResult,
    destination: SocketAddr,
) -> Outcome<bool> {
    if skipped_uninspectable(test, result)? {
        return Ok(false);
    }
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    assert!(
        result.connections.iter().any(|connection| {
            matches!(connection, Connection::Ip(address, Some(_)) if *address == destination)
        }),
        "{result:?}"
    );
    Ok(true)
}

/// The checks of a list that holds only `TCP:<ip>:<port>`: a TCP `connect` to
/// that port reaches the listener, the command goes on, and the connection
/// carries TCP; a UDP `sendto` to the same port is denied as UDP and delivers
/// nothing; a TCP `connect` to another port of `ip` is denied as TCP and reaches
/// nothing.
fn check_a_tcp_rule(
    test: &str,
    ip: IpAddr,
) -> Outcome<()> {
    let Some((listener, receiver)) = listener_and_receiver(ip) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let address = listener.local_addr()?;
    let network = allow(AllowedProtocol::Tcp, address);
    let target = address.to_string();
    let request = helper("tcp_connect", &workspace.root, &target, network.clone())?;
    let result = run(&request)?;
    if !assert_allowed(test, &result, address)? {
        return Ok(());
    }
    assert!(!accepted_nothing(&listener)?);
    assert!(
        result
            .connections
            .contains(&Connection::Ip(address, Some(Protocol::Tcp))),
        "{result:?}"
    );

    let request = helper("udp_sendto", &workspace.root, &target, network.clone())?;
    let result = run(&request)?;
    let denial = assert_denied(&result, "sendto", Protocol::Udp, address)?;
    assert!(
        denial
            .to_string()
            .starts_with(&format!("sendto to UDP {address} by ")),
        "{denial}"
    );
    assert!(received_nothing(&receiver));

    let other = TcpListener::bind(SocketAddr::new(ip, 0))?;
    let other_address = other.local_addr()?;
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &other_address.to_string(),
        network,
    )?;
    let result = run(&request)?;
    assert_denied(&result, "connect", Protocol::Tcp, other_address)?;
    assert!(accepted_nothing(&other)?);
    Ok(())
}

/// With `TCP:127.0.0.1:<port>`, a TCP `connect` to the port passes, and a UDP
/// send to it and a TCP `connect` to another port are denied.
#[test]
fn a_tcp_rule_allows_tcp_to_its_port_only_over_ipv4() {
    check_a_tcp_rule(
        "a_tcp_rule_allows_tcp_to_its_port_only_over_ipv4",
        IpAddr::from([127, 0, 0, 1]),
    )
    .unwrap();
}

/// With `TCP:[::1]:<port>`, the same over IPv6.
#[test]
fn a_tcp_rule_allows_tcp_to_its_port_only_over_ipv6() {
    check_a_tcp_rule(
        "a_tcp_rule_allows_tcp_to_its_port_only_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// Run the `gated_connect` helper under `list`, which allows `gate`: once the
/// helper has connected to `gate`, and before it connects to `destination`,
/// grant `destination` to `list` over TCP when `grant` is set, then let the
/// helper go on.
fn run_gated(
    workspace: &Workspace,
    gate: &TcpListener,
    destination: SocketAddr,
    list: &Arc<LiveAllowList>,
    grant: bool,
) -> Outcome<RunResult> {
    let mut request = helper(
        "gated_connect",
        &workspace.root,
        &gate.local_addr()?.to_string(),
        NetworkAccess::Allow(Arc::clone(list)),
    )?;
    request.env.insert(
        OsString::from(SECOND_TARGET_VARIABLE),
        OsString::from(destination.to_string()),
    );
    gate.set_nonblocking(true)?;
    std::thread::scope(|scope| -> Outcome<RunResult> {
        let tracer = scope.spawn(|| run(&request));
        loop {
            match gate.accept() {
                Ok((mut stream, _)) => {
                    if grant {
                        list.allow(
                            destination.ip(),
                            AllowedProtocol::Tcp,
                            destination.port(),
                            "granted.example",
                        );
                    }
                    stream.set_nonblocking(false)?;
                    stream.write_all(b"g")?;
                    break;
                },
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // The helper never connects when the tracer could not inspect
                    // its socket; its run then ends without the gate.
                    if tracer.is_finished() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                },
                Err(error) => return Err(error.into()),
            }
        }
        let result = tracer
            .join()
            .map_err(|_| "the thread of the tracer panicked")??;
        Ok(result)
    })
}

/// A grant added to a command's live list while the command runs is honored by
/// its next call: a helper that is denied a destination in one run reaches it in
/// another run, where the test grants it between the helper's two `connect`
/// calls. Each run has its own list, and a grant to one is not in the other.
#[test]
fn a_grant_added_during_a_run_is_honored_by_the_next_call() {
    let test = "a_grant_added_during_a_run_is_honored_by_the_next_call";
    let workspace = Workspace::new().unwrap();
    let gate = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let destination_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let destination = destination_listener.local_addr().unwrap();
    let gate_entry = |address: SocketAddr| {
        Arc::new(LiveAllowList::new(AllowList::new([AllowEntry::host(
            address.ip(),
            address.port(),
            AllowedProtocol::Tcp,
        )])))
    };
    let gate_address = gate.local_addr().unwrap();

    let denied_list = gate_entry(gate_address);
    let result = run_gated(&workspace, &gate, destination, &denied_list, false).unwrap();
    if skipped_uninspectable(test, &result).unwrap() {
        return;
    }
    assert_denied(&result, "connect", Protocol::Tcp, destination).unwrap();
    assert!(accepted_nothing(&destination_listener).unwrap());

    let granted_list = gate_entry(gate_address);
    let result = run_gated(&workspace, &gate, destination, &granted_list, true).unwrap();
    if !assert_allowed(test, &result, destination).unwrap() {
        return;
    }
    assert!(!accepted_nothing(&destination_listener).unwrap());
    assert_eq!(
        granted_list
            .names(destination.ip())
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["granted.example"]
    );
    assert_eq!(denied_list.names(destination.ip()), Vec::<Arc<str>>::new());
    assert!(!denied_list.allows(
        kizz_trace::CallKind::Connect,
        Some(Protocol::Tcp),
        destination
    ));
}

/// The network access of an allow-list of one block: `protocol` to
/// `address/prefix` on `port`.
fn allow_block(
    protocol: AllowedProtocol,
    address: IpAddr,
    prefix: u8,
    port: u16,
) -> NetworkAccess {
    NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new([AllowEntry {
        address,
        prefix,
        port,
        protocol,
    }]))))
}

/// With `TCP:127.0.0.0/8:<port>`, a TCP `connect` to 127.0.0.1 on the port
/// passes; with `TCP:10.0.0.0/8:<port>`, which does not hold 127.0.0.1, it is
/// denied and reaches nothing; with `TCP:[::1/128]:<port>`, a TCP `connect` to
/// `::1` on the port passes.
#[test]
fn a_block_rule_allows_the_addresses_in_it_only() {
    let test = "a_block_rule_allows_the_addresses_in_it_only";
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let target = address.to_string();
    let inside = allow_block(
        AllowedProtocol::Tcp,
        IpAddr::from([127, 0, 0, 0]),
        8,
        address.port(),
    );
    let request = helper("tcp_connect", &workspace.root, &target, inside).unwrap();
    let result = run(&request).unwrap();
    if !assert_allowed(test, &result, address).unwrap() {
        return;
    }
    assert!(!accepted_nothing(&listener).unwrap());

    let outside = allow_block(
        AllowedProtocol::Tcp,
        IpAddr::from([10, 0, 0, 0]),
        8,
        address.port(),
    );
    let request = helper("tcp_connect", &workspace.root, &target, outside).unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "connect", Protocol::Tcp, address).unwrap();
    assert!(accepted_nothing(&listener).unwrap());

    let Ok(listener) = TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on ::1, skipped")).unwrap();
        return;
    };
    let address = listener.local_addr().unwrap();
    let network = allow_block(
        AllowedProtocol::Tcp,
        IpAddr::from(Ipv6Addr::LOCALHOST),
        128,
        address.port(),
    );
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        network,
    )
    .unwrap();
    let result = run(&request).unwrap();
    if !assert_allowed(test, &result, address).unwrap() {
        return;
    }
    assert!(!accepted_nothing(&listener).unwrap());
}

/// With `UDP:127.0.0.0/8:<port>`, a UDP `sendto` to 127.0.0.1 on the port
/// arrives; with `UDP:10.0.0.0/8:<port>`, which does not hold 127.0.0.1, it is
/// denied and the receiver gets nothing; with the block `UDP:127.0.0.0/8` on
/// another port, it is denied too.
#[test]
fn a_udp_block_rule_allows_the_addresses_in_it_only() {
    let test = "a_udp_block_rule_allows_the_addresses_in_it_only";
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let target = address.to_string();
    let inside = allow_block(
        AllowedProtocol::Udp,
        IpAddr::from([127, 0, 0, 0]),
        8,
        address.port(),
    );
    let request = helper("udp_sendto", &workspace.root, &target, inside).unwrap();
    let result = run(&request).unwrap();
    if !assert_allowed(test, &result, address).unwrap() {
        return;
    }
    assert!(received_kizz(&receiver));

    for (ip, port) in [
        (IpAddr::from([10, 0, 0, 0]), address.port()),
        (IpAddr::from([127, 0, 0, 0]), address.port().wrapping_add(1)),
    ] {
        let outside = allow_block(AllowedProtocol::Udp, ip, 8, port);
        let request = helper("udp_sendto", &workspace.root, &target, outside).unwrap();
        let result = run(&request).unwrap();
        assert_denied(&result, "sendto", Protocol::Udp, address).unwrap();
        assert!(received_nothing(&receiver), "{ip}:{port}");
    }
}

/// The checks of a list that holds only `UDP:<ip>:<port>`: a UDP `sendto` to the
/// port arrives; a TCP `connect` to it is denied as TCP and reaches nothing.
fn check_a_udp_rule(
    test: &str,
    ip: IpAddr,
) -> Outcome<()> {
    let Some((listener, receiver)) = listener_and_receiver(ip) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let address = receiver.local_addr()?;
    let network = allow(AllowedProtocol::Udp, address);
    let target = address.to_string();
    let request = helper("udp_sendto", &workspace.root, &target, network.clone())?;
    let result = run(&request)?;
    if !assert_allowed(test, &result, address)? {
        return Ok(());
    }
    assert!(received_kizz(&receiver));

    let request = helper("tcp_connect", &workspace.root, &target, network)?;
    let result = run(&request)?;
    assert_denied(&result, "connect", Protocol::Tcp, address)?;
    assert!(accepted_nothing(&listener)?);
    Ok(())
}

/// With `UDP:127.0.0.1:<port>`, a UDP `sendto` to the port arrives, and a TCP
/// `connect` to it is denied.
#[test]
fn a_udp_rule_allows_udp_to_its_port_only_over_ipv4() {
    check_a_udp_rule(
        "a_udp_rule_allows_udp_to_its_port_only_over_ipv4",
        IpAddr::from([127, 0, 0, 1]),
    )
    .unwrap();
}

/// With `UDP:[::1]:<port>`, the same over IPv6.
#[test]
fn a_udp_rule_allows_udp_to_its_port_only_over_ipv6() {
    check_a_udp_rule(
        "a_udp_rule_allows_udp_to_its_port_only_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// The checks of a list that holds only `ANY:<ip>:<port>`: both a TCP `connect`
/// and a UDP `sendto` to the port arrive, and both are recorded.
fn check_an_any_rule(
    test: &str,
    ip: IpAddr,
) -> Outcome<()> {
    let Some((listener, receiver)) = listener_and_receiver(ip) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let address = listener.local_addr()?;
    let network = allow(AllowedProtocol::Any, address);
    let target = address.to_string();
    let request = helper("tcp_connect", &workspace.root, &target, network.clone())?;
    let result = run(&request)?;
    if !assert_allowed(test, &result, address)? {
        return Ok(());
    }
    assert!(!accepted_nothing(&listener)?);
    let request = helper("udp_sendto", &workspace.root, &target, network)?;
    let result = run(&request)?;
    assert!(assert_allowed(test, &result, address)?);
    assert!(received_kizz(&receiver));
    Ok(())
}

/// With `ANY:127.0.0.1:<port>`, both a TCP `connect` and a UDP `sendto` to the
/// port arrive, and both are recorded.
#[test]
fn an_any_rule_allows_tcp_and_udp_to_its_port() {
    check_an_any_rule(
        "an_any_rule_allows_tcp_and_udp_to_its_port",
        IpAddr::from([127, 0, 0, 1]),
    )
    .unwrap();
}

/// With `ANY:[::1]:<port>`, the same over IPv6.
#[test]
fn an_any_rule_allows_tcp_and_udp_to_its_port_over_ipv6() {
    check_an_any_rule(
        "an_any_rule_allows_tcp_and_udp_to_its_port_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// A UDP receiver on `ip` that waits [`QUIET`] for a datagram, or `None` when
/// the test process cannot listen on `ip`.
fn receiver_on(ip: IpAddr) -> Option<UdpSocket> {
    let receiver = UdpSocket::bind(SocketAddr::new(ip, 0)).ok()?;
    receiver.set_read_timeout(Some(QUIET)).ok()?;
    Some(receiver)
}

/// The checks of a `sendmmsg` on `ip` whose first message goes to an allowed
/// destination and whose second goes to one that the list does not hold: it is
/// denied as a whole, on the refused destination, and delivers neither message.
fn check_a_sendmmsg_with_one_refused_destination(
    test: &str,
    ip: IpAddr,
) -> Outcome<()> {
    let (Some(allowed), Some(refused)) = (receiver_on(ip), receiver_on(ip)) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let allowed_address = allowed.local_addr()?;
    let refused_address = refused.local_addr()?;
    let mut request = helper(
        "udp_sendmmsg_pair",
        &workspace.root,
        &allowed_address.to_string(),
        allow(AllowedProtocol::Any, allowed_address),
    )?;
    request.env.insert(
        OsString::from(SECOND_TARGET_VARIABLE),
        OsString::from(refused_address.to_string()),
    );
    let result = run(&request)?;
    if skipped_uninspectable(test, &result)? {
        return Ok(());
    }
    assert_denied(&result, "sendmmsg", Protocol::Udp, refused_address)?;
    assert!(received_nothing(&allowed));
    assert!(received_nothing(&refused));
    Ok(())
}

/// A `sendmmsg` over IPv4 with one allowed and one refused destination is denied
/// as a whole and delivers neither message.
#[test]
fn a_sendmmsg_with_one_refused_destination_delivers_nothing() {
    check_a_sendmmsg_with_one_refused_destination(
        "a_sendmmsg_with_one_refused_destination_delivers_nothing",
        IpAddr::from([127, 0, 0, 1]),
    )
    .unwrap();
}

/// The same `sendmmsg` over IPv6.
#[test]
fn a_sendmmsg_with_one_refused_destination_delivers_nothing_over_ipv6() {
    check_a_sendmmsg_with_one_refused_destination(
        "a_sendmmsg_with_one_refused_destination_delivers_nothing_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// A UDP `sendto` from an IPv6 socket to the IPv4-mapped address of a receiver on
/// 127.0.0.1 matches the IPv4 entry `UDP:127.0.0.1:<port>`, and arrives.
#[test]
fn an_ipv4_mapped_destination_matches_an_ipv4_entry() {
    let test = "an_ipv4_mapped_destination_matches_an_ipv4_entry";
    let dual_stack = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))).is_ok()
        && fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
            .is_ok_and(|value| value.trim() == "0");
    if !dual_stack {
        write_notice(&format!(
            "NOTICE: {test}: IPv6 sockets cannot send to IPv4 addresses here, skipped"
        ))
        .unwrap();
        return;
    }
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "udp_sendto_mapped",
        &workspace.root,
        &address.to_string(),
        allow(AllowedProtocol::Udp, address),
    )
    .unwrap();
    let result = run(&request).unwrap();
    let SocketAddr::V4(v4) = address else {
        panic!("the receiver is not on an IPv4 address");
    };
    let mapped = SocketAddr::from((v4.ip().to_ipv6_mapped(), v4.port()));
    if !assert_allowed(test, &result, mapped).unwrap() {
        return;
    }
    assert!(received_kizz(&receiver));
}

/// A `sendto` from a thread whose descriptor table is its own, whose socket the
/// tracer therefore cannot copy from the process's table, fails closed under an
/// allow-list that holds its destination: it is denied as a socket that could
/// not be inspected, with its destination and no protocol, and delivers nothing.
#[test]
fn a_socket_that_cannot_be_inspected_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "unshared_sendto",
        &workspace.root,
        &address.to_string(),
        allow(AllowedProtocol::Udp, address),
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.expect("the run names a denial");
    assert_eq!(denial.system_call, "sendto");
    assert_eq!(denial.destination, Some(address));
    assert_eq!(denial.protocol, None);
    assert_eq!(denial.program, Some(this_executable().unwrap()));
    match &denial.reason {
        DenialReason::UninspectableSocket { detail } => {
            assert!(detail.contains("descriptor"), "{detail}");
        },
        other => panic!("expected a socket that could not be inspected, got {other:?}"),
    }
    assert!(
        denial
            .to_string()
            .starts_with(&format!("sendto to {address} by ")),
        "{denial}"
    );
    assert!(received_nothing(&receiver));
}

/// A TCP `connect` to a listener on `::1` under `Deny` is denied the same way.
#[test]
fn a_tcp_connect_over_ipv6_is_denied() {
    let workspace = Workspace::new().unwrap();
    let Ok(listener) = TcpListener::bind("[::1]:0") else {
        write_notice("NOTICE: a_tcp_connect_over_ipv6_is_denied: cannot listen on ::1, skipped")
            .unwrap();
        return;
    };
    let address = listener.local_addr().unwrap();
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "connect", Protocol::Tcp, address).unwrap();
    assert!(accepted_nothing(&listener).unwrap());
}

/// A UDP `sendto` to a receiver on 127.0.0.1 under `Deny` delivers nothing.
#[test]
fn a_udp_sendto_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "udp_sendto",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "sendto", Protocol::Udp, address).unwrap();
    assert!(received_nothing(&receiver));
}

/// A UDP `sendmsg` to a receiver on 127.0.0.1 under `Deny` delivers nothing.
#[test]
fn a_udp_sendmsg_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "udp_sendmsg",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "sendmsg", Protocol::Udp, address).unwrap();
    assert!(received_nothing(&receiver));
}

/// A `sendmmsg` whose second message has an IP destination under `Deny` is denied
/// as a whole, and delivers nothing.
#[test]
fn a_sendmmsg_with_one_ip_destination_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "udp_sendmmsg",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "sendmmsg", Protocol::Udp, address).unwrap();
    assert!(received_nothing(&receiver));
}

/// A denial in a grandchild kills the whole tree: a sleeping sibling and the root
/// are dead when the run returns, and the process tree attributes the denial to
/// the grandchild's program.
#[test]
fn a_denial_in_a_grandchild_kills_the_whole_tree() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let executable = std::env::current_exe().unwrap();
    let mut script_args = vec![
        "sh",
        "-c",
        r#"sleep 30 & echo $! > sibling.pid; sh -c '"$@"; true' sh "$@"; wait"#,
        "sh",
    ];
    let executable_text = executable.to_str().unwrap().to_owned();
    script_args.push(&executable_text);
    script_args.extend_from_slice(&HELPER_ARGS);
    let mut request = request(
        Path::new("/bin/sh"),
        &script_args,
        &workspace.root,
        NetworkAccess::Deny,
    )
    .unwrap();
    request.tree = true;
    request.env.extend([
        (
            OsString::from(HELPER_VARIABLE),
            OsString::from("tcp_connect"),
        ),
        (
            OsString::from(TARGET_VARIABLE),
            OsString::from(address.to_string()),
        ),
        (
            OsString::from(PID_FILE_VARIABLE),
            workspace.path("helper.pid").into_os_string(),
        ),
    ]);
    let result = run(&request).unwrap();
    let denial = assert_denied(&result, "connect", Protocol::Tcp, address).unwrap();
    let sibling: i32 = fs::read_to_string(workspace.path("sibling.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(has_exited(sibling), "the sibling {sibling} survived");
    let helper: u32 = fs::read_to_string(workspace.path("helper.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(denial.pid, helper);
    let tree = result.tree.as_ref().expect("the run kept its tree");
    let denied: Vec<(&AbsolutePath, Option<&NetworkDenial>)> = tree
        .processes
        .iter()
        .flat_map(|process| &process.programs)
        .filter(|program| program.denial.is_some())
        .map(|program| (&program.path, program.denial.as_ref()))
        .collect();
    assert_eq!(denied, [(&this_executable().unwrap(), Some(&denial))]);
    assert!(
        tree.processes
            .iter()
            .all(|process| process.status != Some(Termination::Exited(0))),
        "{tree:?}"
    );
    assert!(accepted_nothing(&listener).unwrap());
}

/// A command that connects to a Unix socket and reads a file under `Deny` runs as
/// before: the connection is recorded, and nothing is denied.
#[test]
fn a_unix_socket_connect_is_recorded_and_not_denied() {
    let workspace = Workspace::new().unwrap();
    fs::write(workspace.path("data.txt"), b"data").unwrap();
    let listener = UnixListener::bind(workspace.path("server.sock")).unwrap();
    let request = helper("unix_stream", &workspace.root, "", NetworkAccess::Deny).unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    assert_eq!(connections(&result), [format!(
        "Unix socket {}",
        workspace.path("server.sock").display()
    )]);
    let mut nothing = Vec::new();
    let (mut accepted, _) = listener.accept().unwrap();
    accepted.read_to_end(&mut nothing).unwrap();
}

/// A `connect` to a Unix socket whose path is in the request's refused sockets,
/// which only the request of `kizz execute` fills, gets `ECONNREFUSED` under
/// `False`, a list and `True`, and the command goes on and exits normally: the
/// listener accepts nothing, and the result has the soft refusal of the kind
/// `ResolverSocket`, no connection and no denial.
#[test]
fn a_connect_to_a_refused_socket_of_the_request_is_refused_softly() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        fs::write(workspace.path("data.txt"), b"data").unwrap();
        let socket = workspace.path("server.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut request = helper("unix_refused", &workspace.root, "", network).unwrap();
        let path = AbsolutePath::new(&socket).unwrap();
        request.refused_sockets = BTreeSet::from([path.clone()]);
        let result = run(&request).unwrap();
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{mode}: {result:?}"
        );
        assert_eq!(result.denial, None, "{mode}");
        assert_eq!(connections(&result), Vec::<String>::new(), "{mode}");
        assert_eq!(
            result.refusals,
            BTreeSet::from([SoftRefusal {
                kind: RefusalKind::ResolverSocket,
                target: Connection::UnixPath(path, None),
            }]),
            "{mode}"
        );
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ),
            "{mode}"
        );
    }
}

/// The same `connect` to a Unix socket whose path is not in the request's
/// refused sockets reaches the listener and is recorded, in every mode, with
/// no soft refusal and no denial, as `kizz execute` allows and records every
/// socket but the resolver sockets.
#[test]
fn a_connect_to_a_socket_that_the_request_does_not_refuse_connects() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        fs::write(workspace.path("data.txt"), b"data").unwrap();
        let socket = workspace.path("server.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut request = helper("unix_stream", &workspace.root, "", network).unwrap();
        request.refused_sockets =
            BTreeSet::from([AbsolutePath::new(workspace.path("other.sock")).unwrap()]);
        let result = run(&request).unwrap();
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{mode}: {result:?}"
        );
        assert_eq!(result.denial, None, "{mode}");
        assert!(result.refusals.is_empty(), "{mode}: {result:?}");
        assert_eq!(
            connections(&result),
            [format!("Unix socket {}", socket.display())],
            "{mode}"
        );
        let mut nothing = Vec::new();
        let (mut accepted, _) = listener.accept().unwrap();
        accepted.read_to_end(&mut nothing).unwrap();
    }
}

/// A socket policy that allows exactly the sockets it holds.
#[derive(Debug)]
struct Listed(Vec<Connection>);

impl SocketPolicy for Listed {
    fn allows(
        &self,
        socket: &Connection,
    ) -> bool {
        self.0.contains(socket)
    }
}

/// The socket access that allows exactly `sockets`.
fn listed(sockets: Vec<Connection>) -> SocketAccess {
    SocketAccess::Allow(Arc::new(Listed(sockets)))
}

/// The Unix socket at `path`, as a connection names it.
fn unix_path(path: &Path) -> Outcome<Connection> {
    Ok(Connection::UnixPath(AbsolutePath::new(path)?, None))
}

/// A name for an abstract Unix socket of `workspace`, which no other test
/// uses: the name of its temporary directory.
fn abstract_name(workspace: &Workspace) -> Outcome<String> {
    let directory = workspace
        .root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("the workspace has no name")?;
    Ok(format!("kizz-test-{directory}"))
}

/// Run the script `script` of [`helper_unix_script`] in `workspace` under
/// `network` and `sockets`.
fn run_script(
    workspace: &Workspace,
    script: &str,
    network: NetworkAccess,
    sockets: SocketAccess,
) -> Outcome<RunResult> {
    let mut request = helper("unix_script", &workspace.root, script, network)?;
    request.sockets = sockets;
    Ok(run(&request)?)
}

/// Check that the script of `result`, under the network access named `mode`,
/// ran to its end and exited 0, so that each of its calls had the outcome that
/// it expected; that nothing was denied; that the soft refusals are exactly
/// those of the Unix sockets `refused`; and that the connections are exactly
/// `connected`.
fn assert_script(
    mode: &str,
    result: &RunResult,
    refused: &[Connection],
    connected: &[Connection],
) {
    assert_eq!(
        result.termination,
        Termination::Exited(0),
        "{mode}: {result:?}"
    );
    assert_eq!(result.denial, None, "{mode}");
    let refusals: BTreeSet<SoftRefusal> = refused
        .iter()
        .map(|target| {
            SoftRefusal {
                kind: RefusalKind::UnixSocket,
                target: target.clone(),
            }
        })
        .collect();
    assert_eq!(result.refusals, refusals, "{mode}");
    let connections: BTreeSet<Connection> = connected.iter().cloned().collect();
    assert_eq!(result.connections, connections, "{mode}");
}

/// Whether `listener` has no pending connection.
fn unix_accepted_nothing(listener: &UnixListener) -> Outcome<bool> {
    listener.set_nonblocking(true)?;
    Ok(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ))
}

/// Whether `socket` has no pending datagram.
fn unix_received_nothing(socket: &UnixDatagram) -> Outcome<bool> {
    socket.set_nonblocking(true)?;
    let mut buffer = [0_u8; 8];
    Ok(matches!(
        socket.recv(&mut buffer),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ))
}

/// Under `SocketAccess::Deny`, in every network mode, a stream `connect` to a
/// listener of the test by absolute path, by relative path and by abstract
/// name gets `ECONNREFUSED`, and the helper goes on and exits 0: the listeners
/// accept nothing, and the result has one soft refusal for each socket, with
/// the relative path resolved, no connection and no denial.
#[test]
fn a_unix_connect_that_the_access_denies_is_refused_softly() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let socket = workspace.path("server.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let name = abstract_name(&workspace).unwrap();
        let named = UnixListener::bind_addr(&unix_address(&format!("@{name}")).unwrap()).unwrap();
        let script = format!(
            "connect:refused:{};connect:refused:server.sock;connect:refused:@{name}",
            socket.display()
        );
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        let refused = [
            unix_path(&socket).unwrap(),
            Connection::UnixAbstract(name.into_bytes()),
        ];
        assert_script(mode, &result, &refused, &[]);
        assert!(unix_accepted_nothing(&listener).unwrap(), "{mode}");
        assert!(unix_accepted_nothing(&named).unwrap(), "{mode}");
    }
}

/// Under `SocketAccess::Deny`, in every network mode, a datagram `sendto` to a
/// socket that the test bound, and a `sendmsg` that names it in `msg_name`,
/// are refused the same way and deliver nothing.
#[test]
fn a_unix_send_that_the_access_denies_is_refused_softly() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let path = workspace.path("datagram.sock");
        let socket = UnixDatagram::bind(&path).unwrap();
        let script = format!("sendto:refused:{0};sendmsg:refused:{0}", path.display());
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[unix_path(&path).unwrap()], &[]);
        assert!(unix_received_nothing(&socket).unwrap(), "{mode}");
    }
}

/// Under `SocketAccess::Allow`, in every network mode, a `connect` to a socket
/// that the policy allows succeeds and is recorded, and one to a socket that
/// it does not allow is refused softly in the same run.
#[test]
fn a_unix_socket_that_the_policy_allows_connects() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let allowed = workspace.path("allowed.sock");
        let other = workspace.path("other.sock");
        let allowed_listener = UnixListener::bind(&allowed).unwrap();
        let other_listener = UnixListener::bind(&other).unwrap();
        let script = format!(
            "connect:ok:{};connect:refused:{}",
            allowed.display(),
            other.display()
        );
        let allowed_socket = unix_path(&allowed).unwrap();
        let access = listed(vec![allowed_socket.clone()]);
        let result = run_script(&workspace, &script, network, access).unwrap();
        assert_script(mode, &result, &[unix_path(&other).unwrap()], &[
            allowed_socket,
        ]);
        assert!(!unix_accepted_nothing(&allowed_listener).unwrap(), "{mode}");
        assert!(unix_accepted_nothing(&other_listener).unwrap(), "{mode}");
    }
}

/// Under `SocketAccess::AllowAll`, in every network mode, a `connect` and a
/// datagram `sendto` run as before: both are recorded, and nothing is
/// refused.
#[test]
fn every_unix_socket_connects_under_allow_all() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let stream = workspace.path("server.sock");
        let datagram = workspace.path("datagram.sock");
        let listener = UnixListener::bind(&stream).unwrap();
        let socket = UnixDatagram::bind(&datagram).unwrap();
        let script = format!(
            "connect:ok:{};sendto:ok:{}",
            stream.display(),
            datagram.display()
        );
        let result = run_script(&workspace, &script, network, SocketAccess::AllowAll).unwrap();
        assert_script(mode, &result, &[], &[
            unix_path(&stream).unwrap(),
            unix_path(&datagram).unwrap(),
        ]);
        assert!(!unix_accepted_nothing(&listener).unwrap(), "{mode}");
        assert!(!unix_received_nothing(&socket).unwrap(), "{mode}");
    }
}

/// Under `SocketAccess::Deny`, in every network mode, a `connect` to a path
/// where nothing exists is refused softly too, with `ECONNREFUSED` instead of
/// the kernel's `ENOENT`: the tracer decides before the call runs.
#[test]
fn a_unix_connect_to_a_missing_path_is_refused_softly() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let missing = workspace.path("missing.sock");
        let script = format!("connect:refused:{}", missing.display());
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[unix_path(&missing).unwrap()], &[]);
    }
}

/// Under `SocketAccess::Deny`, in every network mode, `socketpair`, and a
/// `bind`, `listen`, `connect` and `accept` in one process on its own socket,
/// are not refused.
#[test]
fn socketpair_and_an_own_listener_are_not_refused() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let own = workspace.path("own.sock");
        let script = format!("pair;listen:{0};connect:ok:{0};accept:{0}", own.display());
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[], &[unix_path(&own).unwrap()]);
    }
}

/// A socket policy that allows every Unix socket path under the directory it
/// holds, by whole components, as the pattern `<dir>/**` does, and no abstract
/// name. It reads only the path that the tracer gives it, so a path that the
/// tracer did not resolve would pass it by its `..` components.
#[derive(Debug)]
struct Under(PathBuf);

impl SocketPolicy for Under {
    fn allows(
        &self,
        socket: &Connection,
    ) -> bool {
        matches!(socket, Connection::UnixPath(path, _) if path.as_path().starts_with(&self.0))
    }
}

/// The socket access that allows every Unix socket path under `directory`.
fn under(directory: &Path) -> SocketAccess {
    SocketAccess::Allow(Arc::new(Under(directory.to_path_buf())))
}

/// The Unix socket that the command named at `given`, a path that it gave,
/// which the tracer resolved to `resolved`, as a connection names it.
fn resolved_path(
    given: &Path,
    resolved: &Path,
) -> Outcome<Connection> {
    Ok(Connection::UnixPath(
        AbsolutePath::new(given)?,
        Some(AbsolutePath::new(resolved)?),
    ))
}

/// A workspace with the directories `allowed`, `other` and `elsewhere`, a
/// stream listener at `allowed/s.sock` and one at `other/s.sock`, in that
/// order.
fn linked_workspace() -> Outcome<(Workspace, UnixListener, UnixListener)> {
    let workspace = Workspace::new()?;
    for directory in ["allowed", "other", "elsewhere"] {
        fs::create_dir(workspace.path(directory))?;
    }
    let allowed = UnixListener::bind(workspace.path("allowed/s.sock"))?;
    let other = UnixListener::bind(workspace.path("other/s.sock"))?;
    Ok((workspace, allowed, other))
}

/// Under a policy that allows `<dir>/allowed/**`, in every network mode, a
/// `connect` to `<dir>/allowed/../other/s.sock`, which names a listener of the
/// test outside the allowed directory, is refused softly: the tracer resolves
/// the `..` before the policy sees the path. The listener accepts nothing, and
/// the refusal names the path as given and the one that it reached. The same
/// holds for the relative path `allowed/../other/s.sock`, resolved from the
/// thread's working directory.
#[test]
fn a_dot_dot_escape_from_an_allowed_directory_is_refused() {
    for (mode, network) in every_mode() {
        let (workspace, _allowed, other) = linked_workspace().unwrap();
        let given = workspace.path("allowed/../other/s.sock");
        let script = format!(
            "connect:refused:{};connect:refused:allowed/../other/s.sock",
            given.display()
        );
        let access = under(&workspace.path("allowed"));
        let result = run_script(&workspace, &script, network, access).unwrap();
        let refused = resolved_path(&given, &workspace.path("other/s.sock")).unwrap();
        assert_script(mode, &result, &[refused], &[]);
        assert!(unix_accepted_nothing(&other).unwrap(), "{mode}");
    }
}

/// Under a policy that allows `<dir>/allowed/**`, in every network mode, a
/// symbolic link in the allowed directory to a socket outside it is refused
/// softly, whether the link is the final component, `allowed/link.sock`, or a
/// directory component, `allowed/d/s.sock` with `allowed/d` a link to `other`:
/// the listener accepts nothing, and each refusal names both paths.
#[test]
fn a_link_to_a_socket_that_is_not_allowed_is_refused() {
    for (mode, network) in every_mode() {
        let (workspace, _allowed, other) = linked_workspace().unwrap();
        let target = workspace.path("other/s.sock");
        let link = workspace.path("allowed/link.sock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let directory = workspace.path("allowed/d");
        std::os::unix::fs::symlink(workspace.path("other"), &directory).unwrap();
        let through = workspace.path("allowed/d/s.sock");
        let script = format!(
            "connect:refused:{};connect:refused:{}",
            link.display(),
            through.display()
        );
        let access = under(&workspace.path("allowed"));
        let result = run_script(&workspace, &script, network, access).unwrap();
        assert_script(
            mode,
            &result,
            &[
                resolved_path(&link, &target).unwrap(),
                resolved_path(&through, &target).unwrap(),
            ],
            &[],
        );
        assert!(unix_accepted_nothing(&other).unwrap(), "{mode}");
    }
}

/// Under a policy that allows `<dir>/allowed/**`, in every network mode, a
/// symbolic link outside the allowed directory to an allowed socket connects,
/// by an absolute and by a relative path, although neither path matches the
/// policy: the connection names the path as given and the one that it
/// reached, and the listener accepts both. A datagram `sendto` through such a
/// link, with a link of a relative target, is delivered the same way.
#[test]
fn a_link_to_an_allowed_socket_is_allowed() {
    for (mode, network) in every_mode() {
        let (workspace, allowed, _other) = linked_workspace().unwrap();
        let target = workspace.path("allowed/s.sock");
        let link = workspace.path("elsewhere/link.sock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let datagram_path = workspace.path("allowed/d.sock");
        let datagram = UnixDatagram::bind(&datagram_path).unwrap();
        let datagram_link = workspace.path("elsewhere/d.sock");
        std::os::unix::fs::symlink("../allowed/d.sock", &datagram_link).unwrap();
        let script = format!(
            "connect:ok:{};connect:ok:elsewhere/link.sock;sendto:ok:{}",
            link.display(),
            datagram_link.display()
        );
        let access = under(&workspace.path("allowed"));
        let result = run_script(&workspace, &script, network, access).unwrap();
        assert_script(mode, &result, &[], &[
            resolved_path(&link, &target).unwrap(),
            resolved_path(&datagram_link, &datagram_path).unwrap(),
        ]);
        allowed.set_nonblocking(true).unwrap();
        for _ in 0..2 {
            allowed.accept().unwrap();
        }
        assert!(!unix_received_nothing(&datagram).unwrap(), "{mode}");
    }
}

/// Under a policy that allows `<dir>/allowed/**`, in every network mode, a
/// path that the policy would match as given but that cannot be resolved is
/// refused softly, with `ECONNREFUSED` instead of the kernel's `ENOENT` or
/// `ELOOP`, and never matched as given: a missing socket, a missing directory
/// component, and a link that points to itself. Each refusal names only the
/// path as given.
#[test]
fn a_socket_path_that_cannot_be_resolved_is_refused() {
    for (mode, network) in every_mode() {
        let (workspace, ..) = linked_workspace().unwrap();
        let missing = workspace.path("allowed/missing.sock");
        let missing_directory = workspace.path("allowed/none/s.sock");
        let looped = workspace.path("allowed/loop.sock");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let script = format!(
            "connect:refused:{};connect:refused:{};connect:refused:{}",
            missing.display(),
            missing_directory.display(),
            looped.display()
        );
        let access = under(&workspace.path("allowed"));
        let result = run_script(&workspace, &script, network, access).unwrap();
        assert_script(
            mode,
            &result,
            &[
                unix_path(&missing).unwrap(),
                unix_path(&missing_directory).unwrap(),
                unix_path(&looped).unwrap(),
            ],
            &[],
        );
    }
}

/// Nothing is resolved under `SocketAccess::Deny` or `SocketAccess::AllowAll`,
/// in every network mode: a link to a socket of the test is refused under
/// `Deny`, and connects under `AllowAll`, each named only by the path as
/// given. Under a policy that allows `<dir>/allowed/**`, the tree's own socket
/// outside it, reached through a link, is not the tree's own, while the path
/// that it bound is, and an abstract name is judged by its name, unresolved.
#[test]
fn no_path_is_resolved_without_a_pattern_list() {
    for (mode, network) in every_mode() {
        let (workspace, _allowed, _other) = linked_workspace().unwrap();
        let link = workspace.path("elsewhere/link.sock");
        std::os::unix::fs::symlink(workspace.path("other/s.sock"), &link).unwrap();
        let script = format!("connect:refused:{}", link.display());
        let result = run_script(&workspace, &script, network.clone(), SocketAccess::Deny).unwrap();
        assert_script(
            &format!("{mode}, Deny"),
            &result,
            &[unix_path(&link).unwrap()],
            &[],
        );
        let script = format!("connect:ok:{}", link.display());
        let result =
            run_script(&workspace, &script, network.clone(), SocketAccess::AllowAll).unwrap();
        assert_script(&format!("{mode}, AllowAll"), &result, &[], &[unix_path(
            &link,
        )
        .unwrap()]);

        let own = workspace.path("own.sock");
        let own_link = workspace.path("elsewhere/own.sock");
        std::os::unix::fs::symlink(&own, &own_link).unwrap();
        let name = abstract_name(&workspace).unwrap();
        let named = UnixListener::bind_addr(&unix_address(&format!("@{name}")).unwrap()).unwrap();
        let script = format!(
            "listen:{0};connect:ok:{0};accept:{0};connect:refused:{1};connect:refused:@{name}",
            own.display(),
            own_link.display()
        );
        let access = under(&workspace.path("allowed"));
        let result = run_script(&workspace, &script, network, access).unwrap();
        assert_script(
            &format!("{mode}, own"),
            &result,
            &[
                resolved_path(&own_link, &own).unwrap(),
                Connection::UnixAbstract(name.into_bytes()),
            ],
            &[unix_path(&own).unwrap()],
        );
        assert!(unix_accepted_nothing(&named).unwrap(), "{mode}");
    }
}

/// A command that is both server and client: the helper binds a stream
/// listener and a datagram socket at paths in the workspace, and child
/// processes of it connect and send to them. Under `SocketAccess::Deny`, and
/// under a policy that allows nothing, in every network mode, both calls
/// succeed, the helper accepts and receives, both connections are recorded,
/// and nothing is refused.
#[test]
fn the_tree_own_sockets_are_allowed() {
    for (mode, network) in every_mode() {
        for (access_name, access) in [
            ("Deny", SocketAccess::Deny),
            ("nothing allowed", listed(Vec::new())),
        ] {
            let workspace = Workspace::new().unwrap();
            let stream = workspace.path("server.sock");
            let datagram = workspace.path("datagram.sock");
            let script = format!(
                "listen:{0};dgram:{1};child:connect:ok:{0};child:sendto:ok:{1};accept:{0};recv:{1}",
                stream.display(),
                datagram.display()
            );
            let result = run_script(&workspace, &script, network.clone(), access).unwrap();
            assert_script(&format!("{mode}, {access_name}"), &result, &[], &[
                unix_path(&stream).unwrap(),
                unix_path(&datagram).unwrap(),
            ]);
        }
    }
}

/// An abstract socket that the helper bound is allowed by name to a child of
/// it under `SocketAccess::Deny`, in every network mode.
#[test]
fn the_tree_own_abstract_socket_is_allowed() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let name = abstract_name(&workspace).unwrap();
        let script = format!("listen:@{name};child:connect:ok:@{name};accept:@{name}");
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[], &[Connection::UnixAbstract(
            name.into_bytes(),
        )]);
    }
}

/// An abstract name that the tree bound in another network namespace is its
/// own only there: the test listens at a name in its own namespace; a child of
/// the helper enters a new network namespace, binds the same name there and
/// connects to it, which is allowed; the helper, still in the test's
/// namespace, then connects to the name and is refused softly. Under
/// `SocketAccess::Deny` and a policy that allows nothing, in every network
/// mode, the result has the one refusal and the one connection, no denial,
/// and the test's listener accepts nothing. Skipped with a notice where no
/// network namespace can be made.
#[test]
fn an_abstract_name_bound_in_another_network_namespace_is_not_own() {
    let test = "an_abstract_name_bound_in_another_network_namespace_is_not_own";
    for (mode, network) in every_mode() {
        for (access_name, access) in [
            ("Deny", SocketAccess::Deny),
            ("nothing allowed", listed(Vec::new())),
        ] {
            let workspace = Workspace::new().unwrap();
            let name = abstract_name(&workspace).unwrap();
            let listener =
                UnixListener::bind_addr(&unix_address(&format!("@{name}")).unwrap()).unwrap();
            let mut request = helper(
                "abstract_other_namespace",
                &workspace.root,
                &name,
                network.clone(),
            )
            .unwrap();
            request.sockets = access;
            let result = run(&request).unwrap();
            let stdout = match &result.output {
                CapturedOutput::Split { stdout, .. } => {
                    String::from_utf8_lossy(stdout).into_owned()
                },
                CapturedOutput::Merged { output } => String::from_utf8_lossy(output).into_owned(),
            };
            if stdout
                .lines()
                .any(|line| line.starts_with(NO_NET_NAMESPACE))
            {
                write_notice(&format!("NOTICE: {test}: {NO_NET_NAMESPACE}, skipped")).unwrap();
                return;
            }
            let socket = [Connection::UnixAbstract(name.into_bytes())];
            assert_script(&format!("{mode}, {access_name}"), &result, &socket, &socket);
            assert!(
                unix_accepted_nothing(&listener).unwrap(),
                "{mode}, {access_name}"
            );
        }
    }
}

/// Wait up to ten seconds for a file at `path` to exist.
fn wait_for(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(path.exists(), "{} never appeared", path.display());
}

/// A path that the helper bound, and that a process outside the traced tree
/// then bound again, is no longer the tree's own: the helper binds a listener
/// and keeps it open; the test binds a listener at another name and renames
/// it over the helper's path, so that the file has another inode; the
/// helper's `connect` to the path is then refused softly under
/// `SocketAccess::Deny`, in every network mode, and the outside listener
/// accepts nothing.
#[test]
fn a_path_bound_again_outside_the_tree_is_not_its_own() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let socket = workspace.path("server.sock");
        let bound = workspace.path("bound");
        let go = workspace.path("go");
        let outside = workspace.path("outside.sock");
        let script = format!(
            "listen:{0};signal:{1};wait:{2};connect:refused:{0}",
            socket.display(),
            bound.display(),
            go.display()
        );
        let (result, listener) = std::thread::scope(|scope| {
            let workspace = &workspace;
            let script = &script;
            let traced = scope
                .spawn(move || run_script(workspace, script, network, SocketAccess::Deny).unwrap());
            wait_for(&bound);
            let listener = UnixListener::bind(&outside).unwrap();
            fs::rename(&outside, &socket).unwrap();
            fs::write(&go, b"").unwrap();
            (traced.join().unwrap(), listener)
        });
        assert_script(mode, &result, &[unix_path(&socket).unwrap()], &[]);
        assert!(unix_accepted_nothing(&listener).unwrap(), "{mode}");
    }
}

/// A path that the helper bound and then removed, with nothing in its place,
/// is refused softly under `SocketAccess::Deny`, in every network mode, like
/// a path that does not exist.
#[test]
fn a_removed_own_path_is_refused_softly() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let socket = workspace.path("server.sock");
        let script = format!(
            "listen:{0};remove:{0};connect:refused:{0}",
            socket.display()
        );
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[unix_path(&socket).unwrap()], &[]);
    }
}

/// A socket that only the test bound stays refused under `SocketAccess::Deny`,
/// in every network mode, in a run in which the helper bound another socket.
#[test]
fn binding_one_socket_allows_no_other() {
    for (mode, network) in every_mode() {
        let workspace = Workspace::new().unwrap();
        let server = workspace.path("server.sock");
        let listener = UnixListener::bind(&server).unwrap();
        let own = workspace.path("own.sock");
        let script = format!(
            "listen:{};connect:refused:{}",
            own.display(),
            server.display()
        );
        let result = run_script(&workspace, &script, network, SocketAccess::Deny).unwrap();
        assert_script(mode, &result, &[unix_path(&server).unwrap()], &[]);
        assert!(unix_accepted_nothing(&listener).unwrap(), "{mode}");
    }
}

/// `bind` and `listen` on 127.0.0.1 under `Deny` are not denied.
#[test]
fn bind_and_listen_are_not_denied() {
    let workspace = Workspace::new().unwrap();
    let request = helper("bind_listen", &workspace.root, "", NetworkAccess::Deny).unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    assert_eq!(connections(&result), Vec::<String>::new());
}

/// The same TCP `connect` under `AllowAll` reaches the listener and is recorded,
/// and nothing is denied.
#[test]
fn a_tcp_connect_under_allow_all_succeeds_and_is_recorded() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::AllowAll,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    assert_eq!(
        result.connections,
        [Connection::Ip(address, None)].into_iter().collect()
    );
    assert!(!accepted_nothing(&listener).unwrap());
}

/// The untraced runner ignores `Deny`: the command connects.
#[test]
fn an_untraced_run_under_deny_connects() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = LinuxTracer::new()
        .run_untraced(&request, &StdioEcho, &Cancellation::new())
        .unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    assert!(!accepted_nothing(&listener).unwrap());
}

/// Whether this test process skips a non-native call that the tracer never saw:
/// only when [`SKIP_VARIABLE`] is `1`.
fn skip_mode() -> bool {
    std::env::var_os(SKIP_VARIABLE).as_deref() == Some(OsStr::new("1"))
}

/// The checks of a `connect` through the x32 interface to a UDP receiver on
/// 127.0.0.1 under the network access that `network` gives for its address: a
/// denial with the reason `NonNativeCall` and no protocol, which kills the
/// command, unless an outer filter refused the call before the tracer saw it and
/// [`SKIP_VARIABLE`] says to skip it.
fn check_a_non_native_connect(
    test: &str,
    network: impl FnOnce(SocketAddr) -> NetworkAccess,
) -> Outcome<()> {
    let workspace = Workspace::new()?;
    let receiver = receiver()?;
    let address = receiver.local_addr()?;
    let request = helper(
        "x32_connect",
        &workspace.root,
        &address.to_string(),
        network(address),
    )?;
    let result = run(&request)?;
    if result.denial.is_none() && result.incomplete.is_none() {
        assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
        assert!(
            skip_mode(),
            "{test}: the tracer never saw the x32 `connect`; if a seccomp filter installed \
             before kizz refuses it, set {SKIP_VARIABLE}=1"
        );
        write_notice(&format!(
            "NOTICE: {test}: the tracer never saw the x32 `connect`, which a seccomp filter \
             installed before kizz's own may have refused, so {SKIP_VARIABLE}=1 skipped its \
             checks"
        ))?;
        return Ok(());
    }
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.ok_or("the run names no denial")?;
    assert_eq!(denial.system_call, "connect");
    assert_eq!(denial.program, Some(this_executable()?));
    // The loop does not read the arguments of a non-native call, so the
    // destination and the socket are unknown, and the denial says so instead of
    // making them up.
    assert_eq!(denial.destination, None);
    assert_eq!(denial.protocol, None);
    assert!(
        denial
            .to_string()
            .starts_with("connect to an unknown destination by "),
        "{denial}"
    );
    match denial.reason {
        DenialReason::NonNativeCall { detail } => {
            assert!(detail.contains("x32 interface"), "{detail}");
            assert!(
                detail.contains(&format!("system call {}", libc::SYS_connect)),
                "{detail}"
            );
        },
        other => return Err(format!("expected a non-native call, got {other:?}").into()),
    }
    Ok(())
}

/// A `connect` through the x32 interface under `Deny` is a denial with the reason
/// `NonNativeCall`, and kills the command.
#[test]
fn a_non_native_connect_is_denied() {
    check_a_non_native_connect("a_non_native_connect_is_denied", |_| NetworkAccess::Deny).unwrap();
}

/// The same x32 `connect` under an allow-list that holds its destination on any
/// protocol is denied the same way: kizz does not check a non-native call, so it
/// never lets one run.
#[test]
fn a_non_native_connect_is_denied_under_an_allow_list() {
    check_a_non_native_connect(
        "a_non_native_connect_is_denied_under_an_allow_list",
        |address| allow(AllowedProtocol::Any, address),
    )
    .unwrap();
}

/// A `connect` whose socket address the tracer cannot read under `Deny` fails
/// closed: it is denied with the reason that the destination was not read, with
/// no destination, and kills the command. Under `AllowAll` it runs, and the
/// kernel fails it.
#[test]
fn a_connect_whose_destination_cannot_be_read_is_denied() {
    let workspace = Workspace::new().unwrap();
    let request = helper(
        "unread_connect",
        &workspace.root,
        "127.0.0.1:9",
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.expect("the run names a denial");
    assert_eq!(denial.system_call, "connect");
    assert_eq!(denial.destination, None);
    assert_eq!(denial.program, Some(this_executable().unwrap()));
    assert_protocol(&denial, Protocol::Udp).unwrap();
    assert!(
        denial.to_string().starts_with(&format!(
            "connect to an unknown {}destination by ",
            protocol_word(&denial)
        )),
        "{denial}"
    );
    match denial.reason {
        DenialReason::UnreadDestination { detail } => {
            assert!(detail.contains("0x1000"), "{detail}");
        },
        other => panic!("expected an unread destination, got {other:?}"),
    }
    let request = helper(
        "unread_connect",
        &workspace.root,
        "127.0.0.1:9",
        NetworkAccess::AllowAll,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
}

/// A UDP `sendto` to a receiver on 127.0.0.1 named with the family `AF_UNSPEC`,
/// which the kernel delivers as an IPv4 destination, fails closed under `Deny`:
/// it is denied with the reason that the family is unspecified, with no
/// destination, delivers nothing and kills the command. Under `AllowAll` the
/// datagram arrives, which shows that the kernel does send it.
#[test]
fn a_sendto_with_the_unspecified_family_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "unspecified_sendto",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.expect("the run names a denial");
    assert_eq!(denial.system_call, "sendto");
    assert_eq!(denial.destination, None);
    assert_eq!(denial.reason, DenialReason::UnspecifiedFamily);
    assert_eq!(denial.program, Some(this_executable().unwrap()));
    assert_protocol(&denial, Protocol::Udp).unwrap();
    assert!(
        denial.to_string().starts_with(&format!(
            "sendto to an unknown {}destination by ",
            protocol_word(&denial)
        )),
        "{denial}"
    );
    assert!(received_nothing(&receiver));
    let request = helper(
        "unspecified_sendto",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::AllowAll,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
    let mut datagram = [0_u8; 16];
    let length = receiver.recv(&mut datagram).unwrap();
    assert_eq!(datagram.get(..length), Some(&b"kizz"[..]));
}

/// A `connect` to an address of the family `AF_UNSPEC`, which disconnects the
/// socket, is not denied under `Deny`.
#[test]
fn a_connect_with_the_unspecified_family_is_not_denied() {
    let workspace = Workspace::new().unwrap();
    let request = helper(
        "unspecified_connect",
        &workspace.root,
        "127.0.0.1:9",
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
    assert_eq!(result.denial, None);
}

/// The checks of the allowed connects on `ip` under `ANY:<ip>:<port>`: a
/// blocking TCP `connect`, a non-blocking one and a UDP `connect` all pass the
/// check of the socket's peer after the call, and the command goes on.
fn check_allowed_connects_pass_the_peer_check(
    test: &str,
    ip: IpAddr,
) -> Outcome<()> {
    let Some((listener, receiver)) = listener_and_receiver(ip) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let address = listener.local_addr()?;
    let network = allow(AllowedProtocol::Any, address);
    let target = address.to_string();
    for mode in ["tcp_connect", "tcp_connect_nonblocking"] {
        let request = helper(mode, &workspace.root, &target, network.clone())?;
        let result = run(&request)?;
        if !assert_allowed(test, &result, address)? {
            return Ok(());
        }
        assert!(!accepted_nothing(&listener)?, "{mode}");
        listener.set_nonblocking(true)?;
        while listener.accept().is_ok() {}
        listener.set_nonblocking(false)?;
    }
    let request = helper("udp_connect", &workspace.root, &target, network)?;
    let result = run(&request)?;
    if !assert_allowed(test, &result, address)? {
        return Ok(());
    }
    assert!(received_kizz(&receiver));
    Ok(())
}

/// Over IPv4, an allowed blocking TCP `connect`, a non-blocking one and a UDP
/// `connect` pass the check of the peer.
#[test]
fn allowed_connects_pass_the_peer_check() {
    check_allowed_connects_pass_the_peer_check(
        "allowed_connects_pass_the_peer_check",
        IpAddr::from([127, 0, 0, 1]),
    )
    .unwrap();
}

/// The same over IPv6.
#[test]
fn allowed_connects_pass_the_peer_check_over_ipv6() {
    check_allowed_connects_pass_the_peer_check(
        "allowed_connects_pass_the_peer_check_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// A refused TCP `connect` to an allowed address, blocking or not, is no
/// denial: the blocking one fails with `ECONNREFUSED`, and the socket of the
/// non-blocking one has no peer after its `EINPROGRESS`, which proves nothing.
#[test]
fn a_refused_connect_to_an_allowed_address_is_no_denial() {
    let workspace = Workspace::new().unwrap();
    let address = {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        listener.local_addr().unwrap()
    };
    let network = allow(AllowedProtocol::Tcp, address);
    for mode in ["tcp_connect_refused", "tcp_connect_nonblocking_refused"] {
        let request = helper(mode, &workspace.root, &address.to_string(), network.clone()).unwrap();
        let result = run(&request).unwrap();
        if skipped_uninspectable(
            "a_refused_connect_to_an_allowed_address_is_no_denial",
            &result,
        )
        .unwrap()
        {
            return;
        }
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{mode}: {result:?}"
        );
        assert_eq!(result.denial, None, "{mode}");
    }
}

/// The check of a `connect` that reaches another peer than the destination
/// that the tracer allowed: the allow-list names the unspecified address of
/// `loopback`'s family on the port of a listener on `loopback`, and the helper
/// connects to that unspecified address, which the kernel connects to the
/// loopback address instead. The `connect` succeeds, so the check after it sees
/// the loopback peer, denies it with both addresses, and kills the command.
fn check_a_connect_to_the_unspecified_address_reaches_another_peer(
    test: &str,
    loopback: IpAddr,
    unspecified: IpAddr,
) -> Outcome<()> {
    let Ok(listener) = TcpListener::bind(SocketAddr::new(loopback, 0)) else {
        write_notice(&format!(
            "NOTICE: {test}: cannot listen on {loopback}, skipped"
        ))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let peer = listener.local_addr()?;
    let destination = SocketAddr::new(unspecified, peer.port());
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &destination.to_string(),
        allow(AllowedProtocol::Tcp, destination),
    )?;
    let result = run(&request)?;
    if skipped_uninspectable(test, &result)? {
        return Ok(());
    }
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.clone().ok_or("the run names no denial")?;
    assert_eq!(denial.system_call, "connect");
    assert_eq!(denial.reason, DenialReason::PeerMismatch, "{denial:?}");
    assert_eq!(denial.destination, Some(destination));
    assert_eq!(denial.peer, Some(peer));
    assert_eq!(denial.protocol, Some(Protocol::Tcp));
    assert_eq!(denial.program, Some(this_executable()?));
    let shown = denial.to_string();
    assert!(
        shown.starts_with(&format!(
            "connect to TCP {destination} (reached {peer}) by "
        )),
        "{shown}"
    );
    assert!(
        shown.ends_with("peer not the allowed destination"),
        "{shown}"
    );
    Ok(())
}

/// Over IPv4: an allowed `connect` to 0.0.0.0 reaches 127.0.0.1 and is denied.
#[test]
fn a_connect_to_the_unspecified_address_reaches_another_peer() {
    check_a_connect_to_the_unspecified_address_reaches_another_peer(
        "a_connect_to_the_unspecified_address_reaches_another_peer",
        IpAddr::from([127, 0, 0, 1]),
        IpAddr::from([0, 0, 0, 0]),
    )
    .unwrap();
}

/// Over IPv6: an allowed `connect` to `::` reaches `::1` and is denied.
#[test]
fn a_connect_to_the_unspecified_address_reaches_another_peer_over_ipv6() {
    check_a_connect_to_the_unspecified_address_reaches_another_peer(
        "a_connect_to_the_unspecified_address_reaches_another_peer_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
        IpAddr::from(Ipv6Addr::UNSPECIFIED),
    )
    .unwrap();
}

/// How many runs of the racing helper the test of a raced peer makes before it
/// gives up with a notice.
const RACE_RUNS: usize = 20;

/// A `connect` whose socket reaches another peer than the destination that the
/// tracer allowed, because another thread rewrote the port between the tracer's
/// read at the entry and the kernel's, is denied with both addresses, and kills
/// the command. A run in which the tracer read the other port at the entry ends
/// in an ordinary denial of that port, and one in which no `connect` raced ends
/// normally; both are tried again. Whether the race happens depends on the
/// machine's CPUs and load, not on the tracer, so when no run hits it, the test
/// writes a notice and passes; the deterministic tests above cover the denial.
#[test]
fn a_connect_that_reaches_another_peer_is_denied() {
    let test = "a_connect_that_reaches_another_peer_is_denied";
    let workspace = Workspace::new().unwrap();
    let allowed = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let other = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let allowed_address = allowed.local_addr().unwrap();
    let other_address = other.local_addr().unwrap();
    for listener in [&allowed, &other] {
        listener.set_nonblocking(true).unwrap();
    }
    let mut request = helper(
        "racing_connect",
        &workspace.root,
        &allowed_address.to_string(),
        allow(AllowedProtocol::Tcp, allowed_address),
    )
    .unwrap();
    request.env.insert(
        OsString::from(SECOND_TARGET_VARIABLE),
        OsString::from(other_address.to_string()),
    );
    for _ in 0..RACE_RUNS {
        let result = run(&request).unwrap();
        for listener in [&allowed, &other] {
            while listener.accept().is_ok() {}
        }
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        let Some(denial) = result.denial.clone() else {
            assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
            continue;
        };
        assert_eq!(
            result.termination,
            Termination::Signaled(libc::SIGKILL),
            "{result:?}"
        );
        assert_eq!(denial.system_call, "connect");
        if denial.reason == DenialReason::NotAllowed {
            assert_eq!(denial.destination, Some(other_address));
            assert_eq!(denial.peer, None);
            continue;
        }
        assert_eq!(denial.reason, DenialReason::PeerMismatch, "{denial:?}");
        assert_eq!(denial.destination, Some(allowed_address));
        assert_eq!(denial.peer, Some(other_address));
        assert_eq!(denial.protocol, Some(Protocol::Tcp));
        assert_eq!(denial.program, Some(this_executable().unwrap()));
        assert!(
            denial.to_string().starts_with(&format!(
                "connect to TCP {allowed_address} (reached {other_address}) by "
            )),
            "{denial}"
        );
        assert!(
            denial
                .to_string()
                .ends_with("peer not the allowed destination"),
            "{denial}"
        );
        return;
    }
    write_notice(&format!(
        "NOTICE: {test}: no run of {RACE_RUNS} hit the race, skipped"
    ))
    .unwrap();
}

/// A request for the UDP probe helper, which connects a UDP socket to
/// `destination` and sends nothing, under `network`.
fn probe(
    cwd: &Path,
    destination: SocketAddr,
    network: NetworkAccess,
) -> Outcome<RunRequest> {
    helper("udp_probe", cwd, &destination.to_string(), network)
}

/// Checks glibc's `getaddrinfo` probe under `TCP:<ip>:<port>`, with `unnamed`
/// an address of the same family not in the allow-list: a UDP `connect`
/// (which cannot send) to `<ip>:<port>`, `<ip>:0`, or `<unnamed>:0` is
/// allowed; a UDP `sendto` to `<ip>:<port>` is denied; a UDP `connect` to
/// another non-zero port of `ip` or to `<unnamed>:<port>` is denied; and a
/// TCP `connect` to `<ip>:0` is denied.
fn check_the_probe_under_a_tcp_rule(
    test: &str,
    ip: IpAddr,
    unnamed: IpAddr,
) -> Outcome<()> {
    let Some((listener, receiver)) = listener_and_receiver(ip) else {
        write_notice(&format!("NOTICE: {test}: cannot listen on {ip}, skipped"))?;
        return Ok(());
    };
    let workspace = Workspace::new()?;
    let address = listener.local_addr()?;
    let network = allow(AllowedProtocol::Tcp, address);
    for destination in [address, SocketAddr::new(ip, 0), SocketAddr::new(unnamed, 0)] {
        let result = run(&probe(&workspace.root, destination, network.clone())?)?;
        if !assert_allowed(test, &result, destination)? {
            return Ok(());
        }
    }

    let request = helper(
        "udp_sendto",
        &workspace.root,
        &address.to_string(),
        network.clone(),
    )?;
    let result = run(&request)?;
    assert_denied(&result, "sendto", Protocol::Udp, address)?;
    assert!(received_nothing(&receiver));

    let other = UdpSocket::bind(SocketAddr::new(ip, 0))?;
    let other_address = other.local_addr()?;
    for destination in [other_address, SocketAddr::new(unnamed, address.port())] {
        let result = run(&probe(&workspace.root, destination, network.clone())?)?;
        assert_denied(&result, "connect", Protocol::Udp, destination)?;
    }

    let port_zero = SocketAddr::new(ip, 0);
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &port_zero.to_string(),
        network,
    )?;
    let result = run(&request)?;
    assert_denied(&result, "connect", Protocol::Tcp, port_zero)?;
    Ok(())
}

/// With `TCP:127.0.0.1:<port>`: the UDP probe to the port and to port 0 is
/// allowed; a UDP send to the port, the probe to another port and the probe to
/// 127.0.0.2 are denied, and so is a TCP `connect` to port 0.
#[test]
fn a_tcp_rule_allows_the_getaddrinfo_probe_over_ipv4() {
    check_the_probe_under_a_tcp_rule(
        "a_tcp_rule_allows_the_getaddrinfo_probe_over_ipv4",
        IpAddr::from([127, 0, 0, 1]),
        IpAddr::from([127, 0, 0, 2]),
    )
    .unwrap();
}

/// With `TCP:[::1]:<port>`, the same over IPv6, with `::2` as the address that
/// no rule names.
#[test]
fn a_tcp_rule_allows_the_getaddrinfo_probe_over_ipv6() {
    check_the_probe_under_a_tcp_rule(
        "a_tcp_rule_allows_the_getaddrinfo_probe_over_ipv6",
        IpAddr::from(Ipv6Addr::LOCALHOST),
        IpAddr::from(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 2)),
    )
    .unwrap();
}

/// With `TCP:127.0.0.1:<p>` and `UDP:127.0.0.1:<q>`, the UDP probe to either
/// port is allowed, since the port of any rule for the address counts.
#[test]
fn the_probe_may_use_the_port_of_any_rule_for_the_address() {
    let test = "the_probe_may_use_the_port_of_any_rule_for_the_address";
    let workspace = Workspace::new().unwrap();
    let tcp = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let udp = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let tcp_address = tcp.local_addr().unwrap();
    let udp_address = udp.local_addr().unwrap();
    let network = NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new([
        AllowEntry::host(tcp_address.ip(), tcp_address.port(), AllowedProtocol::Tcp),
        AllowEntry::host(udp_address.ip(), udp_address.port(), AllowedProtocol::Udp),
    ]))));
    for destination in [tcp_address, udp_address] {
        let request = probe(&workspace.root, destination, network.clone()).unwrap();
        let result = run(&request).unwrap();
        if !assert_allowed(test, &result, destination).unwrap() {
            return;
        }
    }
}

/// With `TCP:127.0.0.1:<p>` and a UDP receiver on that port, a UDP socket that
/// the probe rule alone let connect, to `<p>` or to port 0, can send nothing
/// afterwards: its `send`, `write`, `sendmsg` and `sendmmsg` without an address
/// fail with `EPIPE` (which the helper checks), the run ends normally, and the
/// receiver gets nothing.
#[test]
fn a_probe_socket_cannot_send() {
    let test = "a_probe_socket_cannot_send";
    let ip = IpAddr::from([127, 0, 0, 1]);
    let (listener, receiver) = listener_and_receiver(ip).unwrap();
    let workspace = Workspace::new().unwrap();
    let address = listener.local_addr().unwrap();
    let network = allow(AllowedProtocol::Tcp, address);
    for destination in [address, SocketAddr::new(ip, 0)] {
        let request = helper(
            "udp_probe_send",
            &workspace.root,
            &destination.to_string(),
            network.clone(),
        )
        .unwrap();
        let result = run(&request).unwrap();
        if !assert_allowed(test, &result, destination).unwrap() {
            return;
        }
        assert!(received_nothing(&receiver), "{destination}");
    }
}

/// With `UDP:127.0.0.1:<q>`, which matches exactly, a UDP socket connected to
/// `<q>` still sends: the datagram reaches the receiver.
#[test]
fn an_exact_udp_rule_lets_a_connected_socket_send() {
    let test = "an_exact_udp_rule_lets_a_connected_socket_send";
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let network = allow(AllowedProtocol::Udp, address);
    let request = helper(
        "udp_connect",
        &workspace.root,
        &address.to_string(),
        network,
    )
    .unwrap();
    let result = run(&request).unwrap();
    if !assert_allowed(test, &result, address).unwrap() {
        return;
    }
    assert!(received_kizz(&receiver));
}

/// A program that calls the real `getaddrinfo` of the C library for a name
/// that the test's own hosts data give the addresses 127.0.0.1 and 127.0.0.2,
/// once with the listener's port as its service and once without a service,
/// and then connects over TCP to the listener on 127.0.0.1, runs to its end
/// under `TCP:` rules for both addresses and the port. The UDP probe with which
/// glibc sorts the two addresses goes to the port of the service, and to port 0
/// without a service. (glibc makes no probe for a numeric address, which has
/// only one address to sort.) Each connection carries the protocol of its
/// socket, so the UDP probe and the TCP connect to the same address and port are
/// two connections.
#[test]
fn getaddrinfo_runs_under_tcp_rules() {
    let test = "getaddrinfo_runs_under_tcp_rules";
    let workspace = Workspace::new().unwrap();
    fs::write(
        workspace.path("hosts"),
        format!("127.0.0.1 {PROBED_NAME}\n127.0.0.2 {PROBED_NAME}\n"),
    )
    .unwrap();
    fs::write(workspace.path("nsswitch.conf"), "hosts: files\n").unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let second = SocketAddr::from(([127, 0, 0, 2], address.port()));
    let network = NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new(
        [address, second].map(|destination| {
            AllowEntry::host(destination.ip(), destination.port(), AllowedProtocol::Tcp)
        }),
    ))));
    let port = address.port().to_string();
    for service in [Some(port.as_str()), None] {
        let mut request = helper(
            "getaddrinfo",
            &workspace.root,
            &address.to_string(),
            network.clone(),
        )
        .unwrap();
        if let Some(service) = service {
            request
                .env
                .insert(OsString::from(SERVICE_VARIABLE), OsString::from(service));
        }
        let result = run(&request).unwrap();
        let stdout = match &result.output {
            CapturedOutput::Split { stdout, .. } => String::from_utf8_lossy(stdout).into_owned(),
            CapturedOutput::Merged { output } => String::from_utf8_lossy(output).into_owned(),
        };
        if let Some(line) = stdout.lines().find(|line| line.starts_with(NO_NAMESPACE)) {
            write_notice(&format!("NOTICE: {test}: {line}, skipped")).unwrap();
            return;
        }
        if !assert_allowed(test, &result, address).unwrap() {
            return;
        }
        let expected = match service {
            Some(_) => {
                vec![
                    format!("TCP {address}"),
                    format!("UDP {address}"),
                    format!("UDP {second}"),
                ]
            },
            None => {
                vec![
                    "UDP 127.0.0.1:0".to_owned(),
                    format!("TCP {address}"),
                    "UDP 127.0.0.2:0".to_owned(),
                ]
            },
        };
        let made: Vec<String> = result
            .connections
            .iter()
            .map(|connection| {
                match connection {
                    Connection::Ip(destination, Some(protocol)) => {
                        format!("{protocol} {destination}")
                    },
                    other => format!("unknown protocol {other}"),
                }
            })
            .collect();
        assert_eq!(made, expected, "service {service:?}");
        assert!(!accepted_nothing(&listener).unwrap());
        listener.set_nonblocking(false).unwrap();
    }
}

/// Where a DNS helper keeps the socket address that it connects to.
#[derive(Debug, Clone, Copy)]
enum Memory {
    /// On its stack.
    Stack,
    /// In a private page that it maps read-only.
    ReadOnly,
}

/// How long a DNS helper and the test's endpoint wait for each other.
const EXCHANGE: Duration = Duration::from_secs(20);

/// A private page that holds a copy of some bytes and that the process maps
/// read-only, unmapped when dropped.
struct ReadOnlyPage {
    /// The first byte of the page.
    pointer: *mut libc::c_void,
}

/// The size of a [`ReadOnlyPage`], which holds every socket address.
const PAGE: usize = 4096;

impl ReadOnlyPage {
    /// A page that holds `bytes` from its start, at most [`PAGE`] of them.
    fn holding(bytes: &[u8]) -> Outcome<Self> {
        if bytes.len() > PAGE {
            return Err("too many bytes for one page".into());
        }
        // SAFETY: an anonymous private mapping touches no existing memory.
        let pointer = unsafe {
            libc::mmap(
                ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }
        let page = Self { pointer };
        // SAFETY: the page is writable and holds `PAGE` bytes, at least
        // `bytes.len()`.
        unsafe { ptr::copy(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len()) };
        // SAFETY: the page is a mapping of this process of `PAGE` bytes.
        if unsafe { libc::mprotect(pointer, PAGE, libc::PROT_READ) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(page)
    }
}

impl Drop for ReadOnlyPage {
    fn drop(&mut self) {
        // SAFETY: the page is a mapping of this process of `PAGE` bytes, which
        // nothing uses any more.
        unsafe { libc::munmap(self.pointer, PAGE) };
    }
}

/// The `length` bytes at `address`, each read anew from memory, so that a
/// change that the tracer made shows.
///
/// # Safety
///
/// `address` must point to `length` readable bytes.
unsafe fn bytes_at(
    address: *const u8,
    length: usize,
) -> Vec<u8> {
    (0..length)
        // SAFETY: the caller promises `length` readable bytes at `address`.
        .map(|index| unsafe { ptr::read_volatile(address.add(index)) })
        .collect()
}

/// Connect a socket of `kind`, `SOCK_STREAM` or `SOCK_DGRAM`, to the target,
/// with its socket address kept in `memory`, from a non-blocking socket when
/// `nonblocking` is set, whose `connect` may return `EINPROGRESS`, and wait for
/// the connection then. After the call the socket address must hold its
/// original bytes. Then send `kizz` on the socket and wait for `ok` back.
fn helper_dns_connect(
    kind: libc::c_int,
    memory: Memory,
    nonblocking: bool,
) -> Outcome<()> {
    let (mut name, length) = sockaddr_of(target()?)?;
    let size = usize::try_from(length)?;
    let on_stack = (&raw mut name).cast::<u8>().cast_const();
    // SAFETY: `name` holds `size` bytes, at most the size of a
    // `sockaddr_storage`.
    let original = unsafe { bytes_at(on_stack, size) };
    let page = match memory {
        Memory::Stack => None,
        Memory::ReadOnly => Some(ReadOnlyPage::holding(&original)?),
    };
    let address = page
        .as_ref()
        .map_or(on_stack, |page| page.pointer.cast::<u8>().cast_const());
    let flags = if nonblocking { libc::SOCK_NONBLOCK } else { 0 };
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(libc::c_int::from(name.ss_family), kind | flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let socket = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    // SAFETY: `address` points to a valid socket address of `length` bytes.
    let returned = unsafe { libc::connect(socket.as_raw_fd(), address.cast(), length) };
    if returned != 0 {
        let error = io::Error::last_os_error();
        if !(nonblocking && error.raw_os_error() == Some(libc::EINPROGRESS)) {
            return Err(error.into());
        }
    }
    // SAFETY: `address` still points to `size` readable bytes.
    if unsafe { bytes_at(address, size) } != original {
        return Err("the socket address does not hold its original bytes".into());
    }
    if nonblocking {
        await_connection(&socket)?;
    }
    if kind == libc::SOCK_STREAM {
        let mut stream = TcpStream::from(socket);
        stream.set_read_timeout(Some(EXCHANGE))?;
        stream.write_all(b"kizz")?;
        let mut answer = [0_u8; 2];
        stream.read_exact(&mut answer)?;
        if &answer != b"ok" {
            return Err("the endpoint did not answer `ok`".into());
        }
    } else {
        let datagrams = UdpSocket::from(socket);
        datagrams.set_read_timeout(Some(EXCHANGE))?;
        datagrams.send(b"kizz")?;
        let mut answer = [0_u8; 8];
        let received = datagrams.recv(&mut answer)?;
        if answer.get(..received) != Some(&b"ok"[..]) {
            return Err("the endpoint did not answer `ok`".into());
        }
    }
    Ok(())
}

/// Wait until the non-blocking `socket` is connected, with no pending error,
/// and make it blocking.
fn await_connection(socket: &OwnedFd) -> Outcome<()> {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `poll` is one valid `pollfd`.
    if unsafe { libc::poll(&raw mut poll, 1, 10_000) } != 1 {
        return Err("the socket did not become writable".into());
    }
    let mut error: libc::c_int = 0;
    let mut size = libc::socklen_t::try_from(mem::size_of::<libc::c_int>())?;
    // SAFETY: `error` is writable memory of `size` bytes, and `size` is
    // writable too.
    let returned = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut error).cast(),
            &raw mut size,
        )
    };
    if returned != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if error != 0 {
        return Err(format!("the connection ended with error {error}").into());
    }
    // SAFETY: `fcntl` with `F_SETFL` takes plain integers.
    if unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFL, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Connect a TCP socket of the target's family to the target, which must be
/// refused with `ECONNREFUSED`; the helper then goes on and ends normally.
fn helper_dns_refused() -> Outcome<()> {
    let target = target()?;
    let (name, length) = sockaddr_of(target)?;
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(libc::c_int::from(name.ss_family), libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let socket = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    // SAFETY: `name` is a valid socket address of `length` bytes.
    let returned = unsafe { libc::connect(socket.as_raw_fd(), (&raw const name).cast(), length) };
    let error = io::Error::last_os_error();
    if returned == 0 || error.raw_os_error() != Some(libc::ECONNREFUSED) {
        return Err(format!("the connect to {target} was not refused: {error}").into());
    }
    println!("went on after the refusal");
    Ok(())
}

/// The DNS redirect of the tests: a call of TCP or UDP to port 53 of any IPv4
/// server goes to the test's own TCP listener or UDP socket on 127.0.0.1, and
/// an IPv6 server has no endpoint, as when `::1` is not available.
#[derive(Debug)]
struct TestRedirect {
    /// The endpoint of TCP.
    tcp: SocketAddr,
    /// The endpoint of UDP.
    udp: SocketAddr,
}

impl DnsRedirect for TestRedirect {
    fn endpoint(
        &self,
        protocol: Protocol,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        if !server.is_ipv4() {
            return None;
        }
        match protocol {
            Protocol::Tcp => Some(self.tcp),
            Protocol::Udp => Some(self.udp),
            Protocol::Other(_) => None,
        }
    }
}

/// The server of a documentation address, which no test may reach, on port 53.
const DNS_SERVER: &str = "192.0.2.1:53";

/// The network accesses under which a DNS call is redirected, each with its
/// name: `network=False`, an empty list, and `network=True`.
fn every_mode() -> [(&'static str, NetworkAccess); 3] {
    [
        ("False", NetworkAccess::Deny),
        (
            "an empty list",
            NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new(Vec::new())))),
        ),
        ("True", NetworkAccess::AllowAll),
    ]
}

/// Whether this process can copy a descriptor of its own with `pidfd_getfd`,
/// as the tracer copies a socket to learn its protocol; a seccomp filter
/// installed before kizz's own may refuse it.
fn descriptors_copyable() -> bool {
    // SAFETY: `pidfd_open` takes plain integers and touches no memory.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
    let Ok(pidfd) = libc::c_int::try_from(pidfd) else {
        return false;
    };
    if pidfd < 0 {
        return false;
    }
    // SAFETY: `pidfd` is a new descriptor that nothing else owns.
    let pidfd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(pidfd) };
    // SAFETY: `pidfd_getfd` takes plain integers and touches no memory.
    let copy = unsafe {
        libc::syscall(
            libc::SYS_pidfd_getfd,
            pidfd.as_raw_fd(),
            pidfd.as_raw_fd(),
            0,
        )
    };
    let Ok(copy) = libc::c_int::try_from(copy) else {
        return false;
    };
    if copy < 0 {
        return false;
    }
    // SAFETY: `copy` is a new descriptor that nothing else owns.
    drop(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(copy) });
    true
}

/// Serve one exchange on the TCP endpoint `listener`: accept one connection
/// within [`EXCHANGE`], read four bytes from it, answer `ok`, and return them.
fn serve_tcp(listener: &TcpListener) -> Result<Vec<u8>, String> {
    let started = std::time::Instant::now();
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if started.elapsed() > EXCHANGE {
                    return Err("no connection reached the TCP endpoint".to_owned());
                }
                std::thread::sleep(Duration::from_millis(10));
            },
            Err(error) => return Err(error.to_string()),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(EXCHANGE))
        .map_err(|error| error.to_string())?;
    let mut query = [0_u8; 4];
    stream
        .read_exact(&mut query)
        .map_err(|error| error.to_string())?;
    stream.write_all(b"ok").map_err(|error| error.to_string())?;
    Ok(query.to_vec())
}

/// Serve one exchange on the UDP endpoint `socket`: receive one datagram within
/// [`EXCHANGE`], answer `ok` to its sender, and return it.
fn serve_udp(socket: &UdpSocket) -> Result<Vec<u8>, String> {
    socket
        .set_read_timeout(Some(EXCHANGE))
        .map_err(|error| error.to_string())?;
    let mut query = [0_u8; 16];
    let (received, sender) = socket
        .recv_from(&mut query)
        .map_err(|error| error.to_string())?;
    socket
        .send_to(b"ok", sender)
        .map_err(|error| error.to_string())?;
    Ok(query.get(..received).unwrap_or_default().to_vec())
}

/// Run the DNS helper `mode`, which connects or sends on a socket of `protocol` to
/// [`DNS_SERVER`], under `network`, whose name is `name`, with the
/// [`TestRedirect`] of a TCP listener and a UDP socket of this test on
/// 127.0.0.1: the call reaches the endpoint of its protocol, which exchanges
/// data with the helper, the helper finds its socket address unchanged, the run
/// ends normally with no denial and no refusal, and its connection names
/// [`DNS_SERVER`] with the protocol. Return `false` when the test is skipped
/// for a socket that the tracer cannot inspect.
fn check_a_redirected_connect(
    test: &str,
    (mode, protocol): (&str, Protocol),
    (name, network): (&str, NetworkAccess),
) -> Outcome<bool> {
    let case = format!("{mode} under {name}");
    let workspace = Workspace::new()?;
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let datagrams = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let redirect = TestRedirect {
        tcp: listener.local_addr()?,
        udp: datagrams.local_addr()?,
    };
    let server = std::thread::spawn(move || {
        match protocol {
            Protocol::Tcp => serve_tcp(&listener),
            Protocol::Udp | Protocol::Other(_) => serve_udp(&datagrams),
        }
    });
    let mut request = helper(mode, &workspace.root, DNS_SERVER, network)?;
    request.dns = Some(Arc::new(redirect));
    let result = run(&request)?;
    if skipped_uninspectable(test, &result)? {
        return Ok(false);
    }
    let errors = match &result.output {
        CapturedOutput::Split { stderr, .. } => String::from_utf8_lossy(stderr).into_owned(),
        CapturedOutput::Merged { output } => String::from_utf8_lossy(output).into_owned(),
    };
    assert_eq!(
        result.termination,
        Termination::Exited(0),
        "{case}: {errors}\n{result:?}"
    );
    assert_eq!(result.denial, None, "{case}");
    assert!(result.refusals.is_empty(), "{case}: {result:?}");
    let server_address: SocketAddr = DNS_SERVER.parse()?;
    assert_eq!(
        result.connections,
        BTreeSet::from([Connection::Ip(server_address, Some(protocol))]),
        "{case}"
    );
    let query = server
        .join()
        .map_err(|_| "the endpoint thread panicked")??;
    assert_eq!(query, b"kizz", "{case}");
    Ok(true)
}

/// Under `network=False`, under an empty list and under `network=True`, with a
/// DNS redirect whose endpoints are a TCP listener and a UDP socket of the
/// test: a TCP `connect` from a socket address on the stack, a UDP `connect`
/// from one in a read-only page, and a non-blocking TCP `connect`, which may
/// return `EINPROGRESS`, from one in a read-only page, each to `192.0.2.1:53`,
/// reach the test's endpoint and exchange data over it, pass the check of the
/// peer, and find their socket address restored after the call. Each run ends
/// normally, its connection names `192.0.2.1:53`, and nothing is denied or
/// refused; nothing leaves the machine.
#[test]
fn a_connect_to_port_53_is_redirected_in_every_mode() {
    let test = "a_connect_to_port_53_is_redirected_in_every_mode";
    for (name, network) in every_mode() {
        if matches!(network, NetworkAccess::AllowAll) && !descriptors_copyable() && skip_mode() {
            // Without the inspection, the call would run without its redirect.
            write_notice(&format!(
                "NOTICE: {test}: this process cannot copy a descriptor with `pidfd_getfd`, as \
                 when a seccomp filter installed before kizz's own refuses it, so \
                 {SKIP_VARIABLE}=1 skipped the case of {name}"
            ))
            .unwrap();
            continue;
        }
        for (mode, protocol) in [
            ("dns_tcp", Protocol::Tcp),
            ("dns_udp", Protocol::Udp),
            ("dns_tcp_nonblocking", Protocol::Tcp),
        ] {
            let checked =
                check_a_redirected_connect(test, (mode, protocol), (name, network.clone()));
            if !checked.unwrap() {
                return;
            }
        }
    }
}

/// With a DNS redirect that gives no endpoint for an IPv6 server, a TCP
/// `connect` to `[2001:db8::1]:53` fails with `ECONNREFUSED`, under
/// `network=False` and under an empty list: the helper goes on and ends
/// normally, nothing is denied, no connection is recorded, and the result
/// holds the soft refusal.
#[test]
fn a_connect_to_port_53_without_an_endpoint_is_refused_softly() {
    let test = "a_connect_to_port_53_without_an_endpoint_is_refused_softly";
    if UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))).is_err() {
        write_notice(&format!(
            "NOTICE: {test}: this process cannot open an IPv6 socket, skipped"
        ))
        .unwrap();
        return;
    }
    let workspace = Workspace::new().unwrap();
    let server: SocketAddr = "[2001:db8::1]:53".parse().unwrap();
    for (name, network) in every_mode() {
        if matches!(network, NetworkAccess::AllowAll) {
            // A socket that the tracer could not inspect would run without a
            // redirect, and its call could leave the machine.
            continue;
        }
        let mut request =
            helper("dns_refused", &workspace.root, &server.to_string(), network).unwrap();
        request.dns = Some(Arc::new(TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp: SocketAddr::from(([127, 0, 0, 1], 9)),
        }));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{name}: {result:?}"
        );
        assert_eq!(result.denial, None, "{name}");
        assert!(result.connections.is_empty(), "{name}: {result:?}");
        assert_eq!(
            result.refusals,
            BTreeSet::from([SoftRefusal {
                kind: RefusalKind::NoEndpoint,
                target: Connection::Ip(server, Some(Protocol::Tcp)),
            }]),
            "{name}"
        );
        let CapturedOutput::Split { stdout, .. } = &result.output else {
            panic!("{name}: the output is not split");
        };
        assert!(
            String::from_utf8_lossy(stdout).contains("went on after the refusal"),
            "{name}: {result:?}"
        );
    }
}

/// D2 for an IPv6 nameserver when `::1` is not available, under
/// `network=False`, under an empty list and under `network=True`, with a DNS
/// redirect that gives no IPv6 server an endpoint: a UDP `sendto` to
/// `[2001:db8::1]:53` fails with `ECONNREFUSED`, so the helper, as a resolver
/// does, moves to its next server, `192.0.2.1:53`, whose query reaches the
/// test's endpoint and is answered. The run ends normally, nothing is denied,
/// its one connection names `192.0.2.1:53`, and its one soft refusal names the
/// IPv6 server.
#[test]
fn an_ipv6_server_without_an_endpoint_moves_the_resolver_to_the_next_server() {
    let test = "an_ipv6_server_without_an_endpoint_moves_the_resolver_to_the_next_server";
    if UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))).is_err() {
        write_notice(&format!(
            "NOTICE: {test}: this process cannot open an IPv6 socket, skipped"
        ))
        .unwrap();
        return;
    }
    let workspace = Workspace::new().unwrap();
    let ipv6_server: SocketAddr = "[2001:db8::1]:53".parse().unwrap();
    let next: SocketAddr = DNS_SERVER.parse().unwrap();
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let endpoint = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let udp = endpoint.local_addr().unwrap();
        let server = std::thread::spawn(move || serve_udp(&endpoint));
        let mut request = helper(
            "dns_next_server",
            &workspace.root,
            &ipv6_server.to_string(),
            network,
        )
        .unwrap();
        request.env.insert(
            OsString::from(SECOND_TARGET_VARIABLE),
            OsString::from(DNS_SERVER),
        );
        request.dns = Some(Arc::new(TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp,
        }));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{name}: {}\n{result:?}",
            output_of(&result)
        );
        assert_eq!(result.denial, None, "{name}");
        assert_eq!(
            result.connections,
            BTreeSet::from([Connection::Ip(next, Some(Protocol::Udp))]),
            "{name}"
        );
        assert_eq!(
            result.refusals,
            BTreeSet::from([SoftRefusal {
                kind: RefusalKind::NoEndpoint,
                target: Connection::Ip(ipv6_server, Some(Protocol::Udp)),
            }]),
            "{name}"
        );
        assert!(
            output_of(&result).contains("moved to the next server"),
            "{name}: {result:?}"
        );
        let query = server.join().unwrap().unwrap();
        assert_eq!(query, b"kizz", "{name}");
    }
}

/// With a DNS redirect, a TCP `connect` to `192.0.2.1:54`, which is not port
/// 53, is denied under `network=False` as before, and reaches nothing.
#[test]
fn a_connect_to_another_port_is_denied_as_before() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let destination: SocketAddr = "192.0.2.1:54".parse().unwrap();
    let mut request = helper(
        "tcp_connect",
        &workspace.root,
        &destination.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let endpoint = listener.local_addr().unwrap();
    request.dns = Some(Arc::new(TestRedirect {
        tcp: endpoint,
        udp: endpoint,
    }));
    let result = run(&request).unwrap();
    assert_denied(&result, "connect", Protocol::Tcp, destination).unwrap();
    assert!(result.refusals.is_empty());
    assert!(accepted_nothing(&listener).unwrap());
}

/// The port of encrypted DNS, over TLS or QUIC.
const ENCRYPTED_DNS_PORT: u16 = 853;

/// A TCP listener and a UDP receiver of this test on `port` of 127.0.0.1, or
/// `None` when the test cannot bind that port.
fn loopback_on(port: u16) -> Option<(TcpListener, UdpSocket)> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(address).ok()?;
    let receiver = UdpSocket::bind(address).ok()?;
    receiver.set_read_timeout(Some(QUIET)).ok()?;
    Some((listener, receiver))
}

/// The network accesses of port 853 to `destination`, each with its name:
/// `network=False`, a list that allows `destination` over TCP and UDP, and
/// `network=True`.
fn every_mode_allowing(destination: SocketAddr) -> [(&'static str, NetworkAccess); 3] {
    [
        ("False", NetworkAccess::Deny),
        (
            "a list that allows it",
            allow(AllowedProtocol::Any, destination),
        ),
        ("True", NetworkAccess::AllowAll),
    ]
}

/// With a DNS redirect, a TCP `connect` and a UDP `sendto`, `sendmsg` and
/// `sendmmsg` to port 853, of a
/// TCP listener and a UDP receiver of the test on 127.0.0.1, or of
/// `192.0.2.1` when the test cannot bind that port, fail with `ECONNREFUSED`
/// under `network=False`, under a list that allows that address and port, and
/// under `network=True`: the helper goes on and ends normally, the receiver gets
/// nothing from the helper, nothing is denied, no connection is recorded, and
/// the result holds the soft refusal of encrypted DNS.
///
/// Port 853 of the loopback is shared by every process of the host, so the
/// checks count only what the helper sent. Each UDP helper run sends a payload
/// unique to it, and the receiver fails only on that payload. A TCP `connect`
/// that reached the listener would succeed, and the helper exits non-zero when
/// its `connect` is not refused with `ECONNREFUSED`; the listener, which cannot
/// tell the helper's connection from those of other processes, is not checked.
#[test]
fn a_call_to_port_853_is_refused_softly_in_every_mode() {
    let test = "a_call_to_port_853_is_refused_softly_in_every_mode";
    if !descriptors_copyable() && skip_mode() {
        // Without the inspection, the call is checked as any other, and under
        // `network=True` it would run.
        write_notice(&format!(
            "NOTICE: {test}: this process cannot copy a descriptor with `pidfd_getfd`, as when \
             a seccomp filter installed before kizz's own refuses it, so {SKIP_VARIABLE}=1 \
             skipped the test"
        ))
        .unwrap();
        return;
    }
    let local = loopback_on(ENCRYPTED_DNS_PORT);
    let destination = if local.is_some() {
        SocketAddr::from(([127, 0, 0, 1], ENCRYPTED_DNS_PORT))
    } else {
        SocketAddr::from(([192, 0, 2, 1], ENCRYPTED_DNS_PORT))
    };
    let workspace = Workspace::new().unwrap();
    for (name, network) in every_mode_allowing(destination) {
        for (mode, protocol) in [
            ("tcp_connect_refused", Protocol::Tcp),
            ("udp_sendto_refused", Protocol::Udp),
            ("udp_sendmsg_refused", Protocol::Udp),
            ("udp_sendmmsg_refused", Protocol::Udp),
        ] {
            let case = format!("{mode} under {name}");
            let payload = format!("kizz-{}-{mode}-{name}", std::process::id());
            let mut request = helper(
                mode,
                &workspace.root,
                &destination.to_string(),
                network.clone(),
            )
            .unwrap();
            request
                .env
                .insert(OsString::from(PAYLOAD_VARIABLE), OsString::from(&payload));
            request.dns = Some(Arc::new(TestRedirect {
                tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
                udp: SocketAddr::from(([127, 0, 0, 1], 9)),
            }));
            let result = run(&request).unwrap();
            assert_eq!(
                result.termination,
                Termination::Exited(0),
                "{case}: {result:?}"
            );
            assert_eq!(result.denial, None, "{case}");
            assert!(result.connections.is_empty(), "{case}: {result:?}");
            assert_eq!(
                result.refusals,
                BTreeSet::from([SoftRefusal {
                    kind: RefusalKind::EncryptedDns,
                    target: Connection::Ip(destination, Some(protocol)),
                }]),
                "{case}"
            );
            if let Some((_listener, receiver)) = &local {
                assert_eq!(
                    received_nothing_carrying(receiver, payload.as_bytes()),
                    Ok(()),
                    "{case}"
                );
            }
        }
    }
}

/// With a DNS redirect, a TCP `connect` to port 854 is treated as before: denied
/// under `network=False`; and, on a listener of the test on 127.0.0.1 when it
/// can bind that port, allowed and recorded under a list that allows it and
/// under `network=True`, with no soft refusal. When it cannot, the `connect` to
/// `192.0.2.1:854` is denied under an empty list too.
///
/// Port 854 of the loopback is shared by every process of the host, so the
/// listener is not checked for connections, which it cannot attribute to the
/// helper: the recorded denial shows that the denied `connect` did not run.
#[test]
fn a_connect_to_port_854_is_treated_as_before() {
    let test = "a_connect_to_port_854_is_treated_as_before";
    let local = loopback_on(ENCRYPTED_DNS_PORT + 1);
    let workspace = Workspace::new().unwrap();
    let redirect = || -> Arc<dyn DnsRedirect> {
        Arc::new(TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp: SocketAddr::from(([127, 0, 0, 1], 9)),
        })
    };
    let Some((listener, _receiver)) = local else {
        let destination = SocketAddr::from(([192, 0, 2, 1], ENCRYPTED_DNS_PORT + 1));
        for network in [
            NetworkAccess::Deny,
            NetworkAccess::Allow(Arc::new(LiveAllowList::new(AllowList::new(Vec::new())))),
        ] {
            let mut request = helper(
                "tcp_connect",
                &workspace.root,
                &destination.to_string(),
                network,
            )
            .unwrap();
            request.dns = Some(redirect());
            let result = run(&request).unwrap();
            if skipped_uninspectable(test, &result).unwrap() {
                return;
            }
            assert_denied(&result, "connect", Protocol::Tcp, destination).unwrap();
            assert!(result.refusals.is_empty(), "{result:?}");
        }
        return;
    };
    let destination = listener.local_addr().unwrap();
    let mut request = helper(
        "tcp_connect",
        &workspace.root,
        &destination.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    request.dns = Some(redirect());
    let result = run(&request).unwrap();
    assert_denied(&result, "connect", Protocol::Tcp, destination).unwrap();
    assert!(result.refusals.is_empty(), "{result:?}");
    for network in [
        allow(AllowedProtocol::Tcp, destination),
        NetworkAccess::AllowAll,
    ] {
        let all = matches!(network, NetworkAccess::AllowAll);
        let mut request = helper(
            "tcp_connect",
            &workspace.root,
            &destination.to_string(),
            network,
        )
        .unwrap();
        request.dns = Some(redirect());
        let result = run(&request).unwrap();
        if all {
            assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
            assert_eq!(result.denial, None);
            assert!(
                result.connections.iter().any(|connection| {
                    matches!(connection, Connection::Ip(address, _) if *address == destination)
                }),
                "{result:?}"
            );
        } else if !assert_allowed(test, &result, destination).unwrap() {
            return;
        }
        assert!(result.refusals.is_empty(), "{result:?}");
        listener.accept().unwrap();
    }
}

/// The call with which a DNS helper sends a datagram.
#[derive(Debug, Clone, Copy)]
enum SendCall {
    /// `sendto`, with the socket address as its argument.
    To,
    /// `sendmsg`, with the socket address as the `msg_name` of its header.
    Msg,
    /// `sendmmsg` of one message, with the socket address as its `msg_name`.
    Mmsg,
}

/// Send the datagram `kizz` on `socket` with `call` to the socket address of
/// `length` bytes at `name`.
///
/// # Safety
///
/// `name` must point to `length` readable bytes, which live until the call
/// returns.
unsafe fn send_kizz(
    socket: &UdpSocket,
    call: SendCall,
    name: *const u8,
    length: libc::socklen_t,
) -> Outcome<()> {
    // SAFETY: the caller promises the address.
    unsafe { send_payload(socket, call, b"kizz", name, length) }
}

/// Send the datagram `bytes` on `socket` with `call` to the socket address of
/// `length` bytes at `name`.
///
/// # Safety
///
/// `name` must point to `length` readable bytes, which live until the call
/// returns.
unsafe fn send_payload(
    socket: &UdpSocket,
    call: SendCall,
    bytes: &[u8],
    name: *const u8,
    length: libc::socklen_t,
) -> Outcome<()> {
    let mut bytes = bytes.to_vec();
    let mut payload = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let fd = socket.as_raw_fd();
    let sent = match call {
        SendCall::To => {
            // SAFETY: `payload` holds `bytes`, and the caller promises the
            // address; both live until the call returns.
            unsafe {
                libc::sendto(
                    fd,
                    payload.iov_base.cast_const(),
                    payload.iov_len,
                    0,
                    name.cast(),
                    length,
                )
            }
        },
        SendCall::Msg => {
            let header = message(name.cast_mut(), length, &mut payload);
            // SAFETY: the header points to the caller's address and to one
            // valid buffer, which live until the call returns.
            unsafe { libc::sendmsg(fd, &raw const header, 0) }
        },
        SendCall::Mmsg => {
            let mut messages = [libc::mmsghdr {
                msg_hdr: message(name.cast_mut(), length, &mut payload),
                msg_len: 0,
            }];
            // SAFETY: the one header points to the caller's address and to one
            // valid buffer, which live until the call returns.
            let sent = unsafe { libc::sendmmsg(fd, messages.as_mut_ptr(), 1, 0) };
            isize::try_from(sent)?
        },
    };
    if sent < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Wait for the datagram `ok` on `socket`, from any sender.
fn receive_ok(socket: &UdpSocket) -> Outcome<()> {
    socket.set_read_timeout(Some(EXCHANGE))?;
    let mut answer = [0_u8; 8];
    let (received, _) = socket.recv_from(&mut answer)?;
    if answer.get(..received) != Some(&b"ok"[..]) {
        return Err("the endpoint did not answer `ok`".into());
    }
    Ok(())
}

/// Send the datagram `kizz` with `call` from an unconnected UDP socket to the
/// target, from a socket address on the stack, which must hold its original
/// bytes after the call, and wait for `ok` back.
fn helper_dns_send(call: SendCall) -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    let (mut name, length) = sockaddr_of(target)?;
    let size = usize::try_from(length)?;
    let address = (&raw mut name).cast::<u8>().cast_const();
    // SAFETY: `name` holds `size` bytes, at most the size of a
    // `sockaddr_storage`.
    let original = unsafe { bytes_at(address, size) };
    // SAFETY: `name` holds `length` bytes and lives until the call returns.
    unsafe { send_kizz(&socket, call, address, length)? };
    // SAFETY: `address` still points to `size` readable bytes.
    if unsafe { bytes_at(address, size) } != original {
        return Err("the socket address does not hold its original bytes".into());
    }
    receive_ok(&socket)
}

/// Send the datagram of [`refused_payload`] with `call` from an unconnected UDP
/// socket on the loopback address of the target's family to the target, which
/// must fail with `ECONNREFUSED`, and go on.
fn helper_udp_send_refused(call: SendCall) -> Outcome<()> {
    let target = target()?;
    let socket = UdpSocket::bind(loopback_like(target))?;
    let (name, length) = sockaddr_of(target)?;
    let payload = refused_payload();
    // SAFETY: `name` holds `length` bytes and lives until the call returns.
    let sent = unsafe {
        send_payload(
            &socket,
            call,
            &payload,
            (&raw const name).cast::<u8>(),
            length,
        )
    };
    match sent {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
                == Some(libc::ECONNREFUSED) =>
        {
            println!("went on after the refusal");
            Ok(())
        },
        Err(error) => Err(error),
        Ok(()) => Err(format!("the {call:?} to {target} was not refused").into()),
    }
}

/// What a resolver does when its first nameserver is an IPv6 server that has no
/// endpoint: send the datagram `kizz` with `sendto` from an IPv6 UDP socket to
/// the target, which must fail with `ECONNREFUSED`; then move to the next
/// server, the address that [`SECOND_TARGET_VARIABLE`] gives, from an IPv4 UDP
/// socket, and wait for `ok` back.
fn helper_dns_next_server() -> Outcome<()> {
    let first = target()?;
    let second: SocketAddr = std::env::var(SECOND_TARGET_VARIABLE)?.parse()?;
    let socket = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))?;
    match socket.send_to(b"kizz", first) {
        Err(error) if error.raw_os_error() == Some(libc::ECONNREFUSED) => {},
        Err(error) => return Err(error.into()),
        Ok(_) => return Err(format!("the send to {first} was not refused").into()),
    }
    let next = UdpSocket::bind(loopback_like(second))?;
    next.send_to(b"kizz", second)?;
    receive_ok(&next)?;
    println!("moved to the next server");
    Ok(())
}

/// Send the datagram `kizz` with `sendto` from one unconnected UDP socket to
/// the target and then to the address that [`SECOND_TARGET_VARIABLE`] gives,
/// and wait for `ok` back after each.
fn helper_dns_two_servers() -> Outcome<()> {
    let first = target()?;
    let second: SocketAddr = std::env::var(SECOND_TARGET_VARIABLE)?.parse()?;
    let socket = UdpSocket::bind(loopback_like(first))?;
    for server in [first, second] {
        let (mut name, length) = sockaddr_of(server)?;
        let address = (&raw mut name).cast::<u8>().cast_const();
        // SAFETY: `name` holds `length` bytes and lives until the call returns.
        unsafe { send_kizz(&socket, SendCall::To, address, length)? };
        receive_ok(&socket)?;
    }
    Ok(())
}

/// How many datagrams each thread of [`helper_dns_shared`] sends.
const SHARED_ROUNDS: usize = 20;

/// A socket address that the threads of [`helper_dns_shared`] share.
#[derive(Debug, Clone, Copy)]
struct SharedName(*const u8);

// SAFETY: the bytes outlive the threads, which only read them.
unsafe impl Send for SharedName {}

impl SharedName {
    /// The address of the bytes.
    const fn get(self) -> *const u8 {
        self.0
    }
}

/// Send the datagram `kizz` with `sendto` to the target from two threads at
/// once, each from its own unconnected UDP socket but from one shared socket
/// address, [`SHARED_ROUNDS`] times each, waiting for `ok` back after each;
/// the socket address must hold its original bytes once both threads are done.
fn helper_dns_shared() -> Outcome<()> {
    let target = target()?;
    let (name, length) = sockaddr_of(target)?;
    let size = usize::try_from(length)?;
    let name = Box::new(name);
    let shared = SharedName((&raw const *name).cast::<u8>());
    // SAFETY: `name` holds `size` bytes.
    let original = unsafe { bytes_at(shared.get(), size) };
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Outcome<()> {
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let start = &start;
                scope.spawn(move || -> Result<(), String> {
                    let socket = UdpSocket::bind(loopback_like(target))
                        .map_err(|error| error.to_string())?;
                    start.wait();
                    for _ in 0..SHARED_ROUNDS {
                        // SAFETY: `name` holds `length` bytes and outlives the
                        // threads of this scope.
                        unsafe { send_kizz(&socket, SendCall::To, shared.get(), length) }
                            .map_err(|error| error.to_string())?;
                        receive_ok(&socket).map_err(|error| error.to_string())?;
                    }
                    Ok(())
                })
            })
            .collect();
        for thread in threads {
            thread.join().map_err(|_| "a thread panicked")??;
        }
        Ok(())
    })?;
    // SAFETY: `name` still holds `size` bytes.
    if unsafe { bytes_at(shared.get(), size) } != original {
        return Err("the shared socket address does not hold its original bytes".into());
    }
    drop(name);
    Ok(())
}

/// Send the datagram `kizz` twice with one `sendmmsg` from an unconnected UDP
/// socket of the target's family, to the socket addresses `names`, each its
/// pointer and length, which the call must refuse with `ECONNREFUSED`.
///
/// # Safety
///
/// Each name must point to its length of readable bytes, which live until the
/// call returns.
unsafe fn sendmmsg_refused(names: [(*mut u8, libc::socklen_t); 2]) -> Outcome<()> {
    let socket = UdpSocket::bind(loopback_like(target()?))?;
    let mut first = *b"kizz";
    let mut second = *b"kizz";
    let mut payloads = [&mut first, &mut second].map(|bytes| {
        libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        }
    });
    let [first_payload, second_payload] = &mut payloads;
    let [(first_name, first_length), (second_name, second_length)] = names;
    let mut messages = [
        libc::mmsghdr {
            msg_hdr: message(first_name, first_length, first_payload),
            msg_len: 0,
        },
        libc::mmsghdr {
            msg_hdr: message(second_name, second_length, second_payload),
            msg_len: 0,
        },
    ];
    // SAFETY: both headers point to the caller's addresses and to valid
    // buffers, which live until the call returns.
    let sent = unsafe {
        libc::sendmmsg(
            socket.as_raw_fd(),
            messages.as_mut_ptr(),
            u32::try_from(messages.len())?,
            0,
        )
    };
    let error = io::Error::last_os_error();
    if sent >= 0 || error.raw_os_error() != Some(libc::ECONNREFUSED) {
        return Err(format!("the sendmmsg was not refused: {sent}, {error}").into());
    }
    Ok(())
}

/// The size of the buffer of [`helper_dns_overlap`], the most bytes of a
/// `msg_name` that the kernel reads.
const OVERLAP_SIZE: usize = 128;

/// Where the second socket address of [`helper_dns_overlap`] starts in its
/// buffer.
const OVERLAP_OFFSET: usize = 32;

/// Send the datagram `kizz` twice with one `sendmmsg`, whose two socket
/// addresses overlap in one buffer of [`OVERLAP_SIZE`] bytes: the first message
/// goes to the address that [`SECOND_TARGET_VARIABLE`] gives, as a
/// `sockaddr_in` of 16 bytes at [`OVERLAP_OFFSET`], and the second to the
/// target, as a name of the whole buffer, whose first bytes are its
/// `sockaddr_in`. The call must be refused with `ECONNREFUSED`, the buffer must
/// hold its original bytes after it, and the helper then goes on.
fn helper_dns_overlap() -> Outcome<()> {
    let first = sockaddr_in(target()?)?;
    let second = sockaddr_in(std::env::var(SECOND_TARGET_VARIABLE)?.parse()?)?;
    let mut buffer = [0_u64; OVERLAP_SIZE / 8];
    let base = (&raw mut buffer).cast::<u8>();
    // SAFETY: the buffer holds `OVERLAP_SIZE` bytes, aligned for a
    // `sockaddr_in`, which fits at both offsets.
    let inner = unsafe {
        ptr::write(base.cast::<libc::sockaddr_in>(), first);
        let inner = base.add(OVERLAP_OFFSET);
        ptr::write(inner.cast::<libc::sockaddr_in>(), second);
        inner
    };
    // SAFETY: the buffer holds `OVERLAP_SIZE` bytes.
    let original = unsafe { bytes_at(base.cast_const(), OVERLAP_SIZE) };
    // SAFETY: both names lie inside the buffer, which lives until the call
    // returns.
    unsafe {
        sendmmsg_refused([
            (inner, sockaddr_in_length()?),
            (base, libc::socklen_t::try_from(OVERLAP_SIZE)?),
        ])?;
    }
    // SAFETY: the buffer still holds `OVERLAP_SIZE` bytes.
    if unsafe { bytes_at(base.cast_const(), OVERLAP_SIZE) } != original {
        return Err("the buffer of the socket addresses does not hold its original bytes".into());
    }
    println!("went on after the refusal");
    Ok(())
}

/// Send the datagram `kizz` twice with one `sendmmsg`, to the target and then
/// to the address that [`SECOND_TARGET_VARIABLE`] gives, each from its own
/// socket address on the stack. The call must be refused with `ECONNREFUSED`,
/// both socket addresses must hold their original bytes after it, and the
/// helper then goes on.
fn helper_dns_partial() -> Outcome<()> {
    let (mut first, first_length) = sockaddr_of(target()?)?;
    let (mut second, second_length) = sockaddr_of(std::env::var(SECOND_TARGET_VARIABLE)?.parse()?)?;
    let first_address = (&raw mut first).cast::<u8>();
    let second_address = (&raw mut second).cast::<u8>();
    let sizes = [
        usize::try_from(first_length)?,
        usize::try_from(second_length)?,
    ];
    // SAFETY: each name holds its size of bytes, at most the size of a
    // `sockaddr_storage`.
    let original = unsafe {
        [
            bytes_at(first_address.cast_const(), sizes[0]),
            bytes_at(second_address.cast_const(), sizes[1]),
        ]
    };
    // SAFETY: both names hold their lengths of bytes and live until the call
    // returns.
    unsafe {
        sendmmsg_refused([
            (first_address, first_length),
            (second_address, second_length),
        ])?;
    }
    // SAFETY: both names still hold their sizes of bytes.
    let present = unsafe {
        [
            bytes_at(first_address.cast_const(), sizes[0]),
            bytes_at(second_address.cast_const(), sizes[1]),
        ]
    };
    if present != original {
        return Err("the socket addresses do not hold their original bytes".into());
    }
    println!("went on after the refusal");
    Ok(())
}

/// Serve `count` exchanges on the UDP endpoint `socket`: receive each datagram
/// within [`EXCHANGE`], answer `ok` to its sender, and return them.
fn serve_udp_many(
    socket: &UdpSocket,
    count: usize,
) -> Result<Vec<Vec<u8>>, String> {
    (0..count).map(|_| serve_udp(socket)).collect()
}

/// The text of the output of `result`, for the messages of failed checks.
fn output_of(result: &RunResult) -> String {
    match &result.output {
        CapturedOutput::Split { stdout, stderr } => {
            format!(
                "{}{}",
                String::from_utf8_lossy(stdout),
                String::from_utf8_lossy(stderr)
            )
        },
        CapturedOutput::Merged { output } => String::from_utf8_lossy(output).into_owned(),
    }
}

/// Check that `result` is a run of `case` that ended normally, with no denial
/// and no refusal, whose connections are exactly `servers` over UDP.
fn assert_redirected_sends(
    case: &str,
    result: &RunResult,
    servers: &[SocketAddr],
) {
    assert_eq!(
        result.termination,
        Termination::Exited(0),
        "{case}: {}\n{result:?}",
        output_of(result)
    );
    assert_eq!(result.denial, None, "{case}");
    assert!(result.refusals.is_empty(), "{case}: {result:?}");
    assert_eq!(
        result.connections,
        servers
            .iter()
            .map(|server| Connection::Ip(*server, Some(Protocol::Udp)))
            .collect::<BTreeSet<_>>(),
        "{case}"
    );
}

/// Whether `test` skips the case of `name` with `network`: with
/// `network=True`, a process that cannot copy a descriptor with
/// `pidfd_getfd` would send without its redirect, so the case is skipped with
/// a notice when [`SKIP_VARIABLE`] is `1`.
fn skips_allow_all(
    test: &str,
    name: &str,
    network: &NetworkAccess,
) -> io::Result<bool> {
    if matches!(network, NetworkAccess::AllowAll) && !descriptors_copyable() && skip_mode() {
        write_notice(&format!(
            "NOTICE: {test}: this process cannot copy a descriptor with `pidfd_getfd`, as when \
             a seccomp filter installed before kizz's own refuses it, so {SKIP_VARIABLE}=1 \
             skipped the case of {name}"
        ))?;
        return Ok(true);
    }
    Ok(false)
}

/// Under `network=False`, under an empty list and under `network=True`, with a
/// DNS redirect whose UDP endpoint is a socket of the test: a datagram sent
/// with `sendto`, with `sendmsg` and with `sendmmsg` from an unconnected UDP
/// socket to `192.0.2.1:53` reaches the test's endpoint, which answers it; the
/// socket address holds its original bytes after the call; each run ends
/// normally, its connection names `192.0.2.1:53` over UDP, and nothing is
/// denied or refused; nothing leaves the machine.
#[test]
fn a_send_to_port_53_is_redirected_in_every_mode() {
    let test = "a_send_to_port_53_is_redirected_in_every_mode";
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        for mode in ["dns_sendto", "dns_sendmsg", "dns_sendmmsg"] {
            let checked =
                check_a_redirected_connect(test, (mode, Protocol::Udp), (name, network.clone()));
            if !checked.unwrap() {
                return;
            }
        }
    }
}

/// With a DNS redirect whose UDP endpoint is a socket of the test, a
/// `sendmmsg` with one message to `192.0.2.1:53` and one to a loopback
/// receiver delivers both, to the endpoint and to the receiver, under a list
/// that allows the receiver and under `network=True`, and its connections name
/// both; the same call is denied as before, on the receiver, under
/// `network=False` and under an empty list, and delivers neither message.
#[test]
fn a_sendmmsg_to_port_53_and_another_destination_is_checked_as_before() {
    let test = "a_sendmmsg_to_port_53_and_another_destination_is_checked_as_before";
    let workspace = Workspace::new().unwrap();
    let server: SocketAddr = DNS_SERVER.parse().unwrap();
    let receiver = receiver().unwrap();
    let receiver_address = receiver.local_addr().unwrap();
    let [deny, empty, allow_all] = every_mode();
    let listed = (
        "a list of the receiver",
        allow(AllowedProtocol::Udp, receiver_address),
    );
    for ((name, network), delivers) in [
        (listed, true),
        (allow_all, true),
        (deny, false),
        (empty, false),
    ] {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let endpoint = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let redirect = TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp: endpoint.local_addr().unwrap(),
        };
        let mut request =
            helper("udp_sendmmsg_pair", &workspace.root, DNS_SERVER, network).unwrap();
        request.env.insert(
            OsString::from(SECOND_TARGET_VARIABLE),
            OsString::from(receiver_address.to_string()),
        );
        request.dns = Some(Arc::new(redirect));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        if delivers {
            assert_redirected_sends(name, &result, &[server, receiver_address]);
            endpoint.set_read_timeout(Some(EXCHANGE)).unwrap();
            assert!(received_kizz(&endpoint), "{name}: the endpoint got nothing");
            assert!(received_kizz(&receiver), "{name}: the receiver got nothing");
        } else {
            assert_denied(&result, "sendmmsg", Protocol::Udp, receiver_address).unwrap();
            assert!(result.refusals.is_empty(), "{name}: {result:?}");
            endpoint.set_read_timeout(Some(QUIET)).unwrap();
            assert!(
                received_nothing(&endpoint),
                "{name}: the endpoint got a datagram"
            );
            assert!(
                received_nothing(&receiver),
                "{name}: the receiver got a datagram"
            );
        }
    }
}

/// The DNS redirect of a test whose UDP servers each have their own endpoint:
/// a UDP call to a server of the map goes to its endpoint, and every other
/// call has none.
#[derive(Debug)]
struct ServerRedirect {
    /// The UDP endpoint of each server.
    udp: BTreeMap<SocketAddr, SocketAddr>,
}

impl DnsRedirect for ServerRedirect {
    fn endpoint(
        &self,
        protocol: Protocol,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        match protocol {
            Protocol::Udp => self.udp.get(&server).copied(),
            Protocol::Tcp | Protocol::Other(_) => None,
        }
    }
}

/// Under every mode, one unconnected UDP socket that sends with `sendto` to
/// `192.0.2.1:53` and then to `192.0.2.2:53`, with a DNS redirect that gives
/// each server an endpoint of its own, reaches the two endpoints, one datagram
/// each, and the run's connections name both servers.
#[test]
fn sends_to_two_servers_reach_two_endpoints() {
    let test = "sends_to_two_servers_reach_two_endpoints";
    let workspace = Workspace::new().unwrap();
    let first: SocketAddr = DNS_SERVER.parse().unwrap();
    let second: SocketAddr = "192.0.2.2:53".parse().unwrap();
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let endpoints = [first, second]
            .map(|_| UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap());
        let [first_endpoint, second_endpoint] = endpoints
            .each_ref()
            .map(|endpoint| endpoint.local_addr().unwrap());
        assert_ne!(first_endpoint, second_endpoint);
        let redirect = ServerRedirect {
            udp: BTreeMap::from([(first, first_endpoint), (second, second_endpoint)]),
        };
        let server = std::thread::spawn(move || {
            endpoints
                .iter()
                .map(serve_udp)
                .collect::<Result<Vec<_>, _>>()
        });
        let mut request = helper("dns_two_servers", &workspace.root, DNS_SERVER, network).unwrap();
        request.env.insert(
            OsString::from(SECOND_TARGET_VARIABLE),
            OsString::from(second.to_string()),
        );
        request.dns = Some(Arc::new(redirect));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        assert_redirected_sends(name, &result, &[first, second]);
        let queries = server.join().unwrap().unwrap();
        assert_eq!(queries, [b"kizz".to_vec(), b"kizz".to_vec()], "{name}");
    }
}

/// Under every mode, two threads that send to `192.0.2.1:53` at the same time
/// from one shared socket address, each from its own UDP socket, all reach the
/// test's endpoint, the socket address holds its original bytes afterwards,
/// and the run's connection names `192.0.2.1:53` over UDP, with nothing
/// denied or refused.
#[test]
fn two_threads_that_share_a_socket_address_share_its_patch() {
    let test = "two_threads_that_share_a_socket_address_share_its_patch";
    let workspace = Workspace::new().unwrap();
    let server: SocketAddr = DNS_SERVER.parse().unwrap();
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let endpoint = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let redirect = TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp: endpoint.local_addr().unwrap(),
        };
        let count = SHARED_ROUNDS.saturating_mul(2);
        let answered = std::thread::spawn(move || serve_udp_many(&endpoint, count));
        let mut request = helper("dns_shared", &workspace.root, DNS_SERVER, network).unwrap();
        request.dns = Some(Arc::new(redirect));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        assert_redirected_sends(name, &result, &[server]);
        let queries = answered.join().unwrap().unwrap();
        assert_eq!(queries.len(), count, "{name}");
        assert!(queries.iter().all(|query| query == b"kizz"), "{name}");
    }
}

/// Run the helper `mode`, which sends one `sendmmsg` to `192.0.2.1:53` and to
/// `192.0.2.2:53` that must be refused softly, under every mode, with a DNS
/// redirect that gives `192.0.2.1:53` an endpoint, and `192.0.2.2:53` one too
/// when `both`. Each run must end normally after the refusal, with no denial and
/// no connection, and with one soft refusal of `kind` on one of the servers,
/// on `192.0.2.2:53` unless `both`; neither endpoint receives anything.
fn check_a_refused_sendmmsg(
    test: &str,
    mode: &str,
    both: bool,
    kind: RefusalKind,
) -> Outcome<()> {
    let workspace = Workspace::new()?;
    let first: SocketAddr = DNS_SERVER.parse()?;
    let second: SocketAddr = "192.0.2.2:53".parse()?;
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network)? {
            continue;
        }
        let endpoints = [
            UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?,
            UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?,
        ];
        let [first_endpoint, second_endpoint] = &endpoints;
        let mut udp = BTreeMap::from([(first, first_endpoint.local_addr()?)]);
        if both {
            udp.insert(second, second_endpoint.local_addr()?);
        }
        let mut request = helper(mode, &workspace.root, DNS_SERVER, network)?;
        request.env.insert(
            OsString::from(SECOND_TARGET_VARIABLE),
            OsString::from(second.to_string()),
        );
        request.dns = Some(Arc::new(ServerRedirect { udp }));
        let result = run(&request)?;
        if skipped_uninspectable(test, &result)? {
            return Ok(());
        }
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{name}: {}\n{result:?}",
            output_of(&result)
        );
        assert_eq!(result.denial, None, "{name}");
        assert!(result.connections.is_empty(), "{name}: {result:?}");
        let refused: Vec<_> = result.refusals.iter().collect();
        let servers: &[SocketAddr] = if both { &[first, second] } else { &[second] };
        assert!(
            matches!(
                refused.as_slice(),
                [SoftRefusal {
                    kind: refused_kind,
                    target: Connection::Ip(server, Some(Protocol::Udp)),
                }] if *refused_kind == kind && servers.contains(server)
            ),
            "{name}: {result:?}"
        );
        assert!(
            output_of(&result).contains("went on after the refusal"),
            "{name}: {result:?}"
        );
        for endpoint in &endpoints {
            endpoint.set_read_timeout(Some(QUIET))?;
            assert!(
                received_nothing(endpoint),
                "{name}: an endpoint got a datagram"
            );
        }
    }
    Ok(())
}

/// Under every mode, one `sendmmsg` whose two socket addresses to port 53
/// overlap in one buffer, the first a `sockaddr_in` of `192.0.2.2:53` inside
/// the second, a name of 128 bytes that starts with `192.0.2.1:53`, is refused
/// softly as memory not written, since its two patches would overlap; nothing
/// reaches either endpoint or leaves for a server, and the buffer holds its
/// original bytes after the call.
#[test]
fn a_sendmmsg_whose_socket_addresses_overlap_is_refused_softly() {
    check_a_refused_sendmmsg(
        "a_sendmmsg_whose_socket_addresses_overlap_is_refused_softly",
        "dns_overlap",
        true,
        RefusalKind::MemoryNotWritten,
    )
    .unwrap();
}

/// Under every mode, one `sendmmsg` to `192.0.2.1:53`, which has an endpoint,
/// and then to `192.0.2.2:53`, which has none, is refused softly on the second
/// server; the patch of the first is released, so nothing reaches its endpoint
/// and both socket addresses hold their original bytes after the call.
#[test]
fn a_sendmmsg_with_a_server_without_an_endpoint_releases_its_patches() {
    check_a_refused_sendmmsg(
        "a_sendmmsg_with_a_server_without_an_endpoint_releases_its_patches",
        "dns_partial",
        false,
        RefusalKind::NoEndpoint,
    )
    .unwrap();
}

/// The variable that gives a helper the address of a socket of the test that
/// is neither an endpoint nor a server: the sender of a plain datagram, or the
/// listener to which a `connect` is swapped.
const OTHER_VARIABLE: &str = "KIZZ_TRACE_TEST_OTHER";

/// The call with which a helper receives datagrams with their sources.
#[derive(Debug, Clone, Copy)]
enum ReceiveCall {
    /// `recvfrom`, once for each datagram.
    From,
    /// `recvmsg`, once for each datagram.
    Msg,
    /// One `recvmmsg` for all the datagrams.
    Mmsg,
}

/// The IPv4 or IPv6 address and port of the socket address `name`, which the
/// kernel wrote with `length` bytes.
fn address_of(
    name: &libc::sockaddr_storage,
    length: libc::socklen_t,
) -> Outcome<SocketAddr> {
    let length = usize::try_from(length)?;
    match libc::c_int::from(name.ss_family) {
        libc::AF_INET if length >= mem::size_of::<libc::sockaddr_in>() => {
            // SAFETY: the kernel wrote a `sockaddr_in`, for which
            // `sockaddr_storage` is large and aligned enough.
            let v4 = unsafe { &*ptr::from_ref(name).cast::<libc::sockaddr_in>() };
            Ok(SocketAddr::from((
                v4.sin_addr.s_addr.to_ne_bytes(),
                u16::from_be(v4.sin_port),
            )))
        },
        libc::AF_INET6 if length >= mem::size_of::<libc::sockaddr_in6>() => {
            // SAFETY: the kernel wrote a `sockaddr_in6`, for which
            // `sockaddr_storage` is large and aligned enough.
            let v6 = unsafe { &*ptr::from_ref(name).cast::<libc::sockaddr_in6>() };
            Ok(SocketAddr::from((
                v6.sin6_addr.s6_addr,
                u16::from_be(v6.sin6_port),
            )))
        },
        family => Err(format!("a source of family {family} and {length} bytes").into()),
    }
}

/// The length of a `struct sockaddr_storage`, as a `socklen_t`.
fn storage_length() -> Outcome<libc::socklen_t> {
    Ok(libc::socklen_t::try_from(mem::size_of::<
        libc::sockaddr_storage,
    >())?)
}

/// Receive `count` datagrams on `socket` with `call`, each with a buffer of a
/// `struct sockaddr_storage` for its source, and return each payload with its
/// source, in order.
fn receive_with(
    socket: &UdpSocket,
    call: ReceiveCall,
    count: usize,
) -> Outcome<Vec<(Vec<u8>, SocketAddr)>> {
    let fd = socket.as_raw_fd();
    let mut datagrams = vec![[0_u8; 16]; count];
    // SAFETY: all zero bytes are a valid `sockaddr_storage`.
    let mut names: Vec<libc::sockaddr_storage> = vec![unsafe { mem::zeroed() }; count];
    let mut lengths = vec![storage_length()?; count];
    match call {
        ReceiveCall::From => {
            for ((datagram, name), length) in datagrams
                .iter_mut()
                .zip(names.iter_mut())
                .zip(lengths.iter_mut())
            {
                // SAFETY: every pointer names a live buffer of the size given.
                let received = unsafe {
                    libc::recvfrom(
                        fd,
                        datagram.as_mut_ptr().cast(),
                        datagram.len(),
                        0,
                        ptr::from_mut(name).cast(),
                        ptr::from_mut(length),
                    )
                };
                if received < 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
        },
        ReceiveCall::Msg => {
            for ((datagram, name), length) in datagrams
                .iter_mut()
                .zip(names.iter_mut())
                .zip(lengths.iter_mut())
            {
                let mut vector = libc::iovec {
                    iov_base: datagram.as_mut_ptr().cast(),
                    iov_len: datagram.len(),
                };
                let mut header = message(ptr::from_mut(name), *length, &mut vector);
                // SAFETY: the header points to live buffers as long as it says.
                if unsafe { libc::recvmsg(fd, &raw mut header, 0) } < 0 {
                    return Err(io::Error::last_os_error().into());
                }
                *length = header.msg_namelen;
            }
        },
        ReceiveCall::Mmsg => receive_batch(fd, &mut datagrams, &mut names, &mut lengths)?,
    }
    datagrams
        .iter()
        .zip(names.iter().zip(&lengths))
        .map(|(datagram, (name, length))| {
            let end = datagram.iter().position(|byte| *byte == 0).unwrap_or(16);
            Ok((
                datagram.get(..end).unwrap_or_default().to_vec(),
                address_of(name, *length)?,
            ))
        })
        .collect()
}

/// Receive one datagram into each of `datagrams` on the socket `fd` with one
/// `recvmmsg`, each source into its buffer of `names` with its length in
/// `lengths`; fewer datagrams than buffers fail.
fn receive_batch(
    fd: libc::c_int,
    datagrams: &mut [[u8; 16]],
    names: &mut [libc::sockaddr_storage],
    lengths: &mut [libc::socklen_t],
) -> Outcome<()> {
    let count = datagrams.len();
    let mut vectors: Vec<libc::iovec> = datagrams
        .iter_mut()
        .map(|datagram| {
            libc::iovec {
                iov_base: datagram.as_mut_ptr().cast(),
                iov_len: datagram.len(),
            }
        })
        .collect();
    let mut messages: Vec<libc::mmsghdr> = names
        .iter_mut()
        .zip(vectors.iter_mut())
        .zip(lengths.iter())
        .map(|((name, vector), length)| {
            libc::mmsghdr {
                msg_hdr: message(ptr::from_mut(name), *length, vector),
                msg_len: 0,
            }
        })
        .collect();
    // SAFETY: every header points to live buffers as long as it says.
    let received = unsafe {
        libc::recvmmsg(
            fd,
            messages.as_mut_ptr(),
            u32::try_from(count)?,
            0,
            ptr::null_mut(),
        )
    };
    if usize::try_from(received).ok() != Some(count) {
        return Err(format!(
            "recvmmsg received {received}, not {count}: {}",
            io::Error::last_os_error()
        )
        .into());
    }
    for (length, message) in lengths.iter_mut().zip(&messages) {
        *length = message.msg_hdr.msg_namelen;
    }
    Ok(())
}

/// Send `kizz` to the target, and to the address that
/// [`SECOND_TARGET_VARIABLE`] gives when it is set, from one unconnected UDP
/// socket, as a resolver does, and receive each reply with `call`: one by one
/// after each send as glibc does, or after every send when `batch`, as musl
/// does. The reply of server N is `okN`, and its source must read as server N.
/// Then receive one more datagram with `call`, `other`, whose source must be
/// the address that [`OTHER_VARIABLE`] gives, unchanged.
fn helper_dns_reply(
    call: ReceiveCall,
    batch: bool,
) -> Outcome<()> {
    let first = target()?;
    let second = std::env::var(SECOND_TARGET_VARIABLE)
        .ok()
        .map(|second| second.parse::<SocketAddr>())
        .transpose()?;
    let other: SocketAddr = std::env::var(OTHER_VARIABLE)?.parse()?;
    let servers: Vec<SocketAddr> = [first].into_iter().chain(second).collect();
    let socket = UdpSocket::bind(loopback_like(first))?;
    socket.set_read_timeout(Some(EXCHANGE))?;
    let mut replies = Vec::new();
    if batch {
        for server in &servers {
            socket.send_to(b"kizz", server)?;
        }
        replies = receive_with(&socket, call, servers.len())?;
    } else {
        for server in &servers {
            socket.send_to(b"kizz", server)?;
            replies.extend(receive_with(&socket, call, 1)?);
        }
    }
    let mut answered = BTreeSet::new();
    for (payload, source) in &replies {
        let index = (1..=servers.len())
            .find(|index| *payload == format!("ok{index}").into_bytes())
            .ok_or_else(|| format!("an unknown reply {payload:?} from {source}"))?;
        let server = index
            .checked_sub(1)
            .and_then(|at| servers.get(at))
            .copied()
            .ok_or("no server")?;
        if *source != server {
            return Err(format!("the reply of {server} came from {source}").into());
        }
        answered.insert(index);
    }
    if answered.len() != servers.len() {
        return Err(format!("only the servers {answered:?} replied").into());
    }
    let last = receive_with(&socket, call, 1)?;
    if last != [(b"other".to_vec(), other)] {
        return Err(format!("the last datagram was {last:?}, not `other` from {other}").into());
    }
    println!("every reply came from its server");
    Ok(())
}

/// Send `ready` to the target, a plain socket of the test, and receive the
/// three datagrams that it sends back, with `recvfrom`, `recvmsg` and
/// `recvmmsg`: each source must be the target, unchanged.
fn helper_plain_receive() -> Outcome<()> {
    let sender = target()?;
    let socket = UdpSocket::bind(loopback_like(sender))?;
    socket.set_read_timeout(Some(EXCHANGE))?;
    socket.send_to(b"ready", sender)?;
    for call in [ReceiveCall::From, ReceiveCall::Msg, ReceiveCall::Mmsg] {
        for (_, source) in receive_with(&socket, call, 1)? {
            if source != sender {
                return Err(format!("received from {source}, not from {sender}").into());
            }
        }
    }
    Ok(())
}

/// Serve each of the UDP `endpoints` once, in order: receive one query and
/// answer `okN` from endpoint N; then send `other` from the socket `other` to
/// the last sender. Return the queries.
fn serve_replies(
    endpoints: &[UdpSocket],
    other: &UdpSocket,
) -> Result<Vec<Vec<u8>>, String> {
    let mut queries = Vec::new();
    let mut last = None;
    for (index, endpoint) in endpoints.iter().enumerate() {
        endpoint
            .set_read_timeout(Some(EXCHANGE))
            .map_err(|error| error.to_string())?;
        let mut query = [0_u8; 16];
        let (received, sender) = endpoint
            .recv_from(&mut query)
            .map_err(|error| error.to_string())?;
        let answer = format!("ok{}", index.saturating_add(1));
        endpoint
            .send_to(answer.as_bytes(), sender)
            .map_err(|error| error.to_string())?;
        queries.push(query.get(..received).unwrap_or_default().to_vec());
        last = Some(sender);
    }
    let sender = last.ok_or("no endpoint")?;
    other
        .send_to(b"other", sender)
        .map_err(|error| error.to_string())?;
    Ok(queries)
}

/// Run the reply helper `mode` under every mode, with a DNS redirect that gives
/// each of `servers` a UDP endpoint of its own on `loopback`: every reply reads
/// as its server, the datagram of another socket keeps its source, and the run
/// ends normally with no denial and no refusal, its connections naming the
/// servers.
fn check_replies(
    test: &str,
    mode: &str,
    servers: &[SocketAddr],
    loopback: IpAddr,
) -> Outcome<()> {
    let workspace = Workspace::new()?;
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network)? {
            continue;
        }
        let endpoints: Vec<UdpSocket> = servers
            .iter()
            .map(|_| UdpSocket::bind(SocketAddr::new(loopback, 0)))
            .collect::<Result<_, _>>()?;
        let other = UdpSocket::bind(SocketAddr::new(loopback, 0))?;
        let other_address = other.local_addr()?;
        let udp = servers
            .iter()
            .zip(&endpoints)
            .map(|(server, endpoint)| Ok((*server, endpoint.local_addr()?)))
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let served = std::thread::spawn(move || serve_replies(&endpoints, &other));
        let first = servers.first().ok_or("no server")?;
        let mut request = helper(mode, &workspace.root, &first.to_string(), network)?;
        if let Some(second) = servers.get(1) {
            request.env.insert(
                OsString::from(SECOND_TARGET_VARIABLE),
                OsString::from(second.to_string()),
            );
        }
        request.env.insert(
            OsString::from(OTHER_VARIABLE),
            OsString::from(other_address.to_string()),
        );
        request.dns = Some(Arc::new(ServerRedirect { udp }));
        let result = run(&request)?;
        if skipped_uninspectable(test, &result)? {
            return Ok(());
        }
        let case = format!("{mode} under {name}");
        assert_redirected_sends(&case, &result, servers);
        assert!(
            output_of(&result).contains("every reply came from its server"),
            "{case}: {}",
            output_of(&result)
        );
        let queries = served
            .join()
            .map_err(|_| "the endpoint thread panicked")??;
        assert!(queries.iter().all(|query| query == b"kizz"), "{case}");
    }
    Ok(())
}

/// Under every mode, a resolver that sends with `sendto` to `192.0.2.1:53` and
/// `192.0.2.2:53` from one unconnected socket, each server with an endpoint of
/// its own, reads each reply's source as its server: as glibc does, receiving
/// each reply with `recvfrom` after its query, and as musl does, receiving
/// both after both queries and matching each with its list of servers. A
/// datagram from another loopback socket keeps its source.
#[test]
fn replies_of_redirected_sends_read_as_their_servers_with_recvfrom() {
    let test = "replies_of_redirected_sends_read_as_their_servers_with_recvfrom";
    let servers = ["192.0.2.1:53", "192.0.2.2:53"].map(|server| server.parse().unwrap());
    let loopback = IpAddr::from([127, 0, 0, 1]);
    check_replies(test, "dns_reply_recvfrom", &servers, loopback).unwrap();
    check_replies(test, "dns_reply_batch", &servers, loopback).unwrap();
}

/// The same through `recvmsg` after each query, and through one `recvmmsg`
/// that receives both replies in one call.
#[test]
fn replies_of_redirected_sends_read_as_their_servers_with_recvmsg_and_recvmmsg() {
    let test = "replies_of_redirected_sends_read_as_their_servers_with_recvmsg_and_recvmmsg";
    let servers = ["192.0.2.1:53", "192.0.2.2:53"].map(|server| server.parse().unwrap());
    let loopback = IpAddr::from([127, 0, 0, 1]);
    check_replies(test, "dns_reply_recvmsg", &servers, loopback).unwrap();
    check_replies(test, "dns_reply_recvmmsg", &servers, loopback).unwrap();
}

/// Under every mode, the reply of an IPv6 server, `[2001:db8::1]:53`, whose
/// endpoint is on `::1`, reads as that server; skipped where the test process
/// cannot use `::1`.
#[test]
fn the_reply_of_an_ipv6_server_reads_as_that_server() {
    let test = "the_reply_of_an_ipv6_server_reads_as_that_server";
    if UdpSocket::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))).is_err() {
        write_notice(&format!(
            "NOTICE: {test}: this process cannot use ::1, skipped"
        ))
        .unwrap();
        return;
    }
    let servers = ["[2001:db8::1]:53".parse().unwrap()];
    check_replies(
        test,
        "dns_reply_recvfrom",
        &servers,
        IpAddr::from(Ipv6Addr::LOCALHOST),
    )
    .unwrap();
}

/// Under `network=True` with a DNS redirect, a run that redirected nothing
/// makes no pending receive call: its receives with `recvfrom`, `recvmsg` and
/// `recvmmsg` see the true source of a test socket, as without the redirect.
#[test]
fn receives_of_a_run_that_redirected_nothing_are_unchanged() {
    let workspace = Workspace::new().unwrap();
    let sender = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    sender.set_read_timeout(Some(EXCHANGE)).unwrap();
    let address = sender.local_addr().unwrap();
    let replies = std::thread::spawn(move || -> io::Result<()> {
        let mut datagram = [0_u8; 16];
        let (_, helper) = sender.recv_from(&mut datagram)?;
        for _ in 0..3 {
            sender.send_to(b"reply", helper)?;
        }
        Ok(())
    });
    let mut request = helper(
        "plain_receive",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::AllowAll,
    )
    .unwrap();
    request.dns = Some(Arc::new(TestRedirect {
        tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
        udp: SocketAddr::from(([127, 0, 0, 1], 9)),
    }));
    let result = run(&request).unwrap();
    assert_eq!(
        result.termination,
        Termination::Exited(0),
        "{}\n{result:?}",
        output_of(&result)
    );
    assert!(result.refusals.is_empty(), "{result:?}");
    replies.join().unwrap().unwrap();
}

/// How many `connect` calls [`helper_swapped_connect`] makes.
const SWAP_ATTEMPTS: usize = 300;

/// The message with which [`helper_swapped_connect`] fails, with the status of
/// a failed helper, when a `connect` reached the swapped address and the helper
/// could go on.
const WENT_ON: &str = "went on after a connect to";

/// The IPv4 peer of the IPv4 `socket`, as `SO_PEERNAME` gives it, or `None`.
/// `SO_PEERNAME` refuses a buffer longer than the address, so the buffer is
/// that of a `sockaddr_in`.
fn peer_of(socket: &OwnedFd) -> Option<SocketAddr> {
    // SAFETY: all zero bytes are a valid `sockaddr_storage`.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length = sockaddr_in_length().ok()?;
    // SAFETY: `storage` is writable memory of more than `length` bytes, and
    // `length` is writable too.
    let returned = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERNAME,
            (&raw mut storage).cast(),
            &raw mut length,
        )
    };
    (returned == 0).then(|| address_of(&storage, length).ok())?
}

/// Connect a non-blocking TCP socket to the target, [`SWAP_ATTEMPTS`] times,
/// with one socket address whose port another thread swaps, for a moment each
/// time, to the port of the listener that [`OTHER_VARIABLE`] gives on the same
/// loopback address, and back to the port that it found there, which may be
/// that of a redirect. After each `connect` that returned 0 or `EINPROGRESS`,
/// a socket whose own `SO_PEERNAME` reads the other listener makes the helper
/// fail with [`WENT_ON`]: the tracer let it go on after such a `connect`.
fn helper_swapped_connect() -> Outcome<()> {
    let allowed = sockaddr_in(target()?)?;
    let other_address: SocketAddr = std::env::var(OTHER_VARIABLE)?.parse()?;
    let other = sockaddr_in(other_address)?;
    let name = Arc::new(RacingName {
        family: allowed.sin_family,
        port: AtomicU16::new(allowed.sin_port),
        address: allowed.sin_addr,
        zero: allowed.sin_zero,
    });
    let swapped = Arc::clone(&name);
    // The thread holds its own reference, so the address outlives it; the
    // process ends while it still runs.
    std::thread::spawn(move || {
        loop {
            let port = swapped.port.load(Ordering::Relaxed);
            swapped.port.store(other.sin_port, Ordering::Relaxed);
            for _ in 0..32 {
                std::hint::spin_loop();
            }
            swapped.port.store(port, Ordering::Relaxed);
            for _ in 0..2048 {
                std::hint::spin_loop();
            }
        }
    });
    let length = sockaddr_in_length()?;
    for _ in 0..SWAP_ATTEMPTS {
        name.port.store(allowed.sin_port, Ordering::Relaxed);
        // SAFETY: `socket` takes plain integers and touches no memory.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let socket = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        // SAFETY: `name` is a `struct sockaddr_in` of `length` bytes, which
        // `name` keeps alive during the call; the kernel only reads it.
        let returned = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                Arc::as_ptr(&name).cast::<libc::sockaddr>(),
                length,
            )
        };
        if returned != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINPROGRESS) {
            continue;
        }
        if peer_of(&socket) == Some(other_address) {
            return Err(format!("{WENT_ON} {other_address}").into());
        }
    }
    println!("no swap reached the kernel in {SWAP_ATTEMPTS} attempts");
    Ok(())
}

/// How many runs of [`helper_swapped_connect`] each case makes.
const SWAP_RUNS: usize = 4;

/// Under `network=False` with a DNS redirect, whose `connect` to
/// `192.0.2.1:53` goes to a TCP endpoint of the test, and under a list that
/// allows one TCP listener of the test, a non-blocking TCP `connect` whose
/// socket address another thread swaps for a moment to another listener of
/// the test, neither the endpoint nor allowed, never lets the helper go on
/// after it reached that listener: a swap that the kernel read after the
/// check is denied as a peer mismatch with both addresses, as one that the
/// patch comparison saw first may be denied as a changed redirect, and one
/// that the check read is denied as not allowed. The notice says how many
/// runs raced in each way.
#[test]
fn a_connect_whose_address_is_swapped_after_the_check_is_denied() {
    let test = "a_connect_whose_address_is_swapped_after_the_check_is_denied";
    let workspace = Workspace::new().unwrap();
    let endpoint = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let listed = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let other = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let other_address = other.local_addr().unwrap();
    let endpoint_address = endpoint.local_addr().unwrap();
    let listed_address = listed.local_addr().unwrap();
    let cases = [
        (
            "False with a redirect",
            NetworkAccess::Deny,
            DNS_SERVER.parse::<SocketAddr>().unwrap(),
            endpoint_address,
        ),
        (
            "a list",
            allow(AllowedProtocol::Tcp, listed_address),
            listed_address,
            listed_address,
        ),
    ];
    for (name, network, target, approved) in cases {
        let (mut mismatched, mut changed, mut at_entry, mut quiet) =
            (0_usize, 0_usize, 0_usize, 0_usize);
        for _ in 0..SWAP_RUNS {
            let mut request = helper(
                "swapped_connect",
                &workspace.root,
                &target.to_string(),
                network.clone(),
            )
            .unwrap();
            request.env.insert(
                OsString::from(OTHER_VARIABLE),
                OsString::from(other_address.to_string()),
            );
            request.dns = Some(Arc::new(TestRedirect {
                tcp: endpoint_address,
                udp: endpoint_address,
            }));
            let result = run(&request).unwrap();
            if skipped_uninspectable(test, &result).unwrap() {
                return;
            }
            assert!(
                !output_of(&result).contains(WENT_ON),
                "{name}: the helper went on after a connect to {other_address}: {result:?}"
            );
            let Some(denial) = &result.denial else {
                assert_eq!(
                    result.termination,
                    Termination::Exited(0),
                    "{name}: {}\n{result:?}",
                    output_of(&result)
                );
                quiet = quiet.saturating_add(1);
                continue;
            };
            assert_eq!(
                result.termination,
                Termination::Signaled(libc::SIGKILL),
                "{name}: {result:?}"
            );
            assert_eq!(denial.system_call, "connect", "{name}");
            match &denial.reason {
                DenialReason::PeerMismatch => {
                    assert_eq!(denial.destination, Some(approved), "{name}");
                    assert!(
                        denial.peer.is_some() && denial.peer != Some(approved),
                        "{name}: {denial:?}"
                    );
                    mismatched = mismatched.saturating_add(1);
                },
                DenialReason::RedirectChanged => changed = changed.saturating_add(1),
                DenialReason::NotAllowed => {
                    assert_ne!(denial.destination, Some(target), "{name}");
                    at_entry = at_entry.saturating_add(1);
                },
                other => panic!("{name}: an unexpected denial {other:?}"),
            }
        }
        write_notice(&format!(
            "NOTICE: {test}: under {name}, of {SWAP_RUNS} runs of up to {SWAP_ATTEMPTS} \
             attempts, {mismatched} were denied as a peer mismatch, {changed} as a changed \
             redirect, {at_entry} at the entry, and {quiet} never raced"
        ))
        .unwrap();
    }
}

/// How many datagrams each thread of [`helper_dns_overlap_race`] sends.
const OVERLAP_ROUNDS: usize = 100;

/// How many times the first thread of [`helper_dns_overlap_race`] repeats a
/// refused send before it gives up.
const OVERLAP_RETRIES: usize = 1000;

/// The 128-byte buffer of [`helper_dns_overlap_race`] and
/// [`helper_dns_overlap_held`], which starts with the `sockaddr_in` of the
/// target, with its original bytes.
fn overlap_buffer() -> Outcome<(Box<[u64; OVERLAP_SIZE / 8]>, Vec<u8>)> {
    let server = sockaddr_in(target()?)?;
    let mut buffer = Box::new([0_u64; OVERLAP_SIZE / 8]);
    let base = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: the buffer holds `OVERLAP_SIZE` bytes, aligned for a
    // `sockaddr_in`.
    unsafe { ptr::write(base.cast::<libc::sockaddr_in>(), server) };
    // SAFETY: the buffer holds `OVERLAP_SIZE` bytes.
    let original = unsafe { bytes_at(base.cast_const(), OVERLAP_SIZE) };
    Ok((buffer, original))
}

/// Send `payload` from `socket` with `sendto` to the `length` bytes at `name`,
/// and return its error number, or 0 for a datagram sent.
///
/// # Safety
///
/// `name` must point to `length` readable bytes, which live until the call
/// returns.
unsafe fn sendto_raw(
    socket: &UdpSocket,
    payload: &[u8],
    name: *const u8,
    length: libc::socklen_t,
) -> libc::c_int {
    // SAFETY: the payload is live, and the caller promises the address.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            payload.as_ptr().cast(),
            payload.len(),
            0,
            name.cast(),
            length,
        )
    };
    if sent < 0 {
        io::Error::last_os_error().raw_os_error().unwrap_or(-1)
    } else {
        0
    }
}

/// Send `payload` from `socket` with `sendmsg`, or with a `sendmmsg` of one
/// message when `batch`, to the `length` bytes at `name`, and return its error
/// number, or 0 for a datagram sent.
///
/// # Safety
///
/// `name` must point to `length` readable bytes, which live until the call
/// returns.
unsafe fn sendmsg_raw(
    socket: &UdpSocket,
    payload: &[u8],
    (name, length): (*const u8, libc::socklen_t),
    batch: bool,
) -> libc::c_int {
    let mut bytes = payload.to_vec();
    let mut vector = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let header = message(name.cast_mut(), length, &mut vector);
    let sent = if batch {
        let mut messages = [libc::mmsghdr {
            msg_hdr: header,
            msg_len: 0,
        }];
        // SAFETY: the header points to the caller's address and to a live
        // buffer.
        isize::try_from(unsafe { libc::sendmmsg(socket.as_raw_fd(), messages.as_mut_ptr(), 1, 0) })
            .unwrap_or(-1)
    } else {
        // SAFETY: as above.
        unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const header, 0) }
    };
    if sent < 0 {
        io::Error::last_os_error().raw_os_error().unwrap_or(-1)
    } else {
        0
    }
}

/// Two threads send to the target through one 128-byte buffer `X` that starts
/// with its `sockaddr_in`: the first repeats a `sendmsg` of `one!` with
/// `msg_name = X` and `msg_namelen = 128`, again after each `ECONNREFUSED`,
/// [`OVERLAP_ROUNDS`] times; the second repeats a `sendto(X, 16)` of `two!`
/// [`OVERLAP_ROUNDS`] times, and counts its calls that returned `ECONNREFUSED`
/// and those that succeeded. Any other error, or bytes of `X` that differ from
/// the original after both threads end, fails the helper. It prints the
/// counts.
fn helper_dns_overlap_race() -> Outcome<()> {
    let (buffer, original) = overlap_buffer()?;
    let shared = SharedName(buffer.as_ptr().cast::<u8>());
    let whole = libc::socklen_t::try_from(OVERLAP_SIZE)?;
    let short = sockaddr_in_length()?;
    let local = loopback_like(target()?);
    let start = std::sync::Barrier::new(2);
    let (first, second) = std::thread::scope(|scope| -> Outcome<(usize, (usize, usize))> {
        let start = &start;
        let first = scope.spawn(move || -> Result<usize, String> {
            let socket = UdpSocket::bind(local).map_err(|error| error.to_string())?;
            start.wait();
            let mut refused = 0_usize;
            for _ in 0..OVERLAP_ROUNDS {
                let mut retries = 0_usize;
                loop {
                    // SAFETY: the buffer holds `OVERLAP_SIZE` bytes and
                    // outlives the threads of this scope.
                    match unsafe { sendmsg_raw(&socket, b"one!", (shared.get(), whole), false) } {
                        0 => break,
                        libc::ECONNREFUSED if retries < OVERLAP_RETRIES => {
                            refused = refused.saturating_add(1);
                            retries = retries.saturating_add(1);
                        },
                        error => return Err(format!("the sendmsg failed with {error}")),
                    }
                }
            }
            Ok(refused)
        });
        let second = scope.spawn(move || -> Result<(usize, usize), String> {
            let socket = UdpSocket::bind(local).map_err(|error| error.to_string())?;
            start.wait();
            let (mut refused, mut sent) = (0_usize, 0_usize);
            for _ in 0..OVERLAP_ROUNDS {
                // SAFETY: as above.
                match unsafe { sendto_raw(&socket, b"two!", shared.get(), short) } {
                    0 => sent = sent.saturating_add(1),
                    libc::ECONNREFUSED => refused = refused.saturating_add(1),
                    error => return Err(format!("the sendto failed with {error}")),
                }
            }
            Ok((refused, sent))
        });
        let first = first.join().map_err(|_| "a thread panicked")??;
        let second = second.join().map_err(|_| "a thread panicked")??;
        Ok((first, second))
    })?;
    // SAFETY: the buffer still holds `OVERLAP_SIZE` bytes.
    if unsafe { bytes_at(shared.get(), OVERLAP_SIZE) } != original {
        return Err("the buffer does not hold its original bytes".into());
    }
    drop(buffer);
    let (refused, sent) = second;
    println!("overlap: first refused {first}, second refused {refused}, second sent {sent}");
    Ok(())
}

/// The counts that [`helper_dns_overlap_race`] printed: the refusals of the
/// first thread, and the refusals and sends of the second.
fn overlap_counts(output: &str) -> Option<(usize, usize, usize)> {
    let line = output
        .lines()
        .find_map(|line| line.strip_prefix("overlap: "))?;
    let numbers: Vec<usize> = line
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect();
    match numbers.as_slice() {
        [first, refused, sent] => Some((*first, *refused, *sent)),
        _ => None,
    }
}

/// Receive on `endpoint` until it is quiet for [`QUIET`] once `done` is set,
/// and count the datagrams `one!` and `two!`.
fn count_payloads(
    endpoint: &UdpSocket,
    done: &std::sync::atomic::AtomicBool,
) -> io::Result<(usize, usize)> {
    endpoint.set_read_timeout(Some(QUIET))?;
    let (mut ones, mut twos) = (0_usize, 0_usize);
    let mut datagram = [0_u8; 16];
    loop {
        match endpoint.recv(&mut datagram) {
            Ok(length) => {
                match datagram.get(..length) {
                    Some(b"one!") => ones = ones.saturating_add(1),
                    Some(b"two!") => twos = twos.saturating_add(1),
                    _ => {},
                }
            },
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if done.load(Ordering::Acquire) {
                    return Ok((ones, twos));
                }
            },
            Err(error) => return Err(error),
        }
    }
}

/// Under `network=False` with a redirect, under an empty list and under
/// `network=True`: while a `sendmsg` to `192.0.2.1:53` with a 128-byte name at
/// `X` is patched, a `sendto(X, 16)` of another thread fails with
/// `ECONNREFUSED` and sends nothing, and the reverse; each refusal is a soft
/// refusal as memory not written, nothing is denied, the only connection is
/// the server's, the endpoint receives every datagram that each thread sent
/// and no other, and `X` holds its original bytes. The notice says how many
/// calls hit a patch in flight.
#[test]
fn a_send_that_overlaps_a_patch_in_flight_is_refused_softly() {
    let test = "a_send_that_overlaps_a_patch_in_flight_is_refused_softly";
    let workspace = Workspace::new().unwrap();
    let server: SocketAddr = DNS_SERVER.parse().unwrap();
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let endpoint = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let redirect = TestRedirect {
            tcp: SocketAddr::from(([127, 0, 0, 1], 9)),
            udp: endpoint.local_addr().unwrap(),
        };
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let counted = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || count_payloads(&endpoint, &done))
        };
        let mut request = helper("dns_overlap_race", &workspace.root, DNS_SERVER, network).unwrap();
        request.dns = Some(Arc::new(redirect));
        let result = run(&request).unwrap();
        done.store(true, Ordering::Release);
        let (ones, twos) = counted.join().unwrap().unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        let output = output_of(&result);
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{name}: {output}\n{result:?}"
        );
        assert_eq!(result.denial, None, "{name}");
        assert_eq!(
            result.connections,
            BTreeSet::from([Connection::Ip(server, Some(Protocol::Udp))]),
            "{name}"
        );
        let (first, refused, sent) = overlap_counts(&output).unwrap();
        let refusals = first.saturating_add(refused);
        assert_eq!(
            result.refusals.is_empty(),
            refusals == 0,
            "{name}: {result:?}"
        );
        assert!(
            result
                .refusals
                .iter()
                .all(|refusal| refusal.kind == RefusalKind::MemoryNotWritten),
            "{name}: {result:?}"
        );
        assert_eq!(ones, OVERLAP_ROUNDS, "{name}");
        assert_eq!(twos, sent, "{name}");
        assert_eq!(refused.saturating_add(sent), OVERLAP_ROUNDS, "{name}");
        write_notice(&format!(
            "NOTICE: {test}: under {name}, {refusals} calls hit a patch in flight ({first} of \
             the first thread, {refused} of the second), and the second thread sent {sent}"
        ))
        .unwrap();
    }
}

/// A TCP listener of the test on 127.0.0.1 whose accept queue is full, so
/// that a later `connect` to it stays in progress, with the connection that
/// fills it.
fn full_listener() -> Outcome<(OwnedFd, SocketAddr, TcpStream)> {
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let listener = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let name = sockaddr_in(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    // SAFETY: `name` is a `sockaddr_in` of the length given.
    let bound = unsafe {
        libc::bind(
            listener.as_raw_fd(),
            (&raw const name).cast(),
            sockaddr_in_length()?,
        )
    };
    // SAFETY: `listen` takes plain integers.
    if bound != 0 || unsafe { libc::listen(listener.as_raw_fd(), 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let listener = TcpListener::from(listener);
    let address = listener.local_addr()?;
    let filler = TcpStream::connect(address)?;
    Ok((OwnedFd::from(listener), address, filler))
}

/// Expect `error`, the error number of the call `call`, to be `ECONNREFUSED`.
fn expect_refused(
    call: &str,
    error: libc::c_int,
) -> Outcome<()> {
    if error == libc::ECONNREFUSED {
        Ok(())
    } else {
        Err(format!("{call} returned {error}, not ECONNREFUSED").into())
    }
}

/// Connect a new non-blocking TCP socket to the `length` bytes at `name`, and
/// return the socket with the call's error number, or 0.
///
/// # Safety
///
/// `name` must point to `length` readable bytes.
unsafe fn connect_raw(
    name: *const u8,
    length: libc::socklen_t,
) -> Outcome<(OwnedFd, libc::c_int)> {
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let socket = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    // SAFETY: the caller promises the address.
    let returned = unsafe { libc::connect(socket.as_raw_fd(), name.cast(), length) };
    let error = if returned == 0 {
        0
    } else {
        io::Error::last_os_error().raw_os_error().unwrap_or(-1)
    };
    Ok((socket, error))
}

/// Hold a patch in flight, deterministically: one thread makes a blocking TCP
/// `connect` to the target through the 128-byte buffer `X`, whose redirect to
/// an endpoint with a full accept queue keeps the call, and its patch, in
/// flight. Once `X` holds the patch, another thread finds refused with
/// `ECONNREFUSED` a `sendto` at `X + 4`, which decodes as no IP address, a
/// `sendmsg` with the 128 bytes of `X`, a `sendmmsg` at `X + 8` and a
/// non-blocking `connect` at `X + 2`; a non-blocking `connect` with the 16
/// bytes of `X`, the patch exactly, joins it and runs. Then it shuts the first
/// socket down, which ends its `connect`, and `X` must hold its original bytes.
fn helper_dns_overlap_held() -> Outcome<()> {
    let (buffer, original) = overlap_buffer()?;
    let shared = SharedName(buffer.as_ptr().cast::<u8>());
    let short = sockaddr_in_length()?;
    let whole = libc::socklen_t::try_from(OVERLAP_SIZE)?;
    // SAFETY: `socket` takes plain integers and touches no memory.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let blocked = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let blocked_fd = blocked.as_raw_fd();
    std::thread::scope(|scope| -> Outcome<()> {
        let held = scope.spawn(move || {
            // SAFETY: the buffer holds `OVERLAP_SIZE` bytes and outlives the
            // threads of this scope.
            unsafe { libc::connect(blocked_fd, shared.get().cast(), short) }
        });
        let started = std::time::Instant::now();
        // SAFETY: the buffer holds `OVERLAP_SIZE` bytes.
        while Some(unsafe { bytes_at(shared.get(), 16) }.as_slice()) == original.get(..16) {
            if started.elapsed() > EXCHANGE {
                return Err("the connect was never patched".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let base = shared.get();
        // SAFETY: every name lies inside the buffer, which outlives the calls.
        unsafe {
            expect_refused(
                "sendto at X + 4",
                sendto_raw(&socket, b"two!", base.add(4), short),
            )?;
            expect_refused(
                "sendmsg of X",
                sendmsg_raw(&socket, b"two!", (base, whole), false),
            )?;
            expect_refused(
                "sendmmsg at X + 8",
                sendmsg_raw(&socket, b"two!", (base.add(8), short), true),
            )?;
            let (_, error) = connect_raw(base.add(2), short)?;
            expect_refused("connect at X + 2", error)?;
            let (_joined, error) = connect_raw(base, short)?;
            if error != 0 && error != libc::EINPROGRESS {
                return Err(format!("the connect that joins the patch returned {error}").into());
            }
        }
        // SAFETY: `shutdown` takes plain integers; the descriptor stays open.
        unsafe { libc::shutdown(blocked_fd, libc::SHUT_RDWR) };
        held.join().map_err(|_| "the connecting thread panicked")?;
        Ok(())
    })?;
    drop(blocked);
    // SAFETY: the buffer still holds `OVERLAP_SIZE` bytes.
    if unsafe { bytes_at(shared.get(), OVERLAP_SIZE) } != original {
        return Err("the buffer does not hold its original bytes".into());
    }
    drop(buffer);
    println!("went on after the refusals");
    Ok(())
}

/// Under every mode, while one thread's redirected TCP `connect` to
/// `192.0.2.1:53` holds its patch of the 16 bytes at `X` in flight, another
/// thread's `sendto`, `sendmsg`, `sendmmsg` and `connect` whose socket
/// addresses overlap that patch at another offset or with another length, one
/// of them decoding as no IP address, are each refused softly as memory not
/// written, named by the decoded endpoint or by the server; a `connect` with
/// the patch's address and length joins it and runs. Nothing is denied, the
/// UDP endpoint receives nothing, the connections name the server over TCP,
/// and `X` holds its original bytes.
#[test]
fn destinations_that_overlap_a_held_patch_are_refused_and_the_same_one_joins() {
    let test = "destinations_that_overlap_a_held_patch_are_refused_and_the_same_one_joins";
    let workspace = Workspace::new().unwrap();
    let server: SocketAddr = DNS_SERVER.parse().unwrap();
    for (name, network) in every_mode() {
        if skips_allow_all(test, name, &network).unwrap() {
            continue;
        }
        let (_listener, endpoint, _filler) = full_listener().unwrap();
        let datagrams = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let mut request = helper("dns_overlap_held", &workspace.root, DNS_SERVER, network).unwrap();
        request.dns = Some(Arc::new(TestRedirect {
            tcp: endpoint,
            udp: datagrams.local_addr().unwrap(),
        }));
        let result = run(&request).unwrap();
        if skipped_uninspectable(test, &result).unwrap() {
            return;
        }
        let output = output_of(&result);
        assert_eq!(
            result.termination,
            Termination::Exited(0),
            "{name}: {output}\n{result:?}"
        );
        assert!(output.contains("went on after the refusals"), "{name}");
        assert_eq!(result.denial, None, "{name}");
        assert_eq!(
            result.refusals,
            BTreeSet::from([
                SoftRefusal {
                    kind: RefusalKind::MemoryNotWritten,
                    target: Connection::Ip(server, None),
                },
                SoftRefusal {
                    kind: RefusalKind::MemoryNotWritten,
                    target: Connection::Ip(endpoint, None),
                },
            ]),
            "{name}"
        );
        assert_eq!(
            result.connections,
            BTreeSet::from([Connection::Ip(server, Some(Protocol::Tcp))]),
            "{name}"
        );
        datagrams.set_read_timeout(Some(QUIET)).unwrap();
        assert!(received_nothing(&datagrams), "{name}");
    }
}
