// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Per-invocation in-memory DNS name cache.
//!
//! A single [`NameCache`] is shared across every step of a `kizz build` or
//! `kizz run`. It acts purely as a lookup table (it does not grant network
//! access by itself): for each hostname referenced in a step's `network`
//! allow-list, it stores either the resolved IP addresses with individual
//! expiry timestamps, or an unresolved marker along with each resolver's error.
//!
//! Entries are TTL-aware with a minimum floor of [`TTL_FLOOR`]. Each address
//! expires after `max(record_ttl, TTL_FLOOR)` from the lookup that returned it;
//! repeated lookups extend an address's expiry to the later timestamp. A cached
//! answer is considered fresh until half of its shortest floored TTL has
//! elapsed, measured by an injectable [`Clock`].
//!
//! [`NameCache::warm`] skips IP literals and fresh entries, queries all
//! configured resolvers concurrently (one thread per resolver, bounded by
//! [`WARM_TIMEOUT`]), and merges the union of their responses. Previously
//! resolved addresses remain valid until their own expiry, so a refetch that
//! returns no addresses preserves unexpired entries (with a [`TTL_FLOOR`]
//! refresh interval). A hostname becomes unresolved only when it has no
//! unexpired addresses and the latest lookup fails across all resolvers; it
//! remains unresolved for the rest of the invocation.
//!
//! Concurrent callers requesting a hostname whose lookup is already in flight
//! wait for the existing request rather than issuing duplicate queries. Lookups
//! are triggered strictly on demand via [`NameCache::warm`] with no background
//! threads, no locks held across network I/O, and no on-disk persistence.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc},
    time::{Duration, Instant},
};

use kizz_resolve::{
    Addresses, Clock, HostName, HostNameError, LOOKUP_TIMEOUT, LookupError, MonotonicClock,
    NameLookup,
};
use kizz_threads::LockError;

use crate::network::RuleHost;

/// How long [`NameCache::warm`] waits for the resolvers once their threads have
/// started: the timeout of a resolver for one batch, and as long again for the
/// threads to answer.
pub const WARM_TIMEOUT: Duration = LOOKUP_TIMEOUT.saturating_mul(2);

/// The least TTL of every address: a shorter TTL, zero included, counts as this.
pub const TTL_FLOOR: Duration = Duration::from_secs(30);

/// How long a caller waits for a lookup that another caller started: longer than a
/// lookup's thread starts, with their retries, and [`WARM_TIMEOUT`] together.
const FLIGHT_PATIENCE: Duration = Duration::from_secs(120);

/// The name of the threads that ask the resolvers.
const THREAD_NAME: &str = "kizz-names";

/// The answer of one resolver: for each name, in order, its addresses or the reason
/// the resolver has none.
type Answer = Vec<Result<Addresses, LookupError>>;

/// The merged answer of every resolver for one name: each address with its longest
/// TTL after the floor, and the reason of each resolver that gave none.
#[derive(Debug, Default)]
struct Merged {
    /// Each address and its TTL, after the floor.
    addresses: BTreeMap<IpAddr, Duration>,
    /// The reasons of the resolvers that gave no address.
    failures: Vec<LookupError>,
}

/// The addresses of a resolved name.
#[derive(Debug, Clone)]
struct Known {
    /// Each address and the time on the cache's clock at which it expires.
    addresses: BTreeMap<IpAddr, Duration>,
    /// When the latest lookup of the name started, on the cache's clock.
    fetched: Duration,
    /// The age limit of the latest answer: half its smallest TTL, after the floor.
    limit: Duration,
}

impl Known {
    /// The addresses that have not expired at `now`.
    fn live(
        &self,
        now: Duration,
    ) -> BTreeSet<IpAddr> {
        self.addresses
            .iter()
            .filter(|(_, expiry)| **expiry > now)
            .map(|(address, _)| *address)
            .collect()
    }

    /// Whether the name must be looked up again at `now`: its latest answer has
    /// reached its age limit, or it has no unexpired address left.
    fn due(
        &self,
        now: Duration,
    ) -> bool {
        now.saturating_sub(self.fetched) >= self.limit || self.live(now).is_empty()
    }
}

/// What the cache knows of one name.
#[derive(Debug, Clone)]
enum Entry {
    /// A caller is looking the name up now; what the cache knew before, if anything.
    InFlight(Option<Known>),
    /// The name has addresses.
    Resolved(Known),
    /// No resolver gave an address and none is left; the reason of each resolver.
    Unresolved(Vec<LookupError>),
}

