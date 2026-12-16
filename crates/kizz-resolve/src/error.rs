// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Error type for single-hostname lookups.

use crate::HostName;

/// Failure returned when a resolver cannot resolve a hostname.
///
/// Each variant carries the resolver's display name (from
/// [`crate::NameLookup::name`]) for diagnostic messages.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LookupError {
    /// The resolver reported that the hostname has no address records.
    #[error("{resolver}: {name} has no address")]
    NotFound {
        /// Display name of the resolver.
        resolver: String,
        /// Hostname that was queried.
        name: HostName,
    },
    /// The resolver did not respond before timing out.
    #[error("{resolver}: the lookup of {name} timed out")]
    TimedOut {
        /// Display name of the resolver.
        resolver: String,
        /// Hostname that was queried.
        name: HostName,
    },
    /// The resolver returned an error or could not be reached.
    #[error("{resolver}: the lookup of {name} failed: {reason}")]
    ServerFailure {
        /// Display name of the resolver.
        resolver: String,
        /// Hostname that was queried.
        name: HostName,
        /// Underlying failure details.
        reason: String,
    },
}

impl LookupError {
    /// The name of the resolver that failed.
    #[must_use]
    pub fn resolver(&self) -> &str {
        match self {
            Self::NotFound { resolver, .. }
            | Self::TimedOut { resolver, .. }
            | Self::ServerFailure { resolver, .. } => resolver,
        }
    }

    /// The name that was looked up.
    #[must_use]
    pub fn name(&self) -> &HostName {
        match self {
            Self::NotFound { name, .. }
            | Self::TimedOut { name, .. }
            | Self::ServerFailure { name, .. } => name,
        }
    }
}
