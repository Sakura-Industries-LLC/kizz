// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The parts of the HTTP client that this crate supplies, so that the client
//! starts no thread and a request's cancellation ends it.
//!
//! * [`CallingThreadResolver`] looks a host name up on the calling thread. The default
//!   resolver of `ureq` starts a thread for every lookup that has a time limit, and kizz
//!   starts threads only through `kizz-threads`. A caller that has looked a host up and
//!   checked its addresses gives them as [`Pinned`], and the resolver hands them out for
//!   that host without a second lookup, so the connection goes to a checked address.
//! * [`CancellableTcp`] opens the TCP connection without blocking, waiting for it in
//!   slices of [`SLICE`] and stopping when the request is cancelled or the connect time
//!   limit passes. The connection is a [`Socket`]; a transport that an earlier connector
//!   made, to a SOCKS proxy, is wrapped in [`Watched`].
//! * [`Socket`] and [`Watched`] wait for input in slices of [`SLICE`], so that they see
//!   the cancellation between them; they fail when no byte arrives for the limit that
//!   `ureq` gives, which is the inactivity limit during a transfer.
//!
//! A lookup itself cannot be interrupted: the C library's lookup returns when the
//! system's resolver answers.

use std::{
    fmt, io,
    mem::{self, MaybeUninit},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

use kizz_fetch::Cancellation;
use ureq::{
    Error, Timeout,
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::{
            Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
        },
    },
};

/// The longest single wait for a connection or for input, after which the
/// cancellation is checked again.
pub(crate) const SLICE: Duration = Duration::from_millis(100);

/// The longest host name that DNS can carry.
const LONGEST_NAME: usize = 253;

/// The longest label of a host name that DNS can carry.
const LONGEST_LABEL: usize = 63;

/// The error that a transport gives when the request was cancelled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The [`Error`] of a cancelled request.
fn cancelled() -> Error {
    Error::Io(io::Error::other(Cancelled))
}

/// A host name that did not resolve, with the system's reason.
#[derive(Debug, Clone)]
pub(crate) struct LookupFailed {
    /// The host name.
    pub(crate) host: String,
    /// Why it did not resolve.
    pub(crate) reason: String,
}

impl fmt::Display for LookupFailed {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "`{}`: {}", self.host, self.reason)
    }
}

impl std::error::Error for LookupFailed {}

/// The [`Error`] of the host name `host` that did not resolve for `reason`.
fn lookup_failed(
    host: &str,
    reason: impl Into<String>,
) -> Error {
    Error::Other(Box::new(LookupFailed {
        host: host.to_owned(),
        reason: reason.into(),
    }))
}

/// The function that looks a host name up: its addresses, from the C library's
/// lookup on the calling thread, unless the crate's tests give another.
pub(crate) type Lookup = fn(&str) -> io::Result<Vec<IpAddr>>;

/// The addresses of the host name `name`, from the C library's lookup, on the
/// calling thread.
pub(crate) fn system_lookup(name: &str) -> io::Result<Vec<IpAddr>> {
    Ok((name, 0)
        .to_socket_addrs()?
        .map(|address| address.ip())
        .collect())
}

/// The addresses of the host `name` (a name, or an IP address without `[]`) at
/// `port`: an IP address as written, else what `lookup` finds; an error when the
/// name cannot be looked up, does not resolve or has no address.
pub(crate) fn addresses_of(
    lookup: Lookup,
    name: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, LookupFailed> {
    let failed = |reason: String| {
        LookupFailed {
            host: name.to_owned(),
            reason,
        }
    };
    if let Ok(address) = name.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(address, port)]);
    }
    if !valid_host_name(name) {
        return Err(failed("it is not a valid host name".to_owned()));
    }
    let found = lookup(name).map_err(|error| failed(error.to_string()))?;
    if found.is_empty() {
        return Err(failed("it has no address".to_owned()));
    }
    Ok(found
        .into_iter()
        .map(|address| SocketAddr::new(address, port))
        .collect())
}

/// The addresses that the connections to one host and port are made to, which a
/// caller has looked up and checked: the resolver gives them for that host and
/// port without looking the name up again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pinned {
    /// The host, lower-cased, without `[]`.
    pub(crate) host: String,
    /// The port.
    pub(crate) port: u16,
    /// The addresses, each with the port, in the order they are tried.
    pub(crate) addresses: Vec<SocketAddr>,
}

/// A name resolver that looks names up on the calling thread and starts no
/// thread. The host and port of [`CallingThreadResolver::pinned`], when set, get
/// its addresses, with no lookup.
#[derive(Debug)]
pub(crate) struct CallingThreadResolver {
    /// How a host name is looked up.
    pub(crate) lookup: Lookup,
    /// The addresses of one host and port, given without a lookup.
    pub(crate) pinned: Option<Pinned>,
}