impl Entry {
    /// The entry of a name whose lookup started at `fetched` and gave `fresh`, after
    /// what the cache knew before, `previous`, at `now`: the new addresses are added,
    /// an address given again takes the later expiry, and expired addresses are
    /// dropped. A name left with no address is unresolved.
    fn settle(
        previous: Option<Known>,
        fresh: Merged,
        fetched: Duration,
        now: Duration,
    ) -> Self {
        let mut addresses = previous.map_or_default(|known| known.addresses);
        let smallest = fresh.addresses.values().copied().min();
        for (address, ttl) in fresh.addresses {
            let expiry = fetched.saturating_add(ttl);
            let kept = addresses.entry(address).or_insert(expiry);
            *kept = (*kept).max(expiry);
        }
        addresses.retain(|_, expiry| *expiry > now);
        if addresses.is_empty() {
            return Self::Unresolved(fresh.failures);
        }
        Self::Resolved(Known {
            addresses,
            fetched,
            limit: smallest
                .unwrap_or(TTL_FLOOR)
                .checked_div(2)
                .unwrap_or_default(),
        })
    }
}

/// The entries and the count of callers that wait for a lookup in flight.
#[derive(Debug, Default)]
struct State {
    /// The entry of each name asked for so far.
    entries: BTreeMap<HostName, Entry>,
    /// How many callers wait for another caller's lookup now.
    waiting: usize,
}

/// Why [`NameCache::warm`] could not finish.
#[derive(Debug, thiserror::Error)]
pub enum NameCacheError {
    /// A name of a rule is not a host name that a resolver can look up.
    #[error("`{name}` cannot be looked up: {source}")]
    InvalidName {
        /// The name as the rule gave it.
        name: String,
        /// Why it is not a host name.
        source: HostNameError,
    },
    /// The cache's state stayed locked too long.
    #[error(transparent)]
    Lock(#[from] LockError),
    /// Another caller's lookup of a name did not finish in time.
    #[error("the lookup of {0} that another step started did not finish in time")]
    FlightTimedOut(HostName),
}

/// The resolvers of an invocation, which the engine asks for the first time a step
/// needs a name looked up, so an invocation without names starts no resolver.
pub trait NameLookups: Sync {
    /// The resolvers, in the order of their messages. A resolver that could not
    /// start is given as one that answers every name with its failure, so the others
    /// still serve.
    fn lookups(&self) -> Vec<Arc<dyn NameLookup>>;

    /// The clock of the cache: a [`MonotonicClock`] that starts now, unless a test
    /// gives its own.
    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(MonotonicClock::new())
    }
}

/// Resolvers with a clock that the caller chose, as tests give them.
#[derive(Clone)]
pub struct ClockedLookups {
    /// The resolvers.
    pub lookups: Vec<Arc<dyn NameLookup>>,
    /// The clock.
    pub clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for ClockedLookups {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let names: Vec<&str> = self
            .lookups
            .iter()
            .map(|resolver| resolver.name())
            .collect();
        f.debug_struct("ClockedLookups")
            .field("lookups", &names)
            .field("clock", &self.clock)
            .finish()
    }
}

impl NameLookups for ClockedLookups {
    fn lookups(&self) -> Vec<Arc<dyn NameLookup>> {
        self.lookups.clone()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }
}

/// A fixed set of resolvers, as tests give them.
impl NameLookups for Vec<Arc<dyn NameLookup>> {
    fn lookups(&self) -> Vec<Arc<dyn NameLookup>> {
        self.clone()
    }
}

/// The shared name cache of one invocation.
pub struct NameCache {
    /// The resolvers, in the order of their messages.
    resolvers: Vec<Arc<dyn NameLookup>>,
    /// The clock of the ages and expiries.
    clock: Arc<dyn Clock>,
    /// The entries.
    state: Mutex<State>,
    /// Wakes callers that wait for a lookup in flight when one finishes.
    finished: Condvar,
}

impl std::fmt::Debug for NameCache {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let names: Vec<&str> = self
            .resolvers
            .iter()
            .map(|resolver| resolver.name())
            .collect();
        f.debug_struct("NameCache")
            .field("resolvers", &names)
            .finish_non_exhaustive()
    }
}

