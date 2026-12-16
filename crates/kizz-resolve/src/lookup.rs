// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The resolver contract.

use std::{collections::BTreeMap, net::IpAddr, time::Duration};

use crate::{HostName, LookupError};

/// The time a resolver may take for one batch of names.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// The addresses of one name, each with the TTL of its record as the resolver gave
/// it, before any floor. An address that two records of one answer give keeps the longer
/// TTL.
pub type Addresses = BTreeMap<IpAddr, Duration>;

/// One resolver: the system resolver, or one extra DNS server.
///
/// The shared name cache asks every resolver in parallel, each on a thread of its
/// own, and merges the union of their answers.
pub trait NameLookup: Send + Sync {
    /// The name of the resolver in messages, such as `system resolver` or
    /// `doh:1.1.1.1`.
    fn name(&self) -> &str;

    /// Look up every name of `names`, A and AAAA records together.
    ///
    /// Blocks, and returns within [`LOOKUP_TIMEOUT`]. The answer holds one entry for
    /// each name, in the order of `names`: the addresses of the name, each with the
    /// TTL of its record, never empty, or the reason the resolver has none.
    fn lookup(
        &self,
        names: &[HostName],
    ) -> Vec<Result<Addresses, LookupError>>;
}
