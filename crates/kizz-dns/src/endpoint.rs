// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The DNS endpoint of one command, over UDP and TCP, on loopback.
//!
//! [`DnsEndpoints`] is the [`EndpointFactory`] of an invocation. The first time it
//! opens an endpoint it starts one tokio runtime, a current-thread runtime on a
//! thread of its own that [`kizz_threads::spawn`] starts, and a few threads that call
//! the deciders; every endpoint of the invocation shares them. When they cannot
//! start, every endpoint it opens gives no address, so that the tracer refuses the
//! command's DNS calls softly, and [`DnsEndpoints::failure`] says why.
//!
//! A [`DnsEndpoint`] opens one listener for each pair of transport and original
//! server, the first time the tracer asks for it: a UDP socket or a TCP listener on
//! the loopback address of the server's family, on an ephemeral port. It opens at
//! most [`MAX_LISTENERS`]. The call binds the socket at once and returns, since the
//! tracer makes it while the command is stopped.
//!
//! For each query the endpoint asks the decider, on a thread of the deciders, since
//! a decider may look a name up, and then answers, refuses, or forwards the query's
//! bytes to the upstream server over the same transport. A forward waits at most
//! [`FORWARD_TIMEOUT`]; the endpoint reads the response, tells the decider what it
//! held, and only then relays its bytes. No response, or one that does not parse,
//! gives SERVFAIL. A UDP reply is fitted to the size that the query advertised, at
//! most [`MAX_UDP_REPLY`]. A TCP connection carries any number of queries, each
//! with its length, and closes after [`IDLE_TIMEOUT`] without one.
//!
//! A traced command is untrusted, so each endpoint is bounded: at most
//! [`MAX_UDP_IN_FLIGHT`] UDP queries in flight and [`MAX_TCP_CONNECTIONS`] TCP
//! connections at once, over all its listeners, and every TCP reply written within
//! [`WRITE_TIMEOUT`]. The deciders' threads take their calls from one shared
//! queue, so a slow decider holds one thread only, and a decider call that panics
//! gives SERVFAIL. A forwarded response is relayed only when its ID and its
//! question are the query's.
//!
//! Dropping the endpoint ends its tasks, which closes every socket of it. Nothing
//! panics on any input or socket error.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    panic::AssertUnwindSafe,
    sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, mpsc},
    time::Duration,
};

use hickory_proto::{op::Message, rr::DNSClass};
use kizz_resolve::{
    Decider, Endpoint, EndpointFactory, Forwarded, QueryTransport, Question, Verdict,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream, UdpSocket},
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
};

use crate::{
    DnsError,
    wire::{self, ParsedQuery},
};

/// The most listeners, pairs of transport and original server, of one endpoint
/// (Q1). Past it the endpoint gives no address.
pub const MAX_LISTENERS: usize = 64;

/// How long a forward waits for the upstream's response.
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a TCP connection may send nothing before the endpoint closes it.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most UDP queries of one endpoint in flight at once, over all its
/// listeners: 64. A query is in flight from the receipt of its datagram until its
/// task ends. A datagram past it is read and dropped, with no reply and no task,
/// and the client retries.
pub const MAX_UDP_IN_FLIGHT: usize = 64;

/// The most TCP connections of one endpoint at once, over all its listeners: 16.
/// A connection past it is accepted and closed at once, with no task and no read.
/// A place is free again when its connection's task ends.
pub const MAX_TCP_CONNECTIONS: usize = 16;

/// How long the endpoint waits for each TCP reply to be written to the command:
/// 5 seconds. A write that does not complete in that time closes the connection,
/// which frees its place.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest UDP reply of the endpoint, whatever size a query advertises.
pub const MAX_UDP_REPLY: u16 = 4096;

/// The number of threads that call the deciders of an invocation.
const DECIDER_THREADS: usize = 8;

/// How long dropping an endpoint waits for its tasks to end.
const CLOSE_PATIENCE: Duration = Duration::from_secs(2);

