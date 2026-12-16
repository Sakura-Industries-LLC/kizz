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
//! * [`Question`], [`Verdict`], [`Decider`], [`Endpoint`] and [`EndpointFactory`] — the
//!   interface of DNS interception: the question of an intercepted query, what the
//!   command's answering policy decides for it, and the DNS endpoint of one command.
//! * [`fake`] — scripted fake resolver and clock for unit and integration tests, and a
//!   scripted decider and fake endpoints for interception.

mod clock;
mod error;
pub mod fake;
mod host;
mod intercept;
mod lookup;
mod resolv_conf;
mod server;

pub use clock::{Clock, MonotonicClock};
pub use error::LookupError;
pub use host::{HostName, HostNameError};
pub use intercept::{
    AddressRecord, AnsweredAddress, Decider, Endpoint, EndpointFactory, Forwarded, QueryTransport,
    Question, RecordType, RefusalReason, Verdict,
};
pub use lookup::{Addresses, LOOKUP_TIMEOUT, NameLookup};
pub use resolv_conf::nameservers;
pub use server::{DnsServer, DnsServerError, DnsServerProblem, Transport};
