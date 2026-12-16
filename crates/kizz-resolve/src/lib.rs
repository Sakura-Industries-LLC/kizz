// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz name lookup interface.
//!
//! Kizz resolves the host names of a step's network allow-list itself, before the
//! step's command starts. This crate holds the parts of that feature that need no
//! network: it opens no socket and depends on no DNS library.
//!
//! * [`HostName`] is a validated, lower-case host name.
//! * [`NameLookup`] is the contract of one resolver: the system resolver, or one server
//!   that `--dns-server` names. It gives each address with the TTL of its record, as
//!   [`Addresses`]. [`LookupError`] is its error for one name.
//! * [`Clock`] is the monotonic clock of the shared name cache; [`MonotonicClock`] is the
//!   real one.
//! * [`DnsServer`] is the spec of an extra DNS server,
//!   `[udp:|tcp:|dot:|doh:]IP[:port][#tls-name]`, with [`DnsServer::parse`] for one spec
//!   and [`DnsServer::parse_list`] for a comma list.
//! * [`nameservers`] reads the `nameserver` lines of a `resolv.conf` text.
//! * [`fake`] holds a scripted fake resolver and a fake clock for the tests of kizz's
//!   crates.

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