/// How long a listener pauses after an error of its socket, so that a lasting
/// error does not spin.
const ERROR_PAUSE: Duration = Duration::from_millis(10);

/// The largest DNS message.
const MAX_MESSAGE: usize = 65_535;

/// The name of the endpoints in messages.
const ENDPOINTS: &str = "the DNS endpoint";

/// The times of the endpoints, and the port of every forward.
#[derive(Clone, Copy, Debug)]
struct Settings {
    /// The port that replaces the port of every forward, if any (Q15).
    upstream_port: Option<u16>,
    /// How long a forward waits.
    forward_timeout: Duration,
    /// How long a TCP connection may send nothing.
    idle_timeout: Duration,
    /// How long a TCP reply may take to be written.
    write_timeout: Duration,
}

/// The [`EndpointFactory`] of an invocation, over real sockets.
#[derive(Debug)]
pub struct DnsEndpoints {
    /// The times and the forward port.
    settings: Settings,
    /// The runtime and the deciders' threads, started by the first open, or why
    /// they could not start.
    shared: OnceLock<Result<Arc<Shared>, String>>,
}

impl Default for DnsEndpoints {
    fn default() -> Self {
        Self::new()
    }
}

impl DnsEndpoints {
    /// A factory that forwards to the port that each verdict names, with
    /// [`FORWARD_TIMEOUT`], [`IDLE_TIMEOUT`] and [`WRITE_TIMEOUT`]. It starts nothing
    /// until the first open.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            settings: Settings {
                upstream_port: None,
                forward_timeout: FORWARD_TIMEOUT,
                idle_timeout: IDLE_TIMEOUT,
                write_timeout: WRITE_TIMEOUT,
            },
            shared: OnceLock::new(),
        }
    }

    /// The factory, forwarding every query to `port` of the upstream address
    /// instead of the verdict's port: the test seam of Q15.
    #[must_use]
    pub const fn with_upstream_port(
        mut self,
        port: u16,
    ) -> Self {
        self.settings.upstream_port = Some(port);
        self
    }

    /// The factory with a forward timeout of `forward` and an idle TCP timeout of
    /// `idle`, for tests.
    #[cfg(feature = "testing")]
    #[must_use]
    pub const fn with_timeouts(
        mut self,
        forward: Duration,
        idle: Duration,
    ) -> Self {
        self.settings.forward_timeout = forward;
        self.settings.idle_timeout = idle;
        self
    }

    /// The factory with a TCP write timeout of `write`, for tests.
    #[cfg(feature = "testing")]
    #[must_use]
    pub const fn with_write_timeout(
        mut self,
        write: Duration,
    ) -> Self {
        self.settings.write_timeout = write;
        self
    }

    /// Why the runtime of the endpoints could not start, once an open tried.
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        self.shared.get()?.as_ref().err().map(String::as_str)
    }

    /// The runtime and the deciders' threads, started the first time.
    fn shared(&self) -> Option<Arc<Shared>> {
        self.shared
            .get_or_init(Shared::start)
            .as_ref()
            .ok()
            .map(Arc::clone)
    }
}

impl EndpointFactory for DnsEndpoints {
    fn open(
        &self,
        decider: Arc<dyn Decider>,
    ) -> Arc<dyn Endpoint> {
        let live = self
            .shared()
            .map(|shared| Live::new(shared, decider, self.settings));
        Arc::new(DnsEndpoint { live })
    }
}

/// The runtime of the endpoints, on its thread, and the deciders' threads.
#[derive(Debug)]
struct Shared {
    /// The runtime, to spawn on and to register sockets with.
    handle: Handle,
    /// The threads that call the deciders.
    deciders: Arc<DeciderPool>,
    /// Dropped to stop the runtime.
    stop: Option<oneshot::Sender<()>>,
    /// The runtime's thread, joined when dropped.
    thread: Option<kizz_threads::JoinHandle<()>>,
}

