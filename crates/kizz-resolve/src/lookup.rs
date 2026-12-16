// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The resolver contract.

use std::{collections::BTreeMap, net::IpAddr, time::Duration};

use crate::{HostName, LookupError};

/// Maximum time a resolver may spend on a single batch of hostnames.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolved IP addresses for one hostname, mapped to each record's raw TTL
/// (before any minimum-TTL floor). Duplicate addresses keep the longer TTL.
pub type Addresses = BTreeMap<IpAddr, Duration>;

/// A single DNS resolver (either the system resolver or an extra `--dns-server`).
///
/// The shared name cache queries all configured resolvers concurrently on
/// separate threads and merges the union of their results.
pub trait NameLookup: Send + Sync {
    /// Display name of this resolver for diagnostics (for example,
    /// `system resolver` or `doh:1.1.1.1`).
    fn name(&self) -> &str;

    /// Resolve both A and AAAA records for every hostname in `names`.
    ///
    /// Blocks until complete or [`LOOKUP_TIMEOUT`] elapses. Returns one entry
    /// per input hostname in the same order: either a non-empty [`Addresses`]
    /// map or the [`LookupError`] explaining why resolution failed.
    fn lookup(
        &self,
        names: &[HostName],
    ) -> Vec<Result<Addresses, LookupError>>;
}
