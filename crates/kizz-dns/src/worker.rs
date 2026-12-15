// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The thread of a resolver, which runs its tokio runtime.
//!
//! The runtime is a current-thread runtime on the resolver's own thread, which
//! [`kizz_threads::spawn`] starts, so it starts no thread of its own: no worker and no
//! blocking pool, whose starts would panic when the system refuses a thread. A failure
//! to build the runtime or the resolver is reported back to [`Worker::start`] as a
//! [`DnsError`]. Each lookup runs as a task of the runtime; a task that panicked in
//! the library is answered as a server failure, since the runtime catches the panic.
//!
//! Each address comes with the TTL of its A or AAAA record as hickory gives it. For an
//! answer that hickory serves from its own cache, that is the time left: hickory
//! lowers the TTLs of a cached answer by the whole seconds since it was received, and
//! serves it only until the smallest TTL of its records has passed. For a name of
//! `/etc/hosts`, it is hickory's fixed TTL of those records, one day.

use std::{
    fmt,
    sync::{Arc, mpsc},
    time::Duration,
};

use hickory_resolver::{
    TokioResolver,
    config::{ResolverConfig, ResolverOpts},
    net::{NetError, runtime::TokioRuntimeProvider},
};
use kizz_resolve::{Addresses, DnsServer, HostName, LookupError};
use rustls::{ClientConfig, pki_types::CertificateDer};
use tokio::{sync::mpsc as channel, task::JoinSet};

use crate::{DnsError, config};

/// How much longer than its timeout the caller of a lookup waits for the answer of
/// the resolver's thread, before it answers that every name timed out.
const GRACE: Duration = Duration::from_millis(250);

/// The answer for one name.
type Answer = Result<Addresses, LookupError>;

/// What a resolver's thread needs to build its resolver.
pub(crate) struct Setup {
    /// The nameservers.
    config: ResolverConfig,
    /// The options, as kizz uses them.
    options: ResolverOpts,
    /// The TLS of the encrypted transports, if any.
    tls: Option<ClientConfig>,
    /// The time that a batch of names takes at most.
    timeout: Duration,
}

impl Setup {
    /// The setup of the system resolver, with `/etc/hosts`.
    pub(crate) fn system(timeout: Duration) -> Self {
        let (config, options) = config::system();
        Self {
            config,
            options: config::options(options, timeout, true),
            tls: None,
            timeout,
        }
    }

    /// The setup of a system resolver of the `resolv.conf` text `text`, whose
    /// nameservers are asked at `port`, without `/etc/hosts`.
    ///
    /// # Errors
    ///
    /// The reason when `text` names no nameserver.
    #[cfg(feature = "testing")]
    pub(crate) fn system_text(
        text: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<Self, String> {
        let (config, options) = config::system_text(text, port)?;
        Ok(Self {
            config,
            options: config::options(options, timeout, false),
            tls: None,
            timeout,
        })
    }

    /// The setup of the extra DNS server `server`, whose TLS, if any, trusts `roots`.
    ///
    /// # Errors
    ///
    /// The reason when its TLS cannot be set up.
    pub(crate) fn server(
        server: &DnsServer,
        roots: Vec<CertificateDer<'static>>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let tls = if server.transport().uses_tls() {
            Some(config::tls_config(roots)?)
        } else {
            None
        };
        Ok(Self {
            config: ResolverConfig::from_name_servers(vec![config::name_server(server)]),
            options: config::options(ResolverOpts::default(), timeout, false),
            tls,
            timeout,
        })
    }

    /// The resolver of the setup. It must be built on the runtime that runs it.
    ///
    /// # Errors
    ///
    /// The reason when hickory refuses the configuration.
    fn build(self) -> Result<TokioResolver, String> {
        let mut builder =
            TokioResolver::builder_with_config(self.config, TokioRuntimeProvider::default())
                .with_options(self.options);
        // Without a configuration of its own, hickory would trust no certificate: the
        // crate builds it without `webpki-roots`.
        builder = builder.with_tls_config(
            self.tls
                .map_or_else(|| config::tls_config(Vec::new()), Ok)?,
        );
        builder
            .build()
            .map_err(|error| format!("cannot set up the resolver: {error}"))
    }
}