impl Shared {
    /// Start the runtime's thread and the deciders' threads.
    ///
    /// # Errors
    ///
    /// The reason when the runtime or every decider thread cannot start.
    fn start() -> Result<Arc<Self>, String> {
        let (ready, started) = mpsc::sync_channel(1);
        let (stop, stopped) = oneshot::channel();
        let thread = kizz_threads::spawn(
            "kizz-dns-endpoint",
            "the thread of the DNS endpoints",
            move || run(&ready, stopped),
        )
        .map_err(|error| {
            DnsError::Thread {
                resolver: ENDPOINTS.to_owned(),
                error,
            }
            .to_string()
        })?;
        let mut shared = Self {
            handle: match started.recv() {
                Ok(Ok(handle)) => handle,
                Ok(Err(reason)) => {
                    drop(stop);
                    drop(thread.join());
                    return Err(DnsError::setup(ENDPOINTS, reason).to_string());
                },
                Err(mpsc::RecvError) => {
                    drop(stop);
                    drop(thread.join());
                    return Err(DnsError::setup(
                        ENDPOINTS,
                        "the endpoints' thread stopped while it started".to_owned(),
                    )
                    .to_string());
                },
            },
            deciders: Arc::new(DeciderPool::start()),
            stop: Some(stop),
            thread: Some(thread),
        };
        if shared.deciders.threads == 0 {
            shared.stop_runtime();
            return Err(DnsError::setup(
                ENDPOINTS,
                "could not start a thread of the DNS deciders".to_owned(),
            )
            .to_string());
        }
        Ok(Arc::new(shared))
    }

    /// Stop the runtime, which drops its tasks, and wait for its thread.
    fn stop_runtime(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // A thread that panicked has nothing more to report.
            drop(thread.join());
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop_runtime();
    }
}

/// The work of the runtime's thread: build the runtime, give its handle on
/// `ready`, and run its tasks until `stopped`.
fn run(
    ready: &mpsc::SyncSender<Result<Handle, String>>,
    stopped: oneshot::Receiver<()>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(ready.send(Err(format!("cannot start the endpoints' runtime: {error}"))));
            return;
        },
    };
    if ready.send(Ok(runtime.handle().clone())).is_err() {
        return;
    }
    runtime.block_on(async move {
        // Ends when the sender is dropped.
        drop(stopped.await);
    });
}

/// A call of a decider, run on a thread of the pool.
type Job = Box<dyn FnOnce() + Send>;

/// The jobs that wait for a thread of the deciders.
#[derive(Default)]
struct Jobs {
    /// The jobs, oldest first.
    waiting: VecDeque<Job>,
    /// Set when the pool is dropped: every thread then ends.
    closed: bool,
}

/// The queue that every thread of the deciders takes its jobs from.
#[derive(Default)]
struct JobQueue {
    /// The jobs.
    jobs: Mutex<Jobs>,
    /// Notified when a job is added or the pool closes.
    changed: Condvar,
}

impl std::fmt::Debug for JobQueue {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("JobQueue").finish_non_exhaustive()
    }
}

