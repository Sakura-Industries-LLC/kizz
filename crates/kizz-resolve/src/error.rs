// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The error of a lookup of one name.

use crate::HostName;

/// Why one resolver gave no address for one name. Each variant names the resolver,
/// by [`crate::NameLookup::name`], for the messages.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LookupError {
    /// The resolver answered that the name has no address.
    #[error("{resolver}: {name} has no address")]
    NotFound {
        /// The name of the resolver.
        resolver: String,
        /// The name that was looked up.
        name: HostName,
    },
    /// The resolver gave no answer within its timeout.
    #[error("{resolver}: the lookup of {name} timed out")]
    TimedOut {
        /// The name of the resolver.
        resolver: String,
        /// The name that was looked up.
        name: HostName,
    },
    /// The resolver failed, or could not be reached.
    #[error("{resolver}: the lookup of {name} failed: {reason}")]
    ServerFailure {
        /// The name of the resolver.
        resolver: String,
        /// The name that was looked up.
        name: HostName,
        /// What went wrong.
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