impl NameCache {
    /// An empty cache that asks `resolvers` and measures time with `clock`.
    #[must_use]
    pub fn new(
        resolvers: Vec<Arc<dyn NameLookup>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            resolvers,
            clock,
            state: Mutex::new(State::default()),
            finished: Condvar::new(),
        }
    }

    /// Make sure that every name of `hosts` is in the cache with a fresh enough
    /// answer, and return those that are unresolved, now or earlier in the
    /// invocation, in order and once each.
    ///
    /// IP literals are skipped. Names that are missing, or whose latest answer has
    /// reached its age limit, are asked of every resolver in parallel; names that
    /// another caller is looking up are waited for.
    ///
    /// # Errors
    ///
    /// A [`NameCacheError`] when a name is not a host name, when the state stays
    /// locked, or when another caller's lookup does not finish in time.
    pub fn warm<'h>(
        &self,
        hosts: impl IntoIterator<Item = &'h RuleHost>,
    ) -> Result<Vec<HostName>, NameCacheError> {
        self.warm_within(hosts, FLIGHT_PATIENCE)
    }

    /// [`Self::warm`], waiting at most `patience` for a lookup that another caller
    /// started. A lookup of the caller's own is bounded by [`WARM_TIMEOUT`] as
    /// always, so the whole call waits for resolvers at most about [`WARM_TIMEOUT`]
    /// and `patience` together.
    ///
    /// # Errors
    ///
    /// As [`Self::warm`]; [`NameCacheError::FlightTimedOut`] once `patience` has
    /// passed.
    pub fn warm_within<'h>(
        &self,
        hosts: impl IntoIterator<Item = &'h RuleHost>,
        patience: Duration,
    ) -> Result<Vec<HostName>, NameCacheError> {
        let mut names = BTreeSet::new();
        for host in hosts {
            if let RuleHost::Name(text) = host {
                let name = HostName::new(text).map_err(|source| {
                    NameCacheError::InvalidName {
                        name: text.clone(),
                        source,
                    }
                })?;
                names.insert(name);
            }
        }
        let (mine, theirs) = self.claim(&names)?;
        if !mine.is_empty() {
            let flight = Flight {
                cache: self,
                names: mine,
                fetched: self.clock.now(),
                done: false,
            };
            let merged = self.ask(&flight.names);
            flight.finish(merged);
        }
        self.wait_for(&theirs, patience)?;
        let state = self.state()?;
        Ok(names
            .into_iter()
            .filter(|name| matches!(state.entries.get(name), Some(Entry::Unresolved(_))))
            .collect())
    }

    /// The names of the resolvers, in order, as messages name them.
    #[must_use]
    pub fn resolver_names(&self) -> Vec<&str> {
        self.resolvers
            .iter()
            .map(|resolver| resolver.name())
            .collect()
    }

    /// The addresses of `name` that have not expired at the clock's present time,
    /// the union of all its unexpired answers; `None` when it has none: it is
    /// unresolved, its addresses expired, it was never asked for, or its first
    /// lookup is still in flight.
    #[must_use]
    pub fn addresses(
        &self,
        name: &HostName,
    ) -> Option<BTreeSet<IpAddr>> {
        let now = self.clock.now();
        let live = match self.state().ok()?.entries.get(name)? {
            Entry::Resolved(known) | Entry::InFlight(Some(known)) => known.live(now),
            Entry::InFlight(None) | Entry::Unresolved(_) => return None,
        };
        (!live.is_empty()).then_some(live)
    }

    /// The addresses of `name` that have not expired at the clock's present time,
    /// as [`Self::addresses`] gives them, each with the time left until it expires;
    /// `None` when it has none.
    #[must_use]
    pub fn time_left(
        &self,
        name: &HostName,
    ) -> Option<BTreeMap<IpAddr, Duration>> {
        let now = self.clock.now();
        let left: BTreeMap<IpAddr, Duration> = match self.state().ok()?.entries.get(name)? {
            Entry::Resolved(known) | Entry::InFlight(Some(known)) => {
                known
                    .addresses
                    .iter()
                    .filter(|(_, expiry)| **expiry > now)
                    .map(|(address, expiry)| (*address, expiry.saturating_sub(now)))
                    .collect()
            },
            Entry::InFlight(None) | Entry::Unresolved(_) => return None,
        };
        (!left.is_empty()).then_some(left)
    }

    /// The reason that each resolver gave no address for `name`, when it is
    /// unresolved; empty otherwise.
    #[must_use]
    pub fn failures(
        &self,
        name: &HostName,
    ) -> Vec<LookupError> {
        match self
            .state()
            .ok()
            .and_then(|state| state.entries.get(name).cloned())
        {
            Some(Entry::Unresolved(failures)) => failures,
            _ => Vec::new(),
        }
    }

    /// The state, locked.
    fn state(&self) -> Result<MutexGuard<'_, State>, LockError> {
        kizz_threads::lock(&self.state, "the name cache")
    }

    /// Mark the names of `names` that are missing, or due for a refetch, as in
    /// flight for the caller, and return them, with the names that another caller is
    /// looking up.
    fn claim(
        &self,
        names: &BTreeSet<HostName>,
    ) -> Result<(Vec<HostName>, Vec<HostName>), LockError> {
        let now = self.clock.now();
        let mut state = self.state()?;
        let mut mine = Vec::new();
        let mut theirs = Vec::new();
        for name in names {
            let previous = match state.entries.get(name) {
                None => None,
                Some(Entry::Resolved(known)) if known.due(now) => Some(known.clone()),
                Some(Entry::InFlight(_)) => {
                    theirs.push(name.clone());
                    continue;
                },
                Some(Entry::Resolved(_) | Entry::Unresolved(_)) => continue,
            };
            state
                .entries
                .insert(name.clone(), Entry::InFlight(previous));
            mine.push(name.clone());
        }
        Ok((mine, theirs))
    }

    /// Wait until no name of `names` is in flight any more, at most `patience`.
    fn wait_for(
        &self,
        names: &[HostName],
        patience: Duration,
    ) -> Result<(), NameCacheError> {
        if names.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now().checked_add(patience);
        let mut state = self.state()?;
        state.waiting = state.waiting.saturating_add(1);
        let result = loop {
            let pending = names
                .iter()
                .find(|name| matches!(state.entries.get(*name), Some(Entry::InFlight(_))));
            let Some(pending) = pending.cloned() else {
                break Ok(());
            };
            let left = deadline.map_or(patience, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                break Err(NameCacheError::FlightTimedOut(pending));
            }
            state = self
                .finished
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        state.waiting = state.waiting.saturating_sub(1);
        result
    }

    /// Ask every resolver for `names`, each on a thread of its own, and merge their
    /// answers for each name.
    fn ask(
        &self,
        names: &[HostName],
    ) -> Vec<Merged> {
        let mut answers: Vec<Option<Answer>> = vec![None; self.resolvers.len()];
        let (sender, receiver) = mpsc::channel();
        let mut started = 0_usize;
        for (index, resolver) in self.resolvers.iter().enumerate() {
            let resolver = Arc::clone(resolver);
            let batch = names.to_vec();
            let sender = sender.clone();
            let start =
                kizz_threads::spawn(THREAD_NAME, "the thread of a name lookup", move || {
                    let answer = resolver.lookup(&batch);
                    // The receiver is gone only when the cache stopped waiting.
                    drop(sender.send((index, answer)));
                });
            match start {
                Ok(_handle) => started = started.saturating_add(1),
                Err(error) => {
                    let reason = error.to_string();
                    if let Some(slot) = answers.get_mut(index) {
                        *slot = Some(failed(&resolver_name(self, index), names, &reason));
                    }
                },
            }
        }
        drop(sender);
        let deadline = Instant::now().checked_add(WARM_TIMEOUT);
        for _ in 0..started {
            let left = deadline.map_or(WARM_TIMEOUT, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            let Ok((index, answer)) = receiver.recv_timeout(left) else {
                break;
            };
            if let Some(slot) = answers.get_mut(index) {
                *slot = Some(answer);
            }
        }
        let mut entries: Vec<Merged> = names.iter().map(|_| Merged::default()).collect();
        for (index, answer) in answers.into_iter().enumerate() {
            let resolver = resolver_name(self, index);
            for (position, (name, entry)) in names.iter().zip(entries.iter_mut()).enumerate() {
                match answer.as_ref().and_then(|answer| answer.get(position)) {
                    Some(Ok(addresses)) => {
                        for (address, ttl) in addresses {
                            let ttl = (*ttl).max(TTL_FLOOR);
                            let kept = entry.addresses.entry(*address).or_insert(ttl);
                            *kept = (*kept).max(ttl);
                        }
                    },
                    Some(Err(failure)) => entry.failures.push(failure.clone()),
                    None if answer.is_some() => {
                        entry.failures.push(LookupError::ServerFailure {
                            resolver: resolver.clone(),
                            name: name.clone(),
                            reason: "the resolver gave no answer for the name".to_owned(),
                        });
                    },
                    None => {
                        entry.failures.push(LookupError::TimedOut {
                            resolver: resolver.clone(),
                            name: name.clone(),
                        });
                    },
                }
            }
        }
        entries
    }

    /// How many callers wait for another caller's lookup now.
    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.state().map_or(0, |state| state.waiting)
    }
}

