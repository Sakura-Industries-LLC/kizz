// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz name lookup through DNS, with `hickory-resolver`.
//!
//! [`DnsLookup`] implements [`kizz_resolve::NameLookup`] for one resolver:
//!
//! * [`DnsLookup::system`] is the system resolver: the nameservers and options of
//!   `/etc/resolv.conf`, and the names of `/etc/hosts`.
//! * [`DnsLookup::server`] is one extra server that `--dns-server` names, plain DNS (UDP,
//!   and TCP when an answer is truncated), UDP only, TCP only, DNS over TLS or DNS over
//!   HTTPS at `/dns-query`.
//!
//! TLS goes through `rustls` with the cryptography of `aws-lc-rs`, which the HTTP
//! fetcher uses too; `ring` is not built. The trusted certificates are those of
//! `SSL_CERT_FILE` and `SSL_CERT_DIR` when either is set in the environment that
//! kizz was given, and otherwise those of the system trust store. A server's
//! certificate is verified against its IP address unless the spec names a host with
//! `#tls-name`.
//!
//! Each resolver runs a tokio runtime with one thread, its own, which
//! [`kizz_threads::spawn`] starts: a start that fails is a [`DnsError`], never a
//! panic, and the runtime starts no other thread. A lookup asks for A and AAAA
//! records together and runs the names of a batch concurrently on that runtime,
//! within [`kizz_resolve::LOOKUP_TIMEOUT`]. Each address comes with the TTL of its
//! record as hickory gives it: the time left for an answer from hickory's own cache,
//! and one day for a name of `/etc/hosts`.
//!
//! [`DnsLookup::system_at`] is a system resolver of a given resolver configuration
//! and port, without `/etc/hosts`: the `kizz` binary uses it only in its debug
//! builds, for the developer variable with which its end-to-end tests replace the
//! system configuration. The feature `testing` opens `DnsLookup::system_with` and
//! `DnsLookup::server_with`, with which the crate's own tests give a resolver
//! configuration and a port, the trusted certificates and the timeout, so that no
//! test reads the real system configuration. The `kizz` binary never enables it.

mod config;
mod error;
mod worker;

use std::{collections::BTreeMap, time::Duration};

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
    /// The system resolver: the nameservers and options of `/etc/resolv.conf` and the
    /// names of `/etc/hosts`.
    ///
    /// A `resolv.conf` that is missing, unreadable or names no nameserver leaves a
    /// resolver that answers from `/etc/hosts` only, and fails every other name.
    ///
    /// # Errors
    ///
    /// A [`DnsError`] when the resolver's thread or runtime cannot start.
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

    /// Start the resolver `name` of `setup` on its own thread.
    fn start(
        name: String,
        setup: Setup,
    ) -> Result<Self, DnsError> {
        let worker = Worker::start(&name, setup)?;
        Ok(Self { name, worker })
    }

    /// The time that the resolver takes at most for a batch of names.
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