/// A batch of names, and where its answers go.
struct Batch {
    /// The names, in order.
    names: Vec<HostName>,
    /// Where the answers go, one for each name, in order.
    reply: mpsc::SyncSender<Vec<Answer>>,
}

/// The thread of a resolver, and the way to give it batches.
pub(crate) struct Worker {
    /// The batches to the thread; dropped first, to end its loop.
    requests: Option<channel::UnboundedSender<Batch>>,
    /// The thread, joined when the worker is dropped.
    thread: Option<kizz_threads::JoinHandle<()>>,
    /// The time that a batch of names takes at most.
    timeout: Duration,
}

impl fmt::Debug for Worker {
    fn fmt(
        &self,
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        formatter
            .debug_struct("Worker")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Worker {
    /// Start the thread of the resolver `name` of `setup`, and wait until its runtime
    /// and resolver are built.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when the thread cannot start, or the runtime or the resolver
    /// cannot be built.
    pub(crate) fn start(
        name: &str,
        setup: Setup,
    ) -> Result<Self, DnsError> {
        let timeout = setup.timeout;
        let (requests, batches) = channel::unbounded_channel();
        let (ready, started) = mpsc::sync_channel(1);
        let resolver_name: Arc<str> = Arc::from(name);
        let thread = kizz_threads::spawn("kizz-dns", "the thread of a DNS resolver", move || {
            run(setup, resolver_name, batches, &ready);
        })
        .map_err(|error| {
            DnsError::Thread {
                resolver: name.to_owned(),
                error,
            }
        })?;
        let mut worker = Self {
            requests: Some(requests),
            thread: Some(thread),
            timeout,
        };
        match started.recv() {
            Ok(Ok(())) => Ok(worker),
            Ok(Err(reason)) => {
                worker.stop();
                Err(DnsError::setup(name, reason))
            },
            Err(mpsc::RecvError) => {
                worker.stop();
                Err(DnsError::setup(
                    name,
                    "the resolver's thread stopped while it started".to_owned(),
                ))
            },
        }
    }

    /// The time that a batch of names takes at most.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Look `names` up on the thread, for the resolver `resolver`, and wait at most
    /// the timeout and [`GRACE`] for the answers.
    pub(crate) fn lookup(
        &self,
        resolver: &str,
        names: &[HostName],
    ) -> Vec<Answer> {
        if names.is_empty() {
            return Vec::new();
        }
        let (reply, answers) = mpsc::sync_channel(1);
        let batch = Batch {
            names: names.to_vec(),
            reply,
        };
        let sent = self
            .requests
            .as_ref()
            .is_some_and(|requests| requests.send(batch).is_ok());
        if !sent {
            return failures(resolver, names, "the resolver's thread has stopped");
        }
        match answers.recv_timeout(self.timeout.saturating_add(GRACE)) {
            Ok(answers) if answers.len() == names.len() => answers,
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                failures(
                    resolver,
                    names,
                    "the resolver's thread stopped during the lookup",
                )
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                names
                    .iter()
                    .map(|name| {
                        Err(LookupError::TimedOut {
                            resolver: resolver.to_owned(),
                            name: name.clone(),
                        })
                    })
                    .collect()
            },
        }
    }

    /// End the thread's loop and wait for the thread.
    fn stop(&mut self) {
        drop(self.requests.take());
        if let Some(thread) = self.thread.take() {
            // A thread that panicked has nothing more to report.
            drop(thread.join());
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A server failure with `reason` for each of `names`.
fn failures(
    resolver: &str,
    names: &[HostName],
    reason: &str,
) -> Vec<Answer> {
    names
        .iter()
        .map(|name| {
            Err(LookupError::ServerFailure {
                resolver: resolver.to_owned(),
                name: name.clone(),
                reason: reason.to_owned(),
            })
        })
        .collect()
}

/// The work of the resolver's thread: build the runtime and the resolver, say so on
/// `ready`, then answer each batch of `batches` in a task of its own until the worker
/// drops its sender.
fn run(
    setup: Setup,
    resolver_name: Arc<str>,
    mut batches: channel::UnboundedReceiver<Batch>,
    ready: &mpsc::SyncSender<Result<(), String>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(ready.send(Err(format!("cannot start the resolver's runtime: {error}"))));
            return;
        },
    };
    let timeout = setup.timeout;
    runtime.block_on(async move {
        let resolver = match setup.build() {
            Ok(resolver) => Arc::new(resolver),
            Err(reason) => {
                drop(ready.send(Err(reason)));
                return;
            },
        };
        if ready.send(Ok(())).is_err() {
            return;
        }
        let mut batches_in_flight = JoinSet::new();
        while let Some(batch) = batches.recv().await {
            batches_in_flight.spawn(answer(
                batch,
                Arc::clone(&resolver),
                Arc::clone(&resolver_name),
                timeout,
            ));
            // Forget the batches that are done, so the set does not grow.
            while batches_in_flight.try_join_next().is_some() {}
        }
    });
}

/// Answer `batch` with `resolver`, the names concurrently, each within `timeout`.
async fn answer(
    batch: Batch,
    resolver: Arc<TokioResolver>,
    resolver_name: Arc<str>,
    timeout: Duration,
) {
    let mut lookups = JoinSet::new();
    for (index, name) in batch.names.iter().enumerate() {
        let resolver = Arc::clone(&resolver);
        let resolver_name = Arc::clone(&resolver_name);
        let name = name.clone();
        lookups.spawn(async move {
            let answer = lookup(&resolver, &resolver_name, &name, timeout).await;
            (index, answer)
        });
    }
    let mut answers: Vec<Option<Answer>> = batch.names.iter().map(|_| None).collect();
    while let Some(done) = lookups.join_next().await {
        // A lookup that panicked in the library leaves its slot empty.
        if let Ok((index, answer)) = done
            && let Some(slot) = answers.get_mut(index)
        {
            *slot = Some(answer);
        }
    }
    let answers = answers
        .into_iter()
        .zip(&batch.names)
        .map(|(answer, name)| {
            answer.unwrap_or_else(|| {
                Err(LookupError::ServerFailure {
                    resolver: resolver_name.to_string(),
                    name: name.clone(),
                    reason: "the lookup stopped unexpectedly".to_owned(),
                })
            })
        })
        .collect();
    // A caller that gave up waiting has dropped its receiver.
    drop(batch.reply.send(answers));
}

/// Look `name` up with `resolver`, A and AAAA records together, within `timeout`.
async fn lookup(
    resolver: &TokioResolver,
    resolver_name: &str,
    name: &HostName,
    timeout: Duration,
) -> Answer {
    let resolver_name = resolver_name.to_owned();
    match tokio::time::timeout(timeout, resolver.lookup_ip(name.as_ref())).await {
        Err(_elapsed) => {
            Err(LookupError::TimedOut {
                resolver: resolver_name,
                name: name.clone(),
            })
        },
        Ok(Ok(found)) => {
            let mut addresses = Addresses::new();
            for record in found.as_lookup().answers() {
                if let Some(address) = record.data.ip_addr() {
                    let ttl = Duration::from_secs(u64::from(record.ttl));
                    let kept = addresses.entry(address).or_insert(ttl);
                    *kept = (*kept).max(ttl);
                }
            }
            if addresses.is_empty() {
                Err(LookupError::NotFound {
                    resolver: resolver_name,
                    name: name.clone(),
                })
            } else {
                Ok(addresses)
            }
        },
        Ok(Err(error)) => Err(lookup_error(resolver_name, name, &error)),
    }
}

/// The [`LookupError`] of the hickory error `error` for `name`.
fn lookup_error(
    resolver: String,
    name: &HostName,
    error: &NetError,
) -> LookupError {
    if error.is_no_records_found() {
        LookupError::NotFound {
            resolver,
            name: name.clone(),
        }
    } else if matches!(error, NetError::Timeout) {
        LookupError::TimedOut {
            resolver,
            name: name.clone(),
        }
    } else {
        LookupError::ServerFailure {
            resolver,
            name: name.clone(),
            reason: error.to_string(),
        }
    }
}
