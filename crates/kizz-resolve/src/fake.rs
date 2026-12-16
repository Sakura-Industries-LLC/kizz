// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! A scripted fake resolver for the tests of kizz's crates.
//!
//! [`FakeLookup`] answers each name from its script, logs every call, can fail as a
//! whole, and can hold its lookups until the test releases them, so a test can see
//! two requests for the same name share one lookup in flight. Each answer has a
//! TTL, and a name can have a sequence of answers, so that a later lookup gives other
//! addresses, as a rotating record does.
//!
//! [`FakeClock`] is a [`Clock`] that stands still until a test advances it.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{Addresses, Clock, HostName, LookupError, NameLookup};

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
    /// How many lookups asked for each name so far.
    asked: BTreeMap<HostName, usize>,
}

/// One scripted answer for a name.
type Scripted = Result<Addresses, FakeFailure>;

/// A scripted resolver.
///
/// A name with neither an answer nor a failure in the script is
/// [`LookupError::NotFound`]. A name with a sequence of answers gets the first for
/// its first lookup, the second for its second, and so on; the last answer repeats.
#[derive(Debug)]
pub struct FakeLookup {
    /// The name of the resolver in messages.
    name: String,
    /// The sequence of answers for each scripted name, never empty.
    answers: BTreeMap<HostName, Vec<Scripted>>,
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

    /// Answer every lookup of `name` with `addresses`, each with the TTL `ttl`. An
    /// empty set answers [`LookupError::NotFound`].
    #[must_use]
    pub fn answer(
        mut self,
        name: &HostName,
        addresses: impl IntoIterator<Item = IpAddr>,
        ttl: Duration,
    ) -> Self {
        self.answers
            .insert(name.clone(), vec![scripted(addresses, ttl)]);
        self
    }

    /// Answer the next lookup of `name` after those already scripted with
    /// `addresses`, each with the TTL `ttl`. An empty set answers
    /// [`LookupError::NotFound`].
    #[must_use]
    pub fn then_answer(
        mut self,
        name: &HostName,
        addresses: impl IntoIterator<Item = IpAddr>,
        ttl: Duration,
    ) -> Self {
        self.answers
            .entry(name.clone())
            .or_default()
            .push(scripted(addresses, ttl));
        self
    }

    /// Fail every lookup of `name` with `failure`.
    #[must_use]
    pub fn fail_name(
        mut self,
        name: &HostName,
        failure: FakeFailure,
    ) -> Self {
        self.answers.insert(name.clone(), vec![Err(failure)]);
        self
    }

    /// Fail the next lookup of `name` after those already scripted with `failure`.
    #[must_use]
    pub fn then_fail(
        mut self,
        name: &HostName,
        failure: FakeFailure,
    ) -> Self {
        self.answers
            .entry(name.clone())
            .or_default()
            .push(Err(failure));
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
    ) -> Vec<Result<Addresses, LookupError>> {
        let mut turns = vec![0_usize; names.len()];
        if let Some(mut state) = self.state() {
            state.calls.push(names.to_vec());
            for (name, turn) in names.iter().zip(&mut turns) {
                let asked = state.asked.entry(name.clone()).or_default();
                *turn = *asked;
                *asked = asked.saturating_add(1);
            }
        }
        if !self.pass_gate() {
            return names
                .iter()
                .map(|name| Err(self.error(name, &FakeFailure::TimedOut)))
                .collect();
        }
        names
            .iter()
            .zip(turns)
            .map(|(name, turn)| {
                if let Some(failure) = &self.failure {
                    return Err(self.error(name, failure));
                }
                let answer = self
                    .answers
                    .get(name)
                    .and_then(|sequence| sequence.get(turn).or_else(|| sequence.last()));
                match answer {
                    Some(Ok(addresses)) => Ok(addresses.clone()),
                    Some(Err(failure)) => Err(self.error(name, failure)),
                    None => Err(self.error(name, &FakeFailure::NotFound)),
                }
            })
            .collect()
    }
}

/// The scripted answer of `addresses`, each with `ttl`: not found when empty.
fn scripted(
    addresses: impl IntoIterator<Item = IpAddr>,
    ttl: Duration,
) -> Scripted {
    let addresses: BTreeSet<IpAddr> = addresses.into_iter().collect();
    if addresses.is_empty() {
        Err(FakeFailure::NotFound)
    } else {
        Ok(addresses
            .into_iter()
            .map(|address| (address, ttl))
            .collect())
    }
}

/// A clock that stands still until a test advances it. It starts at zero.
#[derive(Debug, Default)]
pub struct FakeClock {
    /// The time since the start, in nanoseconds.
    nanos: AtomicU64,
}

impl FakeClock {
    /// A clock at zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Move the clock forward by `by`.
    pub fn advance(
        &self,
        by: Duration,
    ) {
        let by = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        self.nanos.fetch_add(by, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::SeqCst))
    }
}
