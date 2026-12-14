// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The error of a resolver that cannot start.

use kizz_threads::StartError;

/// Why a resolver could not start. Each variant names the resolver.
#[derive(Debug, thiserror::Error)]
pub enum DnsError {
    /// The system refused the resolver's thread. The message holds the system's
    /// error, so the error has no source of its own.
    #[error("{resolver}: {error}")]
    Thread {
        /// The name of the resolver.
        resolver: String,
        /// The error of the start.
        error: StartError,
    },
    /// The resolver's runtime, configuration or TLS could not be set up.
    #[error("{resolver}: {reason}")]
    Setup {
        /// The name of the resolver.
        resolver: String,
        /// What went wrong.
        reason: String,
    },
}

impl DnsError {
    /// The setup error of the resolver `resolver`.
    pub(crate) fn setup(
        resolver: &str,
        reason: String,
    ) -> Self {
        Self::Setup {
            resolver: resolver.to_owned(),
            reason,
        }
    }

    /// The name of the resolver that could not start.
    #[must_use]
    pub fn resolver(&self) -> &str {
        match self {
            Self::Thread { resolver, .. } | Self::Setup { resolver, .. } => resolver,
        }
    }
}