impl Resolver for CallingThreadResolver {
    fn resolve(
        &self,
        uri: &Uri,
        _config: &Config,
        _timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        let host = uri.host().ok_or_else(|| Error::BadUri(String::new()))?;
        let port = uri
            .port_u16()
            .or_else(|| default_port(uri))
            .ok_or_else(|| Error::BadUri(String::new()))?;
        let name = host
            .strip_prefix('[')
            .and_then(|inside| inside.strip_suffix(']'))
            .unwrap_or(host);
        let found = match &self.pinned {
            Some(pinned) if pinned.port == port && pinned.host.eq_ignore_ascii_case(name) => {
                pinned.addresses.clone()
            },
            _ => {
                addresses_of(self.lookup, name, port)
                    .map_err(|failed| Error::Other(Box::new(failed)))?
            },
        };
        let mut addresses = self.empty();
        for address in found {
            if addresses.try_push(address).is_err() {
                break;
            }
        }
        if addresses.is_empty() {
            Err(lookup_failed(name, "it has no address"))
        } else {
            Ok(addresses)
        }
    }
}

/// The port of `uri`'s scheme when it names none: `http` 80, `https` 443, and
/// 1080 for the SOCKS schemes of a proxy.
fn default_port(uri: &Uri) -> Option<u16> {
    match uri.scheme_str()?.to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        "socks4" | "socks4a" | "socks5" | "socks5h" => Some(1080),
        _ => None,
    }
}

/// Whether `name` can be looked up in DNS at all: at most [`LONGEST_NAME`]
/// characters, in labels of 1 to [`LONGEST_LABEL`] characters (a final `.` is
/// allowed). A name that fails this is refused before any lookup.
fn valid_host_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    !name.is_empty()
        && name.len() <= LONGEST_NAME
        && name
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= LONGEST_LABEL)
}

/// The connector that opens TCP connections without blocking, as [`Socket`]s, and
/// wraps a transport that an earlier connector of the chain made, such as a
/// connection to a SOCKS proxy, in [`Watched`].
#[derive(Debug)]
pub(crate) struct CancellableTcp {
    /// The request's cancellation.
    pub(crate) cancellation: Cancellation,
}

impl<In: Transport> Connector<In> for CancellableTcp {
    type Out = Either<Watched<In>, Socket>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        if let Some(inner) = chained {
            return Ok(Some(Either::A(Watched {
                inner,
                cancellation: self.cancellation.clone(),
            })));
        }
        let stream = connect_any(
            &details.addrs,
            deadline_of(details.timeout),
            &self.cancellation,
        )?;
        if details.config.no_delay() {
            stream.set_nodelay(true)?;
        }
        Ok(Some(Either::B(Socket {
            stream,
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
            cancellation: self.cancellation.clone(),
            read_timeout: None,
        })))
    }
}

/// A TCP connection to the first of `addresses` that accepts one before
/// `deadline`.
fn connect_any(
    addresses: &[SocketAddr],
    deadline: Option<Instant>,
    cancellation: &Cancellation,
) -> Result<TcpStream, Error> {
    let mut last = Error::ConnectionFailed;
    for address in addresses {
        match connect_one(*address, deadline, cancellation) {
            Ok(stream) => return Ok(stream),
            Err(error @ Error::Timeout(_)) => return Err(error),
            Err(error) if cancellation.is_cancelled() => return Err(error),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// A TCP connection to `address`, made without blocking: the connection is
/// started, then awaited in slices of [`SLICE`], checking `cancellation` between
/// them, until `deadline`.
fn connect_one(
    address: SocketAddr,
    deadline: Option<Instant>,
    cancellation: &Cancellation,
) -> Result<TcpStream, Error> {
    let domain = match address {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: `socket` takes no pointer; a negative result is an error.
    let descriptor = unsafe {
        libc::socket(
            domain,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `descriptor` is a new socket that nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(descriptor) };
    let (storage, length) = socket_address(address)?;
    // SAFETY: `storage` holds a socket address of `length` bytes and outlives the
    // call.
    let started = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const storage).cast::<libc::sockaddr>(),
            length,
        )
    };
    if started != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error.into());
        }
        await_connection(&socket, deadline, cancellation)?;
    }
    let stream = TcpStream::from(socket);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Wait until the connection that `socket` started is made or fails, in slices
