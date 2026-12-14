// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The shared name cache of one invocation.
//!
//! One [`NameCache`] serves every step of a `kizz build` or a `kizz run`. It is a
//! lookup table and grants nothing: it holds, for each host name that a step's
//! `network` list named, the addresses that the resolvers gave, or that the name is
//! unresolved, and the reasons each resolver gave none.
//!
//! [`NameCache::warm`] skips IP literals and names already in the cache, asks every
//! resolver for the missing names at once, one thread for each resolver, waits for
//! all of them, at most [`WARM_TIMEOUT`], and keeps the union of their answers. A
//! name is unresolved only when no resolver gave an address for it, and it stays so
//! for the rest of the invocation, so each name is asked of each resolver at most
//! once. A resolver whose thread cannot start, or that gives no answer in time,
//! counts as a resolver that answered nothing for each of its names, and its reason
//! is kept with the name.
//!
//! A caller that asks for a name whose lookup another caller started waits for that
//! lookup and asks nothing itself. No lock is held across a lookup, and nothing is
//! stored: the cache lives in memory only.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc},
    time::{Duration, Instant},
};

use kizz_resolve::{HostName, HostNameError, LOOKUP_TIMEOUT, LookupError, NameLookup};
use kizz_threads::LockError;

use crate::network::RuleHost;

/// How long [`NameCache::warm`] waits for the resolvers once their threads have
/// started: the timeout of a resolver for one batch, and as long again for the
/// threads to answer.
pub const WARM_TIMEOUT: Duration = LOOKUP_TIMEOUT.saturating_mul(2);

/// How long a caller waits for a lookup that another caller started: longer than a
/// lookup's thread starts, with their retries, and [`WARM_TIMEOUT`] together.
const FLIGHT_PATIENCE: Duration = Duration::from_secs(120);

/// The name of the threads that ask the resolvers.
const THREAD_NAME: &str = "kizz-names";

/// The answer of one resolver: for each name, in order, its addresses or the reason
/// the resolver has none.
type Answer = Vec<Result<BTreeSet<IpAddr>, LookupError>>;

/// What the cache knows of one name.
#[derive(Debug, Clone)]
enum Entry {
    /// A caller is looking the name up now.
    InFlight,
    /// The union of the addresses that the resolvers gave, never empty.
    Resolved(BTreeSet<IpAddr>),
    /// No resolver gave an address; the reason of each resolver.
    Unresolved(Vec<LookupError>),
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
    /// An empty cache that asks `resolvers`.
    #[must_use]
    pub fn new(resolvers: Vec<Arc<dyn NameLookup>>) -> Self {
        Self {
            resolvers,
            state: Mutex::new(State::default()),
            finished: Condvar::new(),
        }
    }

