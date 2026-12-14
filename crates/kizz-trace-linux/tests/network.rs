// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The Linux tracer checks the IPv4 and IPv6 network calls of the processes it
//! starts as the request's network access says: with `Deny`, a `connect`,
//! `sendto`, `sendmsg` or `sendmmsg` to an IPv4 or IPv6 destination is skipped,
//! the whole tree is killed at once, and the result names the denial; with
//! `AllowAll`, the same calls run and are recorded; Unix sockets, `bind` and
//! `listen` are never denied; and the untraced runner checks nothing.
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
//! a notice.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert and print, and helper processes print"
)]

use std::{
    collections::BTreeMap,
    error::Error,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read as _, Write as _},
    mem,
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::{
        fd::AsRawFd as _,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    ptr,
    sync::Arc,
    time::Duration,
};

use kizz_trace::{
    AbsolutePath, AllowEntry, AllowList, AllowedProtocol, Cancellation, CaptureMode, Connection,
    DenialReason, NetworkAccess, NetworkDenial, RunRequest, RunResult, StdioEcho, Termination,
    TraceError, Tracer,
};
use kizz_trace_linux::LinuxTracer;

/// The variable that selects the helper mode of this test executable.
const HELPER_VARIABLE: &str = "KIZZ_TRACE_TEST_HELPER";
/// The variable that gives a socket helper the address that it connects or sends
/// to.
const TARGET_VARIABLE: &str = "KIZZ_TRACE_TEST_TARGET";
/// The variable that names the file to which a helper writes its process ID.
const PID_FILE_VARIABLE: &str = "KIZZ_TRACE_TEST_PID_FILE";
/// The search path of the shell commands in these tests.
const SEARCH_PATH: &str = "/usr/bin:/bin";
/// The variable that, set to `1` in the environment of the test process, makes
/// the test of a non-native call skip it, with a notice, when the tracer never saw
/// it, because a seccomp filter installed before kizz's own may have refused it.
const SKIP_VARIABLE: &str = "KIZZ_TEST_SKIP_BLOCKED_SYSCALLS";
/// How long a test waits for a datagram or a connection that must not arrive.
const QUIET: Duration = Duration::from_millis(200);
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
        stdin: None,
        capture: CaptureMode::Split,
        echo: false,
        tree: false,
        terminal: false,
        network,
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
/// `system_call` to `destination` by this test executable, and return the denial.
fn assert_denied(
    result: &RunResult,
    system_call: &str,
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
    assert_eq!(denial.protocol, None);
    assert_eq!(denial.peer, None);
    assert_eq!(denial.reason, DenialReason::NotAllowed);
    assert_eq!(denial.program, Some(this_executable()?));
    assert_ne!(denial.pid, 0);
    Ok(denial)
}

/// A UDP receiver on 127.0.0.1 that waits [`QUIET`] for a datagram.
fn receiver() -> Outcome<UdpSocket> {
    let receiver = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    receiver.set_read_timeout(Some(QUIET))?;
    Ok(receiver)
}

/// Whether `receiver` got no datagram within [`QUIET`].
fn received_nothing(receiver: &UdpSocket) -> bool {
    let mut datagram = [0_u8; 16];
    matches!(
        receiver.recv(&mut datagram),
        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
    )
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
        "udp_sendmsg" => helper_udp_sendmsg().unwrap(),
        "udp_sendmmsg" => helper_udp_sendmmsg().unwrap(),
        "unix_stream" => helper_unix_stream().unwrap(),
        "bind_listen" => helper_bind_listen().unwrap(),
        "x32_connect" => helper_x32_connect().unwrap(),
        "unread_connect" => helper_unread_connect().unwrap(),
        "unspecified_sendto" => helper_unspecified_sendto().unwrap(),
        "unspecified_connect" => helper_unspecified_connect().unwrap(),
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

/// Send the datagram `kizz` with `sendto` from a UDP socket on 127.0.0.1 to the
/// target.
fn helper_udp_sendto() -> Outcome<()> {
    let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
    socket.send_to(b"kizz", target()?)?;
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
fn message(
    name: *mut libc::sockaddr_in,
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
            msg_hdr: message(ptr::null_mut(), 0, &mut first_payload),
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
    let denial = assert_denied(&result, "connect", address).unwrap();
    assert!(
        denial
            .to_string()
            .starts_with(&format!("connect to {address} by ")),
        "{denial}"
    );
    assert!(accepted_nothing(&listener).unwrap());
}

/// Until the tracer checks protocols and ports, an allow-list is as strict as
/// `Deny`: a TCP `connect` to a listener that the list names is still denied.
#[test]
fn an_allow_list_still_denies_every_connect() {
    let workspace = Workspace::new().unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = listener.local_addr().unwrap();
    let list = AllowList::new([AllowEntry {
        address: address.ip(),
        port: address.port(),
        protocol: AllowedProtocol::Any,
    }]);
    let request = helper(
        "tcp_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Allow(Arc::new(list)),
    )
    .unwrap();
    let result = run(&request).unwrap();
    assert_denied(&result, "connect", address).unwrap();
    assert!(accepted_nothing(&listener).unwrap());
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
    assert_denied(&result, "connect", address).unwrap();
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
    assert_denied(&result, "sendto", address).unwrap();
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
    assert_denied(&result, "sendmsg", address).unwrap();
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
    assert_denied(&result, "sendmmsg", address).unwrap();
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
    let denial = assert_denied(&result, "connect", address).unwrap();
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
        [Connection::Ip(address)].into_iter().collect()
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

/// A `connect` through the x32 interface under `Deny` is a denial with the reason
/// `NonNativeCall`, and kills the command, unless an outer filter refused it
/// before the tracer saw it and [`SKIP_VARIABLE`] says to skip it.
#[test]
fn a_non_native_connect_is_denied() {
    let workspace = Workspace::new().unwrap();
    let receiver = receiver().unwrap();
    let address = receiver.local_addr().unwrap();
    let request = helper(
        "x32_connect",
        &workspace.root,
        &address.to_string(),
        NetworkAccess::Deny,
    )
    .unwrap();
    let result = run(&request).unwrap();
    if result.denial.is_none() && result.incomplete.is_none() {
        assert_eq!(result.termination, Termination::Exited(0), "{result:?}");
        assert!(
            skip_mode(),
            "the tracer never saw the x32 `connect`; if a seccomp filter installed before \
             kizz refuses it, set {SKIP_VARIABLE}=1"
        );
        write_notice(&format!(
            "NOTICE: a_non_native_connect_is_denied: the tracer never saw the x32 `connect`, \
             which a seccomp filter installed before kizz's own may have refused, so \
             {SKIP_VARIABLE}=1 skipped its checks"
        ))
        .unwrap();
        return;
    }
    assert_eq!(
        result.termination,
        Termination::Signaled(libc::SIGKILL),
        "{result:?}"
    );
    let denial = result.denial.expect("the run names a denial");
    assert_eq!(denial.system_call, "connect");
    assert_eq!(denial.program, Some(this_executable().unwrap()));
    // The loop does not read the arguments of a non-native call, so the
    // destination is unknown, and the denial says so instead of making one up.
    assert_eq!(denial.destination, None);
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
        other => panic!("expected a non-native call, got {other:?}"),
    }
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
    assert!(
        denial
            .to_string()
            .starts_with("connect to an unknown destination by "),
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
    assert!(
        denial
            .to_string()
            .starts_with("sendto to an unknown destination by "),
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