/// of [`SLICE`], checking `cancellation` between them, until `deadline`.
fn await_connection(
    socket: &OwnedFd,
    deadline: Option<Instant>,
    cancellation: &Cancellation,
) -> Result<(), Error> {
    loop {
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let wait = slice_before(deadline).ok_or(Error::Timeout(Timeout::Connect))?;
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let milliseconds =
            libc::c_int::try_from(wait.as_millis().max(1)).unwrap_or(libc::c_int::MAX);
        // SAFETY: `poll` points at one valid `pollfd` for the call.
        let ready = unsafe { libc::poll(&raw mut poll, 1, milliseconds) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready > 0 {
            return socket_error(socket);
        }
    }
}

/// The outcome of the connection that `socket` started: its pending error, if
/// any.
fn socket_error(socket: &OwnedFd) -> Result<(), Error> {
    let mut code: libc::c_int = 0;
    let mut length = libc::socklen_t::try_from(mem::size_of::<libc::c_int>())
        .map_err(|_| Error::ConnectionFailed)?;
    // SAFETY: `code` and `length` are valid for writing, and `length` is the size
    // of `code`.
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut code).cast::<libc::c_void>(),
            &raw mut length,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code).into())
    }
}

/// `address` as the C library's socket address, and its length.
fn socket_address(address: SocketAddr) -> Result<(libc::sockaddr_storage, libc::socklen_t), Error> {
    let mut storage = MaybeUninit::<libc::sockaddr_storage>::zeroed();
    let length = match address {
        SocketAddr::V4(v4) => {
            let inet = libc::sockaddr_in {
                sin_family: libc::sa_family_t::try_from(libc::AF_INET)
                    .map_err(|_| Error::ConnectionFailed)?,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: `sockaddr_storage` is large enough and aligned for any socket
            // address, a `sockaddr_in` included.
            unsafe {
                storage.as_mut_ptr().cast::<libc::sockaddr_in>().write(inet);
            }
            mem::size_of::<libc::sockaddr_in>()
        },
        SocketAddr::V6(v6) => {
            // SAFETY: a `sockaddr_in6` of zeros is a valid value, which the fields
            // below then fill.
            let mut inet6: libc::sockaddr_in6 = unsafe { mem::zeroed() };
            inet6.sin6_family =
                libc::sa_family_t::try_from(libc::AF_INET6).map_err(|_| Error::ConnectionFailed)?;
            inet6.sin6_port = v6.port().to_be();
            inet6.sin6_flowinfo = v6.flowinfo();
            inet6.sin6_addr.s6_addr = v6.ip().octets();
            inet6.sin6_scope_id = v6.scope_id();
            // SAFETY: `sockaddr_storage` is large enough and aligned for any socket
            // address, a `sockaddr_in6` included.
            unsafe {
                storage
                    .as_mut_ptr()
                    .cast::<libc::sockaddr_in6>()
                    .write(inet6);
            }
            mem::size_of::<libc::sockaddr_in6>()
        },
    };
    let length = libc::socklen_t::try_from(length).map_err(|_| Error::ConnectionFailed)?;
    // SAFETY: the storage was zeroed, and a socket address was written into it.
    Ok((unsafe { storage.assume_init() }, length))
}

/// The deadline of `timeout`, a limit that `ureq` gives, counted from now; `None`
/// when it never comes.
fn deadline_of(timeout: NextTimeout) -> Option<Instant> {
    (!timeout.after.is_not_happening())
        .then(|| Instant::now().checked_add(*timeout.after))
        .flatten()
}

/// The longest wait before `deadline`: [`SLICE`], or less when the deadline is
/// nearer; `None` when the deadline has passed.
fn slice_before(deadline: Option<Instant>) -> Option<Duration> {
    match deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())) {
        Some(Duration::ZERO) => None,
        Some(left) => Some(left.min(SLICE)),
        None => Some(SLICE),
    }
}

/// A TCP connection that this crate opened: it reads in slices of [`SLICE`],
/// checking the request's cancellation between them, and fails when no byte
/// arrives before the limit that `ureq` gives, the inactivity limit during a
/// transfer.
#[derive(Debug)]
pub(crate) struct Socket {
    /// The connection.
    stream: TcpStream,
    /// The input and output buffers.
    buffers: LazyBuffers,
    /// The request's cancellation.
    cancellation: Cancellation,
    /// The read timeout set on the connection, so it is set only when it changes.
    read_timeout: Option<Duration>,
}