/// The name of the resolver at `index`.
fn resolver_name(
    cache: &NameCache,
    index: usize,
) -> String {
    cache
        .resolvers
        .get(index)
        .map_or_else(String::new, |resolver| resolver.name().to_owned())
}

/// The answer of a resolver that could not be asked, for each name of `names`.
fn failed(
    resolver: &str,
    names: &[HostName],
    reason: &str,
) -> Answer {
    names
        .iter()
        .map(|name| {
            Err(LookupError::ServerFailure {
                resolver: resolver.to_owned(),
                name: name.clone(),
                reason: reason.to_owned(),
            })
        })
        .collect()
}

/// The names that one caller is looking up. Its entries leave the in-flight state
/// whatever happens: when it is dropped before [`Flight::finish`], they keep their
/// unexpired addresses or become unresolved, so no other caller waits for them
/// forever.
struct Flight<'c> {
    /// The cache.
    cache: &'c NameCache,
    /// The names, in the order of the lookups.
    names: Vec<HostName>,
    /// When the lookup started, on the cache's clock.
    fetched: Duration,
    /// Whether the entries are written.
    done: bool,
}

impl Flight<'_> {
    /// Merge `merged`, one answer for each name, into the entries, and wake the
    /// callers that wait.
    fn finish(
        mut self,
        merged: Vec<Merged>,
    ) {
        self.write(merged);
    }

    /// Merge `merged` into what the cache knew before the lookup, in place of the
    /// in-flight entries, and wake the callers that wait. A name without an answer
    /// counts as one that no resolver answered.
    fn write(
        &mut self,
        merged: Vec<Merged>,
    ) {
        self.done = true;
        let mut merged = merged.into_iter();
        let now = self.cache.clock.now();
        if let Ok(mut state) = self.cache.state() {
            for name in &self.names {
                let previous = match state.entries.remove(name) {
                    Some(Entry::InFlight(previous)) => previous,
                    _ => None,
                };
                let fresh = merged.next().unwrap_or_default();
                let entry = Entry::settle(previous, fresh, self.fetched, now);
                state.entries.insert(name.clone(), entry);
            }
        }
        self.cache.finished.notify_all();
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.write(Vec::new());
        }
    }
}

