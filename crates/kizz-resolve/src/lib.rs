// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Name-lookup types and contracts for kizz's network allow-lists.
//!
//! Kizz resolves hostnames in a step's `network` allow-list before starting the
//! command. This crate contains the pure, offline pieces of that subsystem: it
//! does not open sockets or depend on a DNS client library.
//!
//! * [`HostName`] — validated, lower-case hostname.
//! * [`NameLookup`] — trait for a single resolver (the system resolver or an extra
//!   `--dns-server`), returning IP addresses with record TTLs as [`Addresses`] or a
//!   [`LookupError`].
//! * [`Clock`] — monotonic clock trait for the in-memory name cache, with
//!   [`MonotonicClock`] as the production implementation.
//! * [`DnsServer`] — parser for extra DNS server specs
//!   (`[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`), via [`DnsServer::parse`] and
//!   [`DnsServer::parse_list`].
//! * [`nameservers`] — extracts `nameserver` addresses from `resolv.conf` text.
//! * [`fake`] — scripted fake resolver and clock for unit and integration tests.

mod clock;
mod error;
pub mod fake;
mod host;
mod lookup;
mod resolv_conf;
mod server;

pub use clock::{Clock, MonotonicClock};
pub use error::LookupError;
pub use host::{HostName, HostNameError};
pub use lookup::{Addresses, LOOKUP_TIMEOUT, NameLookup};
pub use resolv_conf::nameservers;
pub use server::{DnsServer, DnsServerError, DnsServerProblem, Transport};
