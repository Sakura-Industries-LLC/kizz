// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! A scripted fake resolver for the tests of kizz's crates.
//!
//! [`FakeLookup`] answers each name from its script, logs every call, can fail as a
//! whole, and can hold its lookups until the test releases them, so a test can see
//! two requests for the same name share one lookup in flight.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use crate::{HostName, LookupError, NameLookup};

/// How long a held lookup waits for [`FakeLookup::release`] before it gives up and
/// answers [`LookupError::TimedOut`] for every name, so a broken test cannot hang.
pub const HOLD_LIMIT: Duration = Duration::from_secs(60);

/// A failure of the fake, for one name or for the whole resolver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FakeFailure {
    /// [`LookupError::NotFound`].
    NotFound,
    /// [`LookupError::TimedOut`].
    TimedOut,
    /// [`LookupError::ServerFailure`] with this reason.
    ServerFailure(String),
}

/// The mutable state of a [`FakeLookup`].
#[derive(Debug, Default)]
struct State {
    /// The names of every call, in the order of the calls.
    calls: Vec<Vec<HostName>>,
    /// Whether lookups wait for a release.
    held: bool,
    /// How many lookups are waiting for a release now.
    waiting: usize,
}

/// A scripted resolver.
///
/// A name with neither an answer nor a failure in the script is
/// [`LookupError::NotFound`].
#[derive(Debug)]
pub struct FakeLookup {
    /// The name of the resolver in messages.
    name: String,
    /// The answer for each scripted name.
    answers: BTreeMap<HostName, Result<BTreeSet<IpAddr>, FakeFailure>>,
    /// The failure of every name, when the whole resolver fails.
    failure: Option<FakeFailure>,
    /// The call log and the gate.
    state: Mutex<State>,
    /// Wakes held lookups on a release, and tests waiting for held lookups.
    changed: Condvar,
}

impl FakeLookup {
    /// A resolver named `name` with an empty script.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            answers: BTreeMap::new(),
            failure: None,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }

    /// Answer `name` with `addresses`. An empty set answers
    /// [`LookupError::NotFound`].
    #[must_use]
    pub fn answer(
        mut self,
        name: &HostName,
        addresses: impl IntoIterator<Item = IpAddr>,
    ) -> Self {
        let addresses: BTreeSet<IpAddr> = addresses.into_iter().collect();
        let answer = if addresses.is_empty() {
            Err(FakeFailure::NotFound)
        } else {
            Ok(addresses)
        };
        self.answers.insert(name.clone(), answer);
        self
    }

    /// Fail the lookups of `name` with `failure`.
    #[must_use]
    pub fn fail_name(
        mut self,
        name: &HostName,
        failure: FakeFailure,
    ) -> Self {
        self.answers.insert(name.clone(), Err(failure));
        self
    }

    /// Fail every lookup with `failure`, whatever the script says.
    #[must_use]
    pub fn fail(
        mut self,
        failure: FakeFailure,
    ) -> Self {
        self.failure = Some(failure);
        self
    }

    /// The names of every call so far, in the order of the calls.
    #[must_use]
    pub fn calls(&self) -> Vec<Vec<HostName>> {
        self.state()
            .map_or_else(Vec::new, |state| state.calls.clone())
    }

    /// Make every later lookup wait, after it is logged, until [`Self::release`].
    pub fn hold(&self) {
        if let Some(mut state) = self.state() {
            state.held = true;
        }
    }

    /// Let every held lookup, and every later one, go on.
    pub fn release(&self) {
        if let Some(mut state) = self.state() {
            state.held = false;
        }
        self.changed.notify_all();
    }

    /// How many lookups are held now.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.state().map_or(0, |state| state.waiting)
    }

    /// Wait until at least `count` lookups are held, at most `patience`; whether they
    /// are.
    #[must_use]
    pub fn wait_for_waiting(
        &self,
        count: usize,
        patience: Duration,
    ) -> bool {
        let deadline = Instant::now().checked_add(patience);
        let Some(mut state) = self.state() else {
            return false;
        };
        while state.waiting < count {
            let left = deadline.map_or(patience, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// The state, locked, or `None` when the lock stays held too long.
    fn state(&self) -> Option<MutexGuard<'_, State>> {
        kizz_threads::lock(&self.state, "the fake resolver's state").ok()
    }

    /// Wait while the lookups are held, at most [`HOLD_LIMIT`]; whether they were
    /// released in time.
    fn pass_gate(&self) -> bool {
        let deadline = Instant::now().checked_add(HOLD_LIMIT);
        let Some(mut state) = self.state() else {
            return false;
        };
        if !state.held {
            return true;
        }
        state.waiting = state.waiting.saturating_add(1);
        self.changed.notify_all();
        while state.held {
            let left = deadline.map_or(HOLD_LIMIT, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.waiting = state.waiting.saturating_sub(1);
        !state.held
    }

    /// The error of `failure` for `name`.
    fn error(
        &self,
        name: &HostName,
        failure: &FakeFailure,
    ) -> LookupError {
        let resolver = self.name.clone();
        let name = name.clone();
        match failure {
            FakeFailure::NotFound => LookupError::NotFound { resolver, name },
            FakeFailure::TimedOut => LookupError::TimedOut { resolver, name },
            FakeFailure::ServerFailure(reason) => {
                LookupError::ServerFailure {
                    resolver,
                    name,
                    reason: reason.clone(),
                }
            },
        }
    }
}

impl NameLookup for FakeLookup {
    fn name(&self) -> &str {
        &self.name
    }

    fn lookup(
        &self,
        names: &[HostName],
    ) -> Vec<Result<BTreeSet<IpAddr>, LookupError>> {
        if let Some(mut state) = self.state() {
            state.calls.push(names.to_vec());
        }
        if !self.pass_gate() {
            return names
                .iter()
                .map(|name| Err(self.error(name, &FakeFailure::TimedOut)))
                .collect();
        }
        names
            .iter()
            .map(|name| {
                if let Some(failure) = &self.failure {
                    return Err(self.error(name, failure));
                }
                match self.answers.get(name) {
                    Some(Ok(addresses)) => Ok(addresses.clone()),
                    Some(Err(failure)) => Err(self.error(name, failure)),
                    None => Err(self.error(name, &FakeFailure::NotFound)),
                }
            })
            .collect()
    }
}