/// Unit tests of the cache, with the fake resolver and the fake clock.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::assert_is_empty,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{
        collections::BTreeSet,
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        sync::Arc,
        time::{Duration, Instant},
    };

    use kizz_resolve::{
        HostName, LookupError, NameLookup,
        fake::{FakeClock, FakeFailure, FakeLookup},
    };
    use kizz_threads::testing::{Failure, fail_starts_named};

    use super::{NameCache, THREAD_NAME, TTL_FLOOR};
    use crate::network::{NetworkPolicy, NetworkRule, RuleHost};

    /// The TTL of the answers of the tests that do not look at it.
    const TTL: Duration = Duration::from_secs(300);

    /// `seconds` seconds.
    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// The host name of `text`.
    fn name(text: &str) -> HostName {
        HostName::new(text).unwrap()
    }

    /// The rule host of the name `text`.
    fn host(text: &str) -> RuleHost {
        RuleHost::Name(text.to_owned())
    }

    /// The IPv4 address `10.0.0.n`.
    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
    }

    /// A cache over `resolvers`, with a fake clock that never moves.
    fn cache(resolvers: &[&Arc<FakeLookup>]) -> NameCache {
        timed(resolvers, &Arc::new(FakeClock::new()))
    }

    /// A cache over `resolvers` with the clock `clock`.
    fn timed(
        resolvers: &[&Arc<FakeLookup>],
        clock: &Arc<FakeClock>,
    ) -> NameCache {
        NameCache::new(
            resolvers
                .iter()
                .map(|resolver| -> Arc<dyn NameLookup> { Arc::<FakeLookup>::clone(resolver) })
                .collect(),
            Arc::<FakeClock>::clone(clock),
        )
    }

    /// The addresses `10.0.0.n` of each `n` of `numbers`.
    fn ips(numbers: &[u8]) -> BTreeSet<IpAddr> {
        numbers.iter().map(|n| ip(*n)).collect()
    }

    /// How many times `resolver` was asked for `text`.
    fn asked(
        resolver: &FakeLookup,
        text: &str,
    ) -> usize {
        resolver
            .calls()
            .iter()
            .flatten()
            .filter(|asked| **asked == name(text))
            .count()
    }

    /// A name is asked of each resolver once, across two calls of `warm`.
    #[test]
    fn asks_each_resolver_once() {
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], TTL));
        let two = Arc::new(FakeLookup::new("two").answer(&name("dogs.com"), [ip(1)], TTL));
        let cache = cache(&[&one, &two]);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert!(
            cache
                .warm(&[host("dogs.com"), host("Dogs.COM.")])
                .unwrap()
                .is_empty()
        );
        assert_eq!(asked(&one, "dogs.com"), 1);
        assert_eq!(asked(&two, "dogs.com"), 1);
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(1)].into()));
    }

    /// Each unexpired address comes with the time left until it expires, which
    /// shrinks as the clock moves; an expired address and an unknown or
    /// unresolved name give none.
    #[test]
    fn gives_the_time_left_of_each_address() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(
            FakeLookup::new("one")
                .answer(&name("dogs.com"), [ip(1)], secs(100))
                .answer(&name("cats.com"), [ip(2)], secs(300)),
        );
        let two = Arc::new(FakeLookup::new("two").answer(&name("cats.com"), [ip(3)], secs(40)));
        let cache = timed(&[&one, &two], &clock);
        assert!(cache.time_left(&name("dogs.com")).is_none());
        assert!(
            cache
                .warm(&[host("dogs.com"), host("cats.com")])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            cache.time_left(&name("dogs.com")),
            Some([(ip(1), secs(100))].into())
        );
        clock.advance(secs(10));
        assert_eq!(
            cache.time_left(&name("cats.com")),
            Some([(ip(2), secs(290)), (ip(3), secs(30))].into())
        );
        clock.advance(secs(30));
        assert_eq!(
            cache.time_left(&name("cats.com")),
            Some([(ip(2), secs(260))].into())
        );
        clock.advance(secs(60));
        assert!(cache.time_left(&name("dogs.com")).is_none());
        assert!(cache.time_left(&name("birds.com")).is_none());
    }

    /// A caller waits for another caller's lookup no longer than its patience.
    #[test]
    fn waits_for_another_lookup_within_its_patience() {
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], TTL));
        let cache = cache(&[&one]);
        one.hold();
        std::thread::scope(|scope| {
            let first = kizz_threads::spawn_scoped(scope, "kizz-test", "the first caller", || {
                cache.warm(&[host("dogs.com")])
            })
            .unwrap();
            assert!(one.wait_for_waiting(1, secs(30)));
            let started = Instant::now();
            let waited = cache.warm_within(&[host("dogs.com")], Duration::from_millis(50));
            assert!(matches!(
                waited,
                Err(super::NameCacheError::FlightTimedOut(timed_out))
                    if timed_out == name("dogs.com")
            ));
            assert!(started.elapsed() < secs(30));
            one.release();
            assert!(first.join().unwrap().unwrap().is_empty());
        });
        assert_eq!(one.calls(), vec![vec![name("dogs.com")]]);
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(1)].into()));
    }

    /// Missing names go to every resolver in one batch, and the answers merge into
    /// their union.
    #[test]
    fn merges_the_union() {
        let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let one = Arc::new(
            FakeLookup::new("one")
                .answer(&name("dogs.com"), [ip(1)], TTL)
                .answer(&name("cats.com"), [ip(3)], TTL),
        );
        let two = Arc::new(FakeLookup::new("two").answer(&name("dogs.com"), [ip(2), v6], TTL));
        let cache = cache(&[&one, &two]);
        assert!(
            cache
                .warm(&[host("dogs.com"), host("cats.com")])
                .unwrap()
                .is_empty()
        );
        assert_eq!(one.calls(), vec![vec![name("cats.com"), name("dogs.com")]]);
        assert_eq!(two.calls(), one.calls());
        assert_eq!(
            cache.addresses(&name("dogs.com")),
            Some([ip(1), ip(2), v6].into())
        );
        assert_eq!(cache.addresses(&name("cats.com")), Some([ip(3)].into()));
    }

    /// One resolver failing, or answering not found, leaves the name resolved with
    /// the other's addresses.
    #[test]
    fn one_failing_resolver_leaves_the_name_resolved() {
        let broken = Arc::new(
            FakeLookup::new("broken").fail(FakeFailure::ServerFailure("refused".to_owned())),
        );
        let empty = Arc::new(FakeLookup::new("empty"));
        let good = Arc::new(FakeLookup::new("good").answer(&name("dogs.com"), [ip(1)], TTL));
        let cache = cache(&[&broken, &empty, &good]);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(1)].into()));
        assert!(cache.failures(&name("dogs.com")).is_empty());
    }

    /// A name that no resolver answers is unresolved, with every resolver's reason,
    /// and stays so without another lookup.
    #[test]
    fn unresolved_stays_unresolved() {
        let one =
            Arc::new(FakeLookup::new("one").fail_name(&name("gone.com"), FakeFailure::TimedOut));
        let two = Arc::new(FakeLookup::new("two"));
        let cache = cache(&[&one, &two]);
        let first = cache.warm(&[host("gone.com")]).unwrap();
        assert_eq!(first, vec![name("gone.com")]);
        let second = cache.warm(&[host("gone.com")]).unwrap();
        assert_eq!(second, vec![name("gone.com")]);
        assert_eq!(asked(&one, "gone.com"), 1);
        assert_eq!(asked(&two, "gone.com"), 1);
        assert_eq!(cache.addresses(&name("gone.com")), None);
        assert_eq!(cache.failures(&name("gone.com")), vec![
            LookupError::TimedOut {
                resolver: "one".to_owned(),
                name: name("gone.com"),
            },
            LookupError::NotFound {
                resolver: "two".to_owned(),
                name: name("gone.com"),
            },
        ]);
    }

    /// IP literals never reach a resolver.
    #[test]
    fn skips_ip_literals() {
        let one = Arc::new(FakeLookup::new("one"));
        let cache = cache(&[&one]);
        let hosts = [
            RuleHost::Ip(ip(1)),
            RuleHost::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        ];
        assert!(cache.warm(&hosts).unwrap().is_empty());
        assert!(one.calls().is_empty());
    }

    /// A resolver whose thread cannot start counts as one that answered nothing, and
    /// its reason is kept; another resolver's answer still resolves the name.
    #[test]
    fn a_resolver_that_cannot_start_answers_nothing() {
        let first = Arc::new(FakeLookup::new("first").answer(&name("dogs.com"), [ip(1)], TTL));
        let second = Arc::new(FakeLookup::new("second").answer(&name("dogs.com"), [ip(2)], TTL));
        let cache = cache(&[&first, &second]);
        let injected = fail_starts_named(1, Failure::Os(1), THREAD_NAME);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        drop(injected);
        assert!(first.calls().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(2)].into()));

        let lonely = Arc::new(FakeLookup::new("lonely").answer(&name("cats.com"), [ip(3)], TTL));
        let cache = self::cache(&[&lonely]);
        let injected = fail_starts_named(1, Failure::Os(1), THREAD_NAME);
        let unresolved = cache.warm(&[host("cats.com")]).unwrap();
        drop(injected);
        assert_eq!(unresolved, vec![name("cats.com")]);
        let failures = cache.failures(&name("cats.com"));
        assert_eq!(failures.len(), 1);
        assert!(matches!(
            failures.first(),
            Some(LookupError::ServerFailure { resolver, .. }) if resolver == "lonely"
        ));
    }

    /// A name that is not a host name is an error.
    #[test]
    fn invalid_name_is_an_error() {
        let cache = NameCache::new(Vec::new(), Arc::new(FakeClock::new()));
        assert!(cache.warm(&[host("*.dogs.com")]).is_err());
    }

    /// A second caller that asks for a name in flight waits for that lookup and
    /// asks nothing itself.
    #[test]
    fn single_flight() {
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], TTL));
        let cache = cache(&[&one]);
        one.hold();
        std::thread::scope(|scope| {
            let first = kizz_threads::spawn_scoped(scope, "kizz-test", "the first caller", || {
                cache.warm(&[host("dogs.com")])
            })
            .unwrap();
            assert!(one.wait_for_waiting(1, Duration::from_secs(30)));
            let second =
                kizz_threads::spawn_scoped(scope, "kizz-test", "the second caller", || {
                    cache.warm(&[host("dogs.com")])
                })
                .unwrap();
            let deadline = Instant::now().checked_add(Duration::from_secs(30)).unwrap();
            while cache.waiting() < 1 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(cache.waiting(), 1);
            one.release();
            assert!(first.join().unwrap().unwrap().is_empty());
            assert!(second.join().unwrap().unwrap().is_empty());
        });
        assert_eq!(one.calls(), vec![vec![name("dogs.com")]]);
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(1)].into()));
    }

    /// A resolved name is not asked again before half its TTL; at half its TTL it
    /// is asked exactly once more, and the refetch's answer starts a new age.
    #[test]
    fn asks_again_at_half_the_ttl_and_not_before() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], secs(100)));
        let cache = timed(&[&one], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        clock.advance(Duration::from_millis(49_999));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 1);
        clock.advance(Duration::from_millis(1));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
        clock.advance(secs(49));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
    }

    /// After a refetch that gives other addresses, the name has the old and the new
    /// ones while both are unexpired; an address leaves once its own TTL has passed,
    /// without a lookup.
    #[test]
    fn old_and_new_addresses_overlap_until_each_expires() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(
            FakeLookup::new("one")
                .then_answer(&name("dogs.com"), [ip(1)], secs(100))
                .then_answer(&name("dogs.com"), [ip(2)], secs(100)),
        );
        let cache = timed(&[&one], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1])));
        clock.advance(secs(60));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1, 2])));
        clock.advance(Duration::from_millis(39_999));
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1, 2])));
        clock.advance(Duration::from_millis(1));
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[2])));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
        clock.advance(secs(60));
        assert_eq!(cache.addresses(&name("dogs.com")), None);
    }

    /// An address that a refetch gives again takes the later of its two expiries.
    #[test]
    fn an_address_given_again_takes_the_later_expiry() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], secs(100)));
        let cache = timed(&[&one], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        clock.advance(secs(60));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        clock.advance(secs(99));
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1])));
        clock.advance(secs(1));
        assert_eq!(cache.addresses(&name("dogs.com")), None);
    }

    /// A TTL below the floor, zero included, acts as the floor: the name is not
    /// asked again before half the floor, and its address lasts the floor. A refetch
    /// that fails keeps the unexpired address; once none is left and the latest
    /// lookup gave none, the name is unresolved and is not asked again.
    #[test]
    fn a_short_ttl_acts_as_the_floor_and_a_failed_refetch_keeps_the_addresses() {
        assert_eq!(TTL_FLOOR, secs(30));
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(
            FakeLookup::new("one")
                .then_answer(&name("dogs.com"), [ip(1)], Duration::ZERO)
                .then_fail(&name("dogs.com"), FakeFailure::TimedOut)
                .then_answer(&name("dogs.com"), [], TTL),
        );
        let cache = timed(&[&one], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        clock.advance(secs(14));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 1);
        clock.advance(secs(1));
        // The refetch fails; the address of the first answer stays until 30 s.
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1])));
        // The failed refetch counts as an answer with the floor TTL.
        clock.advance(secs(14));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1])));
        clock.advance(secs(1));
        assert_eq!(cache.addresses(&name("dogs.com")), None);
        assert_eq!(cache.warm(&[host("dogs.com")]).unwrap(), vec![name(
            "dogs.com"
        )]);
        assert_eq!(asked(&one, "dogs.com"), 3);
        assert_eq!(cache.failures(&name("dogs.com")), vec![
            LookupError::NotFound {
                resolver: "one".to_owned(),
                name: name("dogs.com"),
            }
        ]);
        clock.advance(secs(1000));
        assert_eq!(cache.warm(&[host("dogs.com")]).unwrap(), vec![name(
            "dogs.com"
        )]);
        assert_eq!(asked(&one, "dogs.com"), 3);
    }

    /// Two resolvers with different TTLs for one name: the union of their addresses,
    /// each with its own expiry, an address that both give with the longer TTL, and
    /// the age limit from the smallest TTL.
    #[test]
    fn two_resolvers_with_different_ttl_values() {
        let clock = Arc::new(FakeClock::new());
        let short = Arc::new(
            FakeLookup::new("short")
                .then_answer(&name("dogs.com"), [ip(1), ip(3)], secs(40))
                .then_fail(&name("dogs.com"), FakeFailure::TimedOut),
        );
        let long = Arc::new(
            FakeLookup::new("long")
                .then_answer(&name("dogs.com"), [ip(2), ip(3)], secs(200))
                .then_fail(&name("dogs.com"), FakeFailure::TimedOut),
        );
        let cache = timed(&[&short, &long], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1, 2, 3])));
        clock.advance(secs(19));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(
            (asked(&short, "dogs.com"), asked(&long, "dogs.com")),
            (1, 1)
        );
        clock.advance(secs(1));
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(
            (asked(&short, "dogs.com"), asked(&long, "dogs.com")),
            (2, 2)
        );
        clock.advance(secs(20));
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[2, 3])));
        clock.advance(secs(160));
        assert_eq!(cache.addresses(&name("dogs.com")), None);
    }

    /// A refetch is single-flight: of two callers that need a due name at once, one
    /// asks and the other waits; the old addresses stay readable meanwhile.
    #[test]
    fn single_flight_on_a_refetch() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(
            FakeLookup::new("one")
                .then_answer(&name("dogs.com"), [ip(1)], secs(100))
                .then_answer(&name("dogs.com"), [ip(2)], secs(100)),
        );
        let cache = timed(&[&one], &clock);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        clock.advance(secs(50));
        one.hold();
        std::thread::scope(|scope| {
            let first = kizz_threads::spawn_scoped(scope, "kizz-test", "the first caller", || {
                cache.warm(&[host("dogs.com")])
            })
            .unwrap();
            assert!(one.wait_for_waiting(1, Duration::from_secs(30)));
            let second =
                kizz_threads::spawn_scoped(scope, "kizz-test", "the second caller", || {
                    cache.warm(&[host("dogs.com")])
                })
                .unwrap();
            let deadline = Instant::now().checked_add(Duration::from_secs(30)).unwrap();
            while cache.waiting() < 1 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(cache.waiting(), 1);
            assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1])));
            one.release();
            assert!(first.join().unwrap().unwrap().is_empty());
            assert!(second.join().unwrap().unwrap().is_empty());
        });
        assert_eq!(asked(&one, "dogs.com"), 2);
        assert_eq!(cache.addresses(&name("dogs.com")), Some(ips(&[1, 2])));
    }

    /// A list activated before the clock moves keeps its addresses afterwards; a
    /// later activation reads the cache at its own time, and a name whose addresses
    /// all expired after the warm fails the activation.
    #[test]
    fn a_list_is_fixed_when_it_is_activated() {
        let clock = Arc::new(FakeClock::new());
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)], secs(100)));
        let cache = timed(&[&one], &clock);
        let policy = NetworkPolicy::Rules(vec![
            NetworkRule::parse("TCP:dogs.com:22").unwrap(),
            NetworkRule::parse("10.0.0.9").unwrap(),
        ]);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        let list = policy.activate(&cache, &[]).unwrap();
        let before = format!("{list:?}");
        assert!(before.contains("10.0.0.1"), "{before}");
        clock.advance(secs(100));
        assert_eq!(format!("{list:?}"), before);
        assert_eq!(policy.activate(&cache, &[]).unwrap_err(), vec![name(
            "dogs.com"
        )]);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        assert_eq!(asked(&one, "dogs.com"), 2);
        assert!(policy.activate(&cache, &[]).is_ok());
    }
}