impl JobQueue {
    /// The next job, waiting for one; `None` once the pool is closed.
    fn next(&self) -> Option<Job> {
        loop {
            // A lock that stays held is tried again; it is never held during a
            // job.
            let Ok(mut jobs) = kizz_threads::lock(&self.jobs, "the jobs of the DNS deciders")
            else {
                continue;
            };
            loop {
                if jobs.closed {
                    return None;
                }
                if let Some(job) = jobs.waiting.pop_front() {
                    return Some(job);
                }
                jobs = self
                    .changed
                    .wait(jobs)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Add `job`; `None` when the queue could not take it.
    fn push(
        &self,
        job: Job,
    ) -> Option<()> {
        let mut jobs = kizz_threads::lock(&self.jobs, "the jobs of the DNS deciders").ok()?;
        if jobs.closed {
            return None;
        }
        jobs.waiting.push_back(job);
        drop(jobs);
        self.changed.notify_one();
        Some(())
    }

    /// Close the queue, which ends every thread and drops the waiting jobs.
    fn close(&self) {
        // The lock is never held during a job, so it is free in time.
        let waiting = kizz_threads::lock(&self.jobs, "the jobs of the DNS deciders")
            .ok()
            .map(|mut jobs| {
                jobs.closed = true;
                std::mem::take(&mut jobs.waiting)
            });
        self.changed.notify_all();
        // Dropped after the lock is released.
        drop(waiting);
    }
}

/// The threads that call the deciders, which may block on a lookup. Every thread
/// takes the next job from one shared queue, so a slow call holds one thread
/// only.
#[derive(Debug)]
struct DeciderPool {
    /// The queue of the jobs.
    queue: Arc<JobQueue>,
    /// The number of threads that started.
    threads: usize,
}

impl DeciderPool {
    /// Start up to [`DECIDER_THREADS`] threads, as many as the system allows.
    fn start() -> Self {
        let queue = Arc::new(JobQueue::default());
        let mut threads = 0_usize;
        for _ in 0..DECIDER_THREADS {
            let jobs = Arc::clone(&queue);
            let started = kizz_threads::spawn(
                "kizz-dns-decider",
                "a thread of the DNS deciders",
                move || {
                    while let Some(job) = jobs.next() {
                        // A call that panics gives no result, and the thread goes
                        // on.
                        drop(std::panic::catch_unwind(AssertUnwindSafe(job)));
                    }
                },
            );
            match started {
                // The thread ends by itself when the queue is closed.
                Ok(thread) => drop(thread),
                Err(_) => break,
            }
            threads = threads.saturating_add(1);
        }
        Self { queue, threads }
    }

    /// The result of `work` on a thread of the pool, or `None` when the thread did
    /// not give one.
    async fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (result, received) = oneshot::channel();
        let job: Job = Box::new(move || drop(result.send(work())));
        self.queue.push(job)?;
        received.await.ok()
    }
}

impl Drop for DeciderPool {
    fn drop(&mut self) {
        self.queue.close();
    }
}

/// What the tasks of one endpoint share.
#[derive(Debug)]
struct Context {
    /// The command's answering policy.
    decider: Arc<dyn Decider>,
    /// The threads that call it.
    deciders: Arc<DeciderPool>,
    /// The times and the forward port.
    settings: Settings,
    /// The places of the UDP queries in flight, [`MAX_UDP_IN_FLIGHT`].
    udp_places: Arc<Semaphore>,
    /// The places of the TCP connections, [`MAX_TCP_CONNECTIONS`].
    tcp_places: Arc<Semaphore>,
}

impl Context {
    /// The decider's verdict on `question`, or `None` when it gave none.
    async fn decide(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: Question,
    ) -> Option<Verdict> {
        let decider = Arc::clone(&self.decider);
        self.deciders
            .call(move || decider.decide(server, transport, &question))
            .await
    }

    /// Tell the decider what the response of `upstream` to `question` held;
    /// `None` when the call did not complete.
    async fn forwarded(
        &self,
        upstream: SocketAddr,
        question: Question,
        answer: Forwarded,
    ) -> Option<()> {
        let decider = Arc::clone(&self.decider);
        self.deciders
            .call(move || decider.forwarded(upstream, &question, &answer))
            .await
    }

    /// The address that a forward to `server` goes to: its port replaced by the
    /// seam's port, if any.
    fn upstream(
        &self,
        server: SocketAddr,
    ) -> SocketAddr {
        self.settings
            .upstream_port
            .map_or(server, |port| SocketAddr::new(server.ip(), port))
    }

    /// Forward the bytes `bytes` of `query` to `upstream` over `transport`, read
    /// the response, tell the decider, and give the response's bytes; `None` when
    /// no usable response came in time, or the response's ID or question is not
    /// the query's.
    async fn relay(
        &self,
        upstream: SocketAddr,
        transport: QueryTransport,
        query: &ParsedQuery,
        bytes: &[u8],
    ) -> Option<Vec<u8>> {
        let upstream = self.upstream(upstream);
        let exchange = async {
            match transport {
                QueryTransport::Udp => forward_udp(upstream, bytes).await,
                QueryTransport::Tcp => forward_tcp(upstream, bytes).await,
            }
        };
        let response = tokio::time::timeout(self.settings.forward_timeout, exchange)
            .await
            .ok()??;
        if !answers(&response, query) {
            return None;
        }
        let answer = wire::read_response(&response).ok()?;
        self.forwarded(upstream, query.question().clone(), answer)
            .await?;
        Some(response)
    }
}

/// Whether the bytes `response` answer `query`: the same ID, and one question
/// with the same name, without regard to ASCII case, the same type and the same
/// class.
fn answers(
    response: &[u8],
    query: &ParsedQuery,
) -> bool {
    let Ok(message) = Message::from_vec(response) else {
        return false;
    };
    let [asked] = message.queries.as_slice() else {
        return false;
    };
    message.metadata.id == query.id()
        // A query that kizz answers has class IN.
        && asked.query_class == DNSClass::IN
        && Question::new(
            &asked.name.to_ascii(),
            kizz_resolve::RecordType(u16::from(asked.query_type)),
        ) == *query.question()
}

/// The endpoint of one command, over real sockets.
#[derive(Debug)]
pub struct DnsEndpoint {
    /// Its listeners and tasks, or `None` when the runtime could not start.
    live: Option<Live>,
}

impl Endpoint for DnsEndpoint {
    fn endpoint(
        &self,
        transport: QueryTransport,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        self.live.as_ref()?.endpoint(transport, server)
    }
}

/// The listeners of an endpoint whose runtime runs.
#[derive(Debug)]
struct Live {
    /// The runtime, kept running while the endpoint lives.
    shared: Arc<Shared>,
    /// What its tasks share.
    context: Arc<Context>,
    /// The address of each listener, by transport and original server.
    listeners: Mutex<BTreeMap<(QueryTransport, SocketAddr), SocketAddr>>,
    /// Dropped to end every task.
    shutdown: Option<watch::Sender<()>>,
    /// Cloned into every task, so that [`Self::finished`] knows when all ended.
    done: Option<mpsc::Sender<()>>,
    /// Disconnected once every task has ended.
    finished: Mutex<mpsc::Receiver<()>>,
}

impl Live {
    /// The listeners of a command that `decider` answers for, on `shared`.
    fn new(
        shared: Arc<Shared>,
        decider: Arc<dyn Decider>,
        settings: Settings,
    ) -> Self {
        let (shutdown, _) = watch::channel(());
        let (done, finished) = mpsc::channel();
        let context = Arc::new(Context {
            decider,
            deciders: Arc::clone(&shared.deciders),
            settings,
            udp_places: Arc::new(Semaphore::new(MAX_UDP_IN_FLIGHT)),
            tcp_places: Arc::new(Semaphore::new(MAX_TCP_CONNECTIONS)),
        });
        Self {
            shared,
            context,
            listeners: Mutex::new(BTreeMap::new()),
            shutdown: Some(shutdown),
            done: Some(done),
            finished: Mutex::new(finished),
        }
    }

    /// The address of the listener for `transport` and `server`, opened the first
    /// time.
    fn endpoint(
        &self,
        transport: QueryTransport,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        let mut listeners =
            kizz_threads::lock(&self.listeners, "the listeners of a DNS endpoint").ok()?;
        if let Some(address) = listeners.get(&(transport, server)) {
            return Some(*address);
        }
        if listeners.len() >= MAX_LISTENERS {
            return None;
        }
        let address = self.listen(transport, server)?;
        listeners.insert((transport, server), address);
        Some(address)
    }

    /// Bind a listener of `server`'s family for `transport`, start its task, and
    /// give its address.
    fn listen(
        &self,
        transport: QueryTransport,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        let loopback = match server.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        let local = SocketAddr::new(loopback, 0);
        let shutdown = self.shutdown.as_ref()?.subscribe();
        let done = self.done.as_ref()?.clone();
        let context = Arc::clone(&self.context);
        let handle = &self.shared.handle;
        // Sockets register with the runtime that is entered.
        let _entered = handle.enter();
        match transport {
            QueryTransport::Udp => {
                let socket = std::net::UdpSocket::bind(local).ok()?;
                socket.set_nonblocking(true).ok()?;
                let address = socket.local_addr().ok()?;
                let socket = UdpSocket::from_std(socket).ok()?;
                let serve = serve_udp(socket, server, context, shutdown.clone(), done.clone());
                drop(handle.spawn(until_closed(shutdown, done, serve)));
                Some(address)
            },
            QueryTransport::Tcp => {
                let listener = std::net::TcpListener::bind(local).ok()?;
                listener.set_nonblocking(true).ok()?;
                let address = listener.local_addr().ok()?;
                let listener = TcpListener::from_std(listener).ok()?;
                let serve = serve_tcp(listener, server, context, shutdown.clone(), done.clone());
                drop(handle.spawn(until_closed(shutdown, done, serve)));
                Some(address)
            },
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        drop(self.done.take());
        let finished = self
            .finished
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        // Disconnected once every task has dropped its sender; the runtime drops
        // a task that it cancels at its next turn.
        finished.recv_timeout(CLOSE_PATIENCE).unwrap_or_default();
    }
}

/// Run `work` until the endpoint's `shutdown` closes, then drop `done`.
async fn until_closed(
    mut shutdown: watch::Receiver<()>,
    done: mpsc::Sender<()>,
    work: impl Future<Output = ()>,
) {
    tokio::select! {
        _closed = shutdown.changed() => {},
        () = work => {},
    }
    drop(done);
}

/// Answer each datagram of `socket`, which listens for the original `server`.
async fn serve_udp(
    socket: UdpSocket,
    server: SocketAddr,
    context: Arc<Context>,
    shutdown: watch::Receiver<()>,
    done: mpsc::Sender<()>,
) {
    let socket = Arc::new(socket);
    let mut buffer = vec![0_u8; MAX_MESSAGE];
    loop {
        let Ok((length, client)) = socket.recv_from(&mut buffer).await else {
            tokio::time::sleep(ERROR_PAUSE).await;
            continue;
        };
        let Some(query) = buffer.get(..length) else {
            continue;
        };
        // Past the bound the datagram is dropped; the client retries.
        let Ok(place) = Arc::clone(&context.udp_places).try_acquire_owned() else {
            continue;
        };
        let reply = answer_udp(
            Arc::clone(&socket),
            client,
            query.to_vec(),
            server,
            Arc::clone(&context),
            place,
        );
        drop(tokio::spawn(until_closed(
            shutdown.clone(),
            done.clone(),
            reply,
        )));
    }
}

/// Answer the datagram `query` of `client`, fitted to its size.
async fn answer_udp(
    socket: Arc<UdpSocket>,
    client: SocketAddr,
    query: Vec<u8>,
    server: SocketAddr,
    context: Arc<Context>,
    place: OwnedSemaphorePermit,
) {
    if let Some((reply, limit)) = respond(&context, server, QueryTransport::Udp, &query).await
        && let Some(reply) = wire::fit_udp(&reply, limit)
    {
        // A client that went away gets nothing.
        drop(socket.send_to(&reply, client).await);
    }
    // The query is no longer in flight.
    drop(place);
}

/// Serve each connection of `listener`, which listens for the original `server`.
async fn serve_tcp(
    listener: TcpListener,
    server: SocketAddr,
    context: Arc<Context>,
    shutdown: watch::Receiver<()>,
    done: mpsc::Sender<()>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(ERROR_PAUSE).await;
            continue;
        };
        // Past the bound the connection is closed at once.
        let Ok(place) = Arc::clone(&context.tcp_places).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let connection = serve_connection(stream, server, Arc::clone(&context), place);
        drop(tokio::spawn(until_closed(
            shutdown.clone(),
            done.clone(),
            connection,
        )));
    }
}

/// Answer each query of `stream` in turn, until it closes, fails, sends nothing
/// for the idle timeout, or does not take a reply within the write timeout. Its
/// `place` is freed when it ends.
async fn serve_connection(
    mut stream: TcpStream,
    server: SocketAddr,
    context: Arc<Context>,
    place: OwnedSemaphorePermit,
) {
    serve_queries(&mut stream, server, &context).await;
    drop(stream);
    drop(place);
}

/// Answer each query of `stream` in turn, until it ends.
async fn serve_queries(
    stream: &mut TcpStream,
    server: SocketAddr,
    context: &Context,
) {
    loop {
        let Ok(Some(query)) =
            tokio::time::timeout(context.settings.idle_timeout, read_message(stream)).await
        else {
            return;
        };
        let Some((reply, _)) = respond(context, server, QueryTransport::Tcp, &query).await else {
            continue;
        };
        let Some(framed) = wire::frame(&reply) else {
            return;
        };
        let written =
            tokio::time::timeout(context.settings.write_timeout, stream.write_all(&framed)).await;
        if !matches!(written, Ok(Ok(()))) {
            return;
        }
    }
}

/// The next message of `stream`, after its two-byte length; `None` at its end or
/// on an error.
async fn read_message(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut length = [0_u8; 2];
    stream.read_exact(&mut length).await.ok()?;
    let mut message = vec![0_u8; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut message).await.ok()?;
    Some(message)
}

/// The reply to the bytes `bytes`, which the command sent over `transport` to the
/// original `server`, and the largest UDP reply that the query accepts; `None`
/// when no reply is sent.
async fn respond(
    context: &Context,
    server: SocketAddr,
    transport: QueryTransport,
    bytes: &[u8],
) -> Option<(Vec<u8>, u16)> {
    let query = match wire::parse_query(bytes) {
        Ok(query) => query,
        Err(failure) => {
            return failure
                .reply()
                .map(|reply| (reply.to_vec(), wire::PLAIN_UDP_SIZE));
        },
    };
    let limit = query.udp_size().min(MAX_UDP_REPLY);
    let question = query.question().clone();
    let reply = match context.decide(server, transport, question).await {
        Some(Verdict::Answer(addresses)) => wire::answer(&query, &addresses),
        Some(Verdict::Refuse(_)) => wire::refused(&query),
        Some(Verdict::Forward(upstream)) => {
            match context.relay(upstream, transport, &query, bytes).await {
                Some(response) => Ok(response),
                None => wire::server_failure(&query),
            }
        },
        None => wire::server_failure(&query),
    };
    reply.ok().map(|reply| (reply, limit))
}

/// The response of `upstream` to the datagram `query`, with the query's ID.
async fn forward_udp(
    upstream: SocketAddr,
    query: &[u8],
) -> Option<Vec<u8>> {
    let local = match upstream.ip() {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = UdpSocket::bind(local).await.ok()?;
    socket.connect(upstream).await.ok()?;
    socket.send(query).await.ok()?;
    let id = query.get(..2)?;
    let mut buffer = vec![0_u8; MAX_MESSAGE];
    loop {
        let length = socket.recv(&mut buffer).await.ok()?;
        let response = buffer.get(..length)?;
        if response.get(..2) == Some(id) {
            return Some(response.to_vec());
        }
    }
}

/// The response of `upstream` to `query`, over a TCP connection of its own.
async fn forward_tcp(
    upstream: SocketAddr,
    query: &[u8],
) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(upstream).await.ok()?;
    stream.write_all(&wire::frame(query)?).await.ok()?;
    read_message(&mut stream).await
}
