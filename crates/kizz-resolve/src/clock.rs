// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The clock of the shared name cache.
//!
//! The cache measures the age of an answer and the expiry of each address with a
//! [`Clock`]: monotonic time since an arbitrary start. Kizz uses [`MonotonicClock`],
//! over [`Instant`]; tests use [`crate::fake::FakeClock`], which they advance, so no
//! test sleeps to make a TTL pass.

use std::{
    fmt::Debug,
    time::{Duration, Instant},
};

/// Monotonic time since an arbitrary start, which never goes back.
pub trait Clock: Send + Sync + Debug {
    /// The time since the clock's start.
    fn now(&self) -> Duration;
}

/// The real clock: the time since it was made, from [`Instant`].
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    /// The start.
    start: Instant,
}

impl MonotonicClock {
    /// A clock that starts now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }
}
