// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! DNS hostname resolution backed by `hickory-resolver`.
//!
//! [`DnsLookup`] implements [`kizz_resolve::NameLookup`] for a single resolver:
//!
//! * [`DnsLookup::system`] uses `/etc/resolv.conf` and `/etc/hosts`.
//! * [`DnsLookup::server`] queries an extra `--dns-server` over plain DNS (UDP with TCP
//!   fallback), UDP-only, TCP-only, DNS over TLS (`DoT`), or DNS over HTTPS (`DoH` at
//!   `/dns-query`).
//!
//! TLS uses `rustls` with `aws-lc-rs` (matching the HTTP fetcher; `ring` is not
//! built). Trusted roots come from `SSL_CERT_FILE` / `SSL_CERT_DIR` when set in
//! the caller's environment, or the system trust store otherwise. Server
//! certificates are verified against the server IP unless `#tls-name` is given.
//!
//! Each resolver owns a single-threaded Tokio runtime spawned via
//! [`kizz_threads::spawn`], returning [`DnsError`] rather than panicking if
//! thread creation fails, without spawning additional worker threads. A batch
//! lookup resolves A and AAAA records concurrently within
//! [`kizz_resolve::LOOKUP_TIMEOUT`], returning remaining TTLs from hickory's
//! cache (or 24 hours for `/etc/hosts` entries).
//!
//! [`DnsLookup::system_at`] creates a system resolver from explicit
//! `resolv.conf` text and a custom port without reading `/etc/hosts` (used by
//! debug builds for test overrides). The `testing` feature additionally exposes
//! `DnsLookup::system_with` and `DnsLookup::server_with` for unit tests with
//! custom certificates and timeouts; the `kizz` binary does not enable it.
//!
//! [`wire`] reads and builds the DNS messages of the interception endpoint,
//! with `hickory-proto`. [`DnsEndpoints`] opens the [`DnsEndpoint`] of each traced
//! command: its UDP and TCP listeners on loopback, on the endpoints' runtime.

mod config;
pub mod endpoint;
mod error;
pub mod wire;
mod worker;

use std::{collections::BTreeMap, time::Duration};

pub use endpoint::{DnsEndpoint, DnsEndpoints};
pub use error::DnsError;
use kizz_resolve::{Addresses, DnsServer, HostName, LOOKUP_TIMEOUT, LookupError, NameLookup};
use worker::{Setup, Worker};

/// The name of the system resolver in messages.
pub const SYSTEM_RESOLVER: &str = "system resolver";

/// One resolver that looks names up through DNS.
///
/// Dropping it stops its thread and aborts any lookup still in flight, which is
/// possible only after its caller gave up waiting; it does not wait for them.
#[derive(Debug)]
pub struct DnsLookup {
    /// The name of the resolver in messages.
    name: String,
    /// The thread that runs the lookups.
    worker: Worker,
}

impl DnsLookup {
    /// Create the system resolver from `/etc/resolv.conf` and `/etc/hosts`.
    ///
    /// If `/etc/resolv.conf` is missing, unreadable, or contains no nameservers,
    /// the resolver answers only from `/etc/hosts` and fails all other lookups.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError`] if the worker thread or runtime fails to start.
    pub fn system() -> Result<Self, DnsError> {
        Self::start(SYSTEM_RESOLVER.to_owned(), Setup::system(LOOKUP_TIMEOUT))
    }

    /// The extra DNS server `server`, whose TLS, if any, trusts the certificates that
    /// the variables `SSL_CERT_FILE` and `SSL_CERT_DIR` of `environment` name, or else
    /// those of the system trust store. Its name in messages is its spec.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when the resolver's thread or runtime cannot start, or its TLS
    /// cannot be set up.
    pub fn server(
        server: &DnsServer,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, DnsError> {
        let name = server.to_string();
        let roots = if server.transport().uses_tls() {
            config::load_certificates(&config::certificate_sources(environment))
        } else {
            Vec::new()
        };
        let setup = Setup::server(server, roots, LOOKUP_TIMEOUT)
            .map_err(|reason| DnsError::setup(&name, reason))?;
        Self::start(name, setup)
    }

    /// A system resolver configured by the `resolv.conf` text `resolv_conf`, whose
    /// nameservers are asked at `port`, without `/etc/hosts`: for tests, which must
    /// not read the real system configuration nor bind port 53.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when `resolv_conf` names no nameserver, or the resolver's thread
    /// or runtime cannot start.
    pub fn system_at(
        resolv_conf: &str,
        port: u16,
    ) -> Result<Self, DnsError> {
        let setup = Setup::system_text(resolv_conf, port, LOOKUP_TIMEOUT)
            .map_err(|reason| DnsError::setup(SYSTEM_RESOLVER, reason))?;
        Self::start(SYSTEM_RESOLVER.to_owned(), setup)
    }

    /// A system resolver configured by the `resolv.conf` text `resolv_conf`, whose
    /// nameservers are asked at `port`, without `/etc/hosts`, with the timeout
    /// `timeout`: for the crate's tests. Only the feature `testing` offers it.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when `resolv_conf` names no nameserver, or the resolver's thread
    /// or runtime cannot start.
    #[cfg(feature = "testing")]
    pub fn system_with(
        resolv_conf: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<Self, DnsError> {
        let setup = Setup::system_text(resolv_conf, port, timeout)
            .map_err(|reason| DnsError::setup(SYSTEM_RESOLVER, reason))?;
        Self::start(SYSTEM_RESOLVER.to_owned(), setup)
    }

    /// The extra DNS server `server`, whose TLS trusts the PEM certificates of
    /// `roots_pem` only, with the timeout `timeout`: for the crate's tests. Only the
    /// feature `testing` offers it.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when the resolver's thread or runtime cannot start, or its TLS
    /// cannot be set up.
    #[cfg(feature = "testing")]
    pub fn server_with(
        server: &DnsServer,
        roots_pem: &[u8],
        timeout: Duration,
    ) -> Result<Self, DnsError> {
        let name = server.to_string();
        let setup = Setup::server(server, config::pem_certificates(roots_pem), timeout)
            .map_err(|reason| DnsError::setup(&name, reason))?;
        Self::start(name, setup)
    }

    /// Spawn the resolver worker thread for `name` with `setup`.
    fn start(
        name: String,
        setup: Setup,
    ) -> Result<Self, DnsError> {
        let worker = Worker::start(&name, setup)?;
        Ok(Self { name, worker })
    }

    /// Maximum duration allowed for a single lookup batch.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.worker.timeout()
    }
}

impl NameLookup for DnsLookup {
    fn name(&self) -> &str {
        &self.name
    }

    fn lookup(
        &self,
        names: &[HostName],
    ) -> Vec<Result<Addresses, LookupError>> {
        self.worker.lookup(&self.name, names)
    }
}