impl Transport for Socket {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> Result<(), Error> {
        if self.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let limit = timeout.for_write();
        let wait = deadline_of(limit).map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        self.stream.set_write_timeout(wait)?;
        // A write that timed out may have sent part of the output, so it is not cut
        // into slices and retried; the requests of a fetcher are small.
        let output = self
            .buffers
            .output()
            .get(..amount)
            .ok_or(Error::ConnectionFailed)?;
        match io::Write::write_all(&mut self.stream, output) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(Error::Timeout(limit.reason))
            },
            Err(error) => Err(error.into()),
        }
    }

    fn await_input(
        &mut self,
        timeout: NextTimeout,
    ) -> Result<bool, Error> {
        let limit = timeout.for_read();
        let deadline = deadline_of(limit);
        loop {
            if self.cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let wait = slice_before(deadline).ok_or(Error::Timeout(limit.reason))?;
            if self.read_timeout != Some(wait) {
                self.stream.set_read_timeout(Some(wait))?;
                self.read_timeout = Some(wait);
            }
            let input = self.buffers.input_append_buf();
            match io::Read::read(&mut self.stream, input) {
                Ok(read) => {
                    self.buffers.input_appended(read);
                    return Ok(read > 0);
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {},
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        // Open when nothing is waiting to be read and the connection is not
        // closed: a read that would block.
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0_u8; 1];
        let open = matches!(
            io::Read::read(&mut self.stream, &mut byte),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        );
        self.stream.set_nonblocking(false).is_ok() && open
    }
}

/// A transport that waits for input in slices of [`SLICE`], checking the
/// request's cancellation between them.
#[derive(Debug)]
pub(crate) struct Watched<T> {
    /// The transport.
    inner: T,
    /// The request's cancellation.
    cancellation: Cancellation,
}

impl<T: Transport> Transport for Watched<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> Result<(), Error> {
        if self.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        // A write that timed out may have sent part of the output, so it is not
        // cut into slices and retried; the requests of a fetcher are small.
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(
        &mut self,
        timeout: NextTimeout,
    ) -> Result<bool, Error> {
        let limit = timeout.for_read();
        let deadline = deadline_of(limit);
        loop {
            if self.cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let wait = slice_before(deadline).ok_or(Error::Timeout(limit.reason))?;
            let slice = NextTimeout {
                after: wait.into(),
                reason: limit.reason,
                per_read: None,
                per_write: None,
            };
            match self.inner.await_input(slice) {
                Err(Error::Timeout(_)) => {},
                outcome => return outcome,
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// Unit tests for the resolver's checks.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{
        io,
        net::{IpAddr, Ipv4Addr, SocketAddr},
    };

    use ureq::{
        config::Config,
        http::Uri,
        unversioned::{resolver::Resolver, transport::NextTimeout},
    };

    use super::{CallingThreadResolver, Pinned, valid_host_name};

    /// A lookup that never finds anything, so a test sees every lookup fail.
    fn no_lookup(_name: &str) -> io::Result<Vec<IpAddr>> {
        Err(io::Error::other("no lookup in this test"))
    }

    /// The addresses that `resolver` gives for `uri`, or `None` when it fails.
    fn resolved(
        resolver: &CallingThreadResolver,
        uri: &str,
    ) -> Option<Vec<SocketAddr>> {
        let uri: Uri = uri.parse().unwrap();
        resolver
            .resolve(&uri, &Config::default(), NextTimeout::default())
            .ok()
            .map(|addresses| addresses.to_vec())
    }

    /// The pinned host and port get the pinned addresses without a lookup; any
    /// other host or port is looked up, and an IP address is taken as written.
    #[test]
    fn a_pinned_host_is_not_looked_up_again() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000);
        let resolver = CallingThreadResolver {
            lookup: no_lookup,
            pinned: Some(Pinned {
                host: "store.invalid".to_owned(),
                port: 9000,
                addresses: vec![address],
            }),
        };
        assert_eq!(
            resolved(&resolver, "http://Store.Invalid:9000/bucket/key"),
            Some(vec![address])
        );
        assert_eq!(resolved(&resolver, "http://store.invalid:9001/"), None);
        assert_eq!(resolved(&resolver, "http://other.invalid:9000/"), None);
        assert_eq!(
            resolved(&resolver, "http://10.1.2.3/"),
            Some(vec!["10.1.2.3:80".parse().unwrap()])
        );
    }

    /// Names that DNS cannot carry are refused before any lookup.
    #[test]
    fn host_names_fit_dns() {
        assert!(valid_host_name("localhost"));
        assert!(valid_host_name("a.example.com."));
        assert!(!valid_host_name(""));
        assert!(!valid_host_name("a..b"));
        assert!(!valid_host_name(
            &std::iter::repeat_n('a', 64).collect::<String>()
        ));
        assert!(!valid_host_name(&["a"; 130].join(".")));
    }
}
