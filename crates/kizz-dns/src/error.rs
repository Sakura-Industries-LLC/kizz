// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Error type for DNS resolver initialization failures.

use kizz_threads::StartError;

/// Failure returned when a DNS resolver cannot be started.
#[derive(Debug, thiserror::Error)]
pub enum DnsError {
    /// Spawning the resolver's worker thread failed.
    #[error("{resolver}: {error}")]
    Thread {
        /// Display name of the resolver.
        resolver: String,
        /// Underlying thread-spawn error.
        error: StartError,
    },
    /// Initializing the runtime, resolver config, or TLS store failed.
    #[error("{resolver}: {reason}")]
    Setup {
        /// Display name of the resolver.
        resolver: String,
        /// Description of the setup failure.
        reason: String,
    },
}

impl DnsError {
    /// Construct a [`DnsError::Setup`] for `resolver`.
    pub(crate) fn setup(
        resolver: &str,
        reason: String,
    ) -> Self {
        Self::Setup {
            resolver: resolver.to_owned(),
            reason,
        }
    }

    /// Display name of the resolver that failed to start.
    #[must_use]
    pub fn resolver(&self) -> &str {
        match self {
            Self::Thread { resolver, .. } | Self::Setup { resolver, .. } => resolver,
        }
    }
}