    /// Make sure that every name of `hosts` is in the cache, and return those that no
    /// resolver resolved, now or earlier in the invocation, in order and once each.
    ///
    /// IP literals are skipped. Names that are missing are asked of every resolver
    /// in parallel; names that another caller is looking up are waited for.
    ///
    /// # Errors
    ///
    /// A [`NameCacheError`] when a name is not a host name, when the state stays
    /// locked, or when another caller's lookup does not finish in time.
    pub fn warm<'h>(
        &self,
        hosts: impl IntoIterator<Item = &'h RuleHost>,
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
                done: false,
            };
            let entries = self.ask(&flight.names);
            flight.finish(entries);
        }
        self.wait_for(&theirs)?;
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

    /// The addresses of `name`, when a resolver resolved it; `None` when it is
    /// unresolved, still being looked up, or was never asked for.
    #[must_use]
    pub fn addresses(
        &self,
        name: &HostName,
    ) -> Option<BTreeSet<IpAddr>> {
        match self.state().ok()?.entries.get(name)? {
            Entry::Resolved(addresses) => Some(addresses.clone()),
            Entry::InFlight | Entry::Unresolved(_) => None,
        }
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

    /// Mark the names of `names` that are missing as in flight for the caller, and
    /// return them, with the names that another caller is looking up.
    fn claim(
        &self,
        names: &BTreeSet<HostName>,
    ) -> Result<(Vec<HostName>, Vec<HostName>), LockError> {
        let mut state = self.state()?;
        let mut mine = Vec::new();
        let mut theirs = Vec::new();
        for name in names {
            match state.entries.get(name) {
                None => {
                    state.entries.insert(name.clone(), Entry::InFlight);
                    mine.push(name.clone());
                },
                Some(Entry::InFlight) => theirs.push(name.clone()),
                Some(Entry::Resolved(_) | Entry::Unresolved(_)) => {},
            }
        }
        Ok((mine, theirs))
    }

    /// Wait until no name of `names` is in flight any more.
    fn wait_for(
        &self,
        names: &[HostName],
    ) -> Result<(), NameCacheError> {
        if names.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now().checked_add(FLIGHT_PATIENCE);
        let mut state = self.state()?;
        state.waiting = state.waiting.saturating_add(1);
        let result = loop {
            let pending = names
                .iter()
                .find(|name| matches!(state.entries.get(*name), Some(Entry::InFlight)));
            let Some(pending) = pending.cloned() else {
                break Ok(());
            };
            let left = deadline.map_or(FLIGHT_PATIENCE, |deadline| {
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
    /// answers into the entry of each name.
    fn ask(
        &self,
        names: &[HostName],
    ) -> Vec<Entry> {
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
        let mut entries: Vec<(BTreeSet<IpAddr>, Vec<LookupError>)> =
            vec![(BTreeSet::new(), Vec::new()); names.len()];
        for (index, answer) in answers.into_iter().enumerate() {
            let resolver = resolver_name(self, index);
            for (position, (name, entry)) in names.iter().zip(entries.iter_mut()).enumerate() {
                match answer.as_ref().and_then(|answer| answer.get(position)) {
                    Some(Ok(addresses)) => entry.0.extend(addresses.iter().copied()),
                    Some(Err(failure)) => entry.1.push(failure.clone()),
                    None if answer.is_some() => {
                        entry.1.push(LookupError::ServerFailure {
                            resolver: resolver.clone(),
                            name: name.clone(),
                            reason: "the resolver gave no answer for the name".to_owned(),
                        });
                    },
                    None => {
                        entry.1.push(LookupError::TimedOut {
                            resolver: resolver.clone(),
                            name: name.clone(),
                        });
                    },
                }
            }
        }
        entries
            .into_iter()
            .map(|(addresses, failures)| {
                if addresses.is_empty() {
                    Entry::Unresolved(failures)
                } else {
                    Entry::Resolved(addresses)
                }
            })
            .collect()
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
/// whatever happens: when it is dropped before [`Flight::finish`], they become
/// unresolved, so no other caller waits for them forever.
struct Flight<'c> {
    /// The cache.
    cache: &'c NameCache,
    /// The names, in the order of the lookups.
    names: Vec<HostName>,
    /// Whether the entries are written.
    done: bool,
}

impl Flight<'_> {
    /// Write `entries`, one for each name, and wake the callers that wait.
    fn finish(
        mut self,
        entries: Vec<Entry>,
    ) {
        self.write(entries);
    }

    /// Write `entries` in place of the in-flight entries, and wake the callers that
    /// wait. A name without an entry becomes unresolved.
    fn write(
        &mut self,
        entries: Vec<Entry>,
    ) {
        self.done = true;
        let mut entries = entries.into_iter();
        if let Ok(mut state) = self.cache.state() {
            for name in &self.names {
                let entry = entries.next().unwrap_or(Entry::Unresolved(Vec::new()));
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

/// Unit tests of the cache, with the fake resolver.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::assert_is_empty,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        sync::Arc,
        time::{Duration, Instant},
    };

    use kizz_resolve::{
        HostName, LookupError, NameLookup,
        fake::{FakeFailure, FakeLookup},
    };
    use kizz_threads::testing::{Failure, fail_starts_named};

    use super::{NameCache, THREAD_NAME};
    use crate::network::RuleHost;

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

    /// A cache over `resolvers`.
    fn cache(resolvers: &[&Arc<FakeLookup>]) -> NameCache {
        NameCache::new(
            resolvers
                .iter()
                .map(|resolver| -> Arc<dyn NameLookup> { Arc::<FakeLookup>::clone(resolver) })
                .collect(),
        )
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
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)]));
        let two = Arc::new(FakeLookup::new("two").answer(&name("dogs.com"), [ip(1)]));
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

    /// Missing names go to every resolver in one batch, and the answers merge into
    /// their union.
    #[test]
    fn merges_the_union() {
        let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let one = Arc::new(
            FakeLookup::new("one")
                .answer(&name("dogs.com"), [ip(1)])
                .answer(&name("cats.com"), [ip(3)]),
        );
        let two = Arc::new(FakeLookup::new("two").answer(&name("dogs.com"), [ip(2), v6]));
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
        let good = Arc::new(FakeLookup::new("good").answer(&name("dogs.com"), [ip(1)]));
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
        let first = Arc::new(FakeLookup::new("first").answer(&name("dogs.com"), [ip(1)]));
        let second = Arc::new(FakeLookup::new("second").answer(&name("dogs.com"), [ip(2)]));
        let cache = cache(&[&first, &second]);
        let injected = fail_starts_named(1, Failure::Os(1), THREAD_NAME);
        assert!(cache.warm(&[host("dogs.com")]).unwrap().is_empty());
        drop(injected);
        assert!(first.calls().is_empty());
        assert_eq!(cache.addresses(&name("dogs.com")), Some([ip(2)].into()));

        let lonely = Arc::new(FakeLookup::new("lonely").answer(&name("cats.com"), [ip(3)]));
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
        let cache = NameCache::new(Vec::new());
        assert!(cache.warm(&[host("*.dogs.com")]).is_err());
    }

    /// A second caller that asks for a name in flight waits for that lookup and
    /// asks nothing itself.
    #[test]
    fn single_flight() {
        let one = Arc::new(FakeLookup::new("one").answer(&name("dogs.com"), [ip(1)]));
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
}
