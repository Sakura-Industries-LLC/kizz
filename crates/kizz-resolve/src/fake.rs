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
//!
//! [`ScriptedDecider`] is a [`Decider`] that gives a scripted [`Verdict`] for each
//! question and logs every call. [`FakeEndpointFactory`] opens [`FakeEndpoint`]s,
//! which open no socket: a test hands a question straight to the decider with
//! [`FakeEndpoint::query`] and [`FakeEndpoint::forward`].

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    Addresses, Clock, Decider, Endpoint, EndpointFactory, Forwarded, HostName, LookupError,
    NameLookup, QueryTransport, Question, Verdict,
};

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

/// One call that a [`ScriptedDecider`] received.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeciderCall {
    /// A call of [`Decider::decide`].
    Decide {
        /// The original server.
        server: SocketAddr,
        /// The transport of the query.
        transport: QueryTransport,
        /// The question.
        question: Question,
    },
    /// A call of [`Decider::forwarded`].
    Forwarded {
        /// The server of the forward.
        server: SocketAddr,
        /// The question.
        question: Question,
        /// What the reply held.
        answer: Forwarded,
    },
}

/// A decider that gives a scripted verdict for each question and logs every
/// call. A question with no verdict in the script gets the default verdict.
#[derive(Debug)]
pub struct ScriptedDecider {
    /// The verdict of each scripted question.
    verdicts: BTreeMap<Question, Verdict>,
    /// The verdict of every other question.
    default: Verdict,
    /// Every call, in order.
    calls: Mutex<Vec<DeciderCall>>,
}

impl ScriptedDecider {
    /// A decider that gives `default` for every question.
    #[must_use]
    pub fn new(default: Verdict) -> Self {
        Self {
            verdicts: BTreeMap::new(),
            default,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Give `verdict` for `question`.
    #[must_use]
    pub fn verdict(
        mut self,
        question: Question,
        verdict: Verdict,
    ) -> Self {
        self.verdicts.insert(question, verdict);
        self
    }

    /// Every call so far, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<DeciderCall> {
        self.log().map_or_default(|log| log.clone())
    }

    /// Log `call`, unless the log stays locked too long.
    fn note(
        &self,
        call: DeciderCall,
    ) {
        if let Some(mut log) = self.log() {
            log.push(call);
        }
    }

    /// The call log, locked, or `None` when the lock stays held too long.
    fn log(&self) -> Option<MutexGuard<'_, Vec<DeciderCall>>> {
        kizz_threads::lock(&self.calls, "the fake decider's calls").ok()
    }
}

impl Decider for ScriptedDecider {
    fn decide(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: &Question,
    ) -> Verdict {
        self.note(DeciderCall::Decide {
            server,
            transport,
            question: question.clone(),
        });
        self.verdicts.get(question).unwrap_or(&self.default).clone()
    }

    fn forwarded(
        &self,
        server: SocketAddr,
        question: &Question,
        answer: &Forwarded,
    ) {
        self.note(DeciderCall::Forwarded {
            server,
            question: question.clone(),
            answer: answer.clone(),
        });
    }
}

/// The first port of the addresses that a [`FakeEndpoint`] gives.
pub const FAKE_ENDPOINT_PORT: u16 = 50_000;

/// An endpoint that opens no socket.
///
/// For each new pair of transport and original server it gives the next loopback
/// address of the server's family, from port [`FAKE_ENDPOINT_PORT`] up, and the
/// same address again for the same pair. A test hands a question straight to the
/// decider with [`Self::query`], and a forwarded reply with [`Self::forward`].
#[derive(Debug)]
pub struct FakeEndpoint {
    /// The decider of the command.
    decider: Arc<dyn Decider>,
    /// Whether `::1` is available.
    ipv6: bool,
    /// The most pairs of transport and server that get an address.
    limit: usize,
    /// The address given to each pair.
    redirects: Mutex<BTreeMap<(QueryTransport, SocketAddr), SocketAddr>>,
}

impl FakeEndpoint {
    /// The decider's verdict for `question`, sent over `transport` to the
    /// original `server`.
    #[must_use]
    pub fn query(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: &Question,
    ) -> Verdict {
        self.decider.decide(server, transport, question)
    }

    /// Tell the decider what the reply of a forward of `question` to `server`
    /// held.
    pub fn forward(
        &self,
        server: SocketAddr,
        question: &Question,
        answer: &Forwarded,
    ) {
        self.decider.forwarded(server, question, answer);
    }

    /// The address given to each pair of transport and original server so far.
    #[must_use]
    pub fn redirects(&self) -> BTreeMap<(QueryTransport, SocketAddr), SocketAddr> {
        self.table().map_or_default(|table| table.clone())
    }

    /// The table of addresses, locked, or `None` when the lock stays held too
    /// long.
    fn table(&self) -> Option<MutexGuard<'_, BTreeMap<(QueryTransport, SocketAddr), SocketAddr>>> {
        kizz_threads::lock(&self.redirects, "the fake endpoint's addresses").ok()
    }
}

impl Endpoint for FakeEndpoint {
    fn endpoint(
        &self,
        transport: QueryTransport,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        if server.is_ipv6() && !self.ipv6 {
            return None;
        }
        let mut table = self.table()?;
        if let Some(address) = table.get(&(transport, server)) {
            return Some(*address);
        }
        if table.len() >= self.limit {
            return None;
        }
        let port = u16::try_from(table.len())
            .ok()
            .and_then(|offset| FAKE_ENDPOINT_PORT.checked_add(offset))?;
        let host = if server.is_ipv6() {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let address = SocketAddr::new(host, port);
        table.insert((transport, server), address);
        Some(address)
    }
}

/// A factory of [`FakeEndpoint`]s that keeps each endpoint it opened.
#[derive(Debug)]
pub struct FakeEndpointFactory {
    /// Whether `::1` is available to the endpoints.
    ipv6: bool,
    /// The most pairs of transport and server of one endpoint.
    limit: usize,
    /// Every endpoint opened, in order.
    opened: Mutex<Vec<Arc<FakeEndpoint>>>,
}

impl Default for FakeEndpointFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEndpointFactory {
    /// A factory whose endpoints have `::1` and give at most 64 addresses.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ipv6: true,
            limit: 64,
            opened: Mutex::new(Vec::new()),
        }
    }

    /// Endpoints without `::1`: they give no address for an IPv6 server.
    #[must_use]
    pub fn without_ipv6(mut self) -> Self {
        self.ipv6 = false;
        self
    }

    /// Endpoints that give at most `limit` addresses.
    #[must_use]
    pub fn limit(
        mut self,
        limit: usize,
    ) -> Self {
        self.limit = limit;
        self
    }

    /// Every endpoint opened so far, in order.
    #[must_use]
    pub fn opened(&self) -> Vec<Arc<FakeEndpoint>> {
        kizz_threads::lock(&self.opened, "the fake endpoints")
            .map_or_default(|opened| opened.clone())
    }
}

impl EndpointFactory for FakeEndpointFactory {
    fn open(
        &self,
        decider: Arc<dyn Decider>,
    ) -> Arc<dyn Endpoint> {
        let endpoint = Arc::new(FakeEndpoint {
            decider,
            ipv6: self.ipv6,
            limit: self.limit,
            redirects: Mutex::new(BTreeMap::new()),
        });
        if let Ok(mut opened) = kizz_threads::lock(&self.opened, "the fake endpoints") {
            opened.push(Arc::clone(&endpoint));
        }
        endpoint
    }
}

/// Unit tests for the fakes of interception.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{
        net::{IpAddr, SocketAddr},
        sync::Arc,
        time::Duration,
    };

    use super::{DeciderCall, FakeEndpointFactory, ScriptedDecider};
    use crate::{
        AddressRecord, AnsweredAddress, Decider, EndpointFactory, Forwarded, QueryTransport,
        Question, RecordType, RefusalReason, Verdict,
    };

    /// Parse a socket address for a test.
    fn socket(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    /// Parse an IP address for a test.
    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// Each kind of verdict comes back as scripted, the default for the rest,
    /// and every call is logged in order.
    #[test]
    fn the_scripted_decider_gives_each_kind_and_logs_calls() {
        let listed = Question::new("example.com", RecordType::A);
        let other = Question::new("example.com", RecordType::HTTPS);
        let banned = Question::new("bad.example", RecordType::AAAA);
        let answer = Verdict::Answer(vec![AnsweredAddress {
            address: ip("192.0.2.1"),
            ttl: Duration::from_secs(30),
        }]);
        let forward = Verdict::Forward(socket("192.0.2.53:53"));
        let refuse = Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer);
        let decider = ScriptedDecider::new(Verdict::Refuse(RefusalReason::Unlisted))
            .verdict(listed.clone(), answer.clone())
            .verdict(other.clone(), forward.clone())
            .verdict(banned.clone(), refuse.clone());
        let server = socket("8.8.8.8:53");
        let unknown = Question::new("nowhere.test", RecordType::A);
        assert_eq!(decider.decide(server, QueryTransport::Udp, &listed), answer);
        assert_eq!(decider.decide(server, QueryTransport::Tcp, &other), forward);
        assert_eq!(decider.decide(server, QueryTransport::Udp, &banned), refuse);
        assert_eq!(
            decider.decide(server, QueryTransport::Udp, &unknown),
            Verdict::Refuse(RefusalReason::Unlisted)
        );
        let held = Forwarded {
            response_code: 0,
            addresses: vec![AddressRecord {
                owner: "cdn.example".to_owned(),
                address: ip("2001:db8::1"),
                ttl: Duration::from_secs(5),
            }],
            aliases: vec!["cdn.example".to_owned()],
            hints: vec![ip("192.0.2.9")],
        };
        decider.forwarded(socket("192.0.2.53:53"), &other, &held);
        assert_eq!(decider.calls(), vec![
            DeciderCall::Decide {
                server,
                transport: QueryTransport::Udp,
                question: listed,
            },
            DeciderCall::Decide {
                server,
                transport: QueryTransport::Tcp,
                question: other.clone(),
            },
            DeciderCall::Decide {
                server,
                transport: QueryTransport::Udp,
                question: banned,
            },
            DeciderCall::Decide {
                server,
                transport: QueryTransport::Udp,
                question: unknown,
            },
            DeciderCall::Forwarded {
                server: socket("192.0.2.53:53"),
                question: other,
                answer: held,
            },
        ]);
    }

    /// A fake endpoint hands questions and forwarded replies straight to its
    /// decider, and gives one loopback address of the server's family for each
    /// pair of transport and server.
    #[test]
    fn a_fake_endpoint_hands_questions_to_its_decider() {
        let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
            RefusalReason::NetworkFalse,
        )));
        let factory = FakeEndpointFactory::new();
        let shared: Arc<dyn Decider> = decider.clone();
        let endpoint = factory.open(shared);
        let opened = factory.opened();
        assert_eq!(opened.len(), 1);
        let fake = opened.first().unwrap();
        let question = Question::new("Example.com.", RecordType::A);
        let server = socket("192.0.2.53:53");
        assert_eq!(
            fake.query(server, QueryTransport::Udp, &question),
            Verdict::Refuse(RefusalReason::NetworkFalse)
        );
        fake.forward(server, &question, &Forwarded::default());
        assert_eq!(decider.calls().len(), 2);

        let first = endpoint.endpoint(QueryTransport::Udp, server);
        assert_eq!(first, Some(socket("127.0.0.1:50000")));
        assert_eq!(endpoint.endpoint(QueryTransport::Udp, server), first);
        assert_eq!(
            endpoint.endpoint(QueryTransport::Tcp, socket("[2001:db8::53]:53")),
            Some(socket("[::1]:50001"))
        );
        assert_eq!(fake.redirects().len(), 2);
    }

    /// Without `::1` an IPv6 server gets no address, and past the limit a new
    /// pair gets none.
    #[test]
    fn a_fake_endpoint_can_lack_addresses() {
        let decider: Arc<dyn Decider> = Arc::new(ScriptedDecider::new(Verdict::Forward(socket(
            "192.0.2.53:53",
        ))));
        let endpoint = FakeEndpointFactory::new()
            .without_ipv6()
            .limit(1)
            .open(decider);
        assert_eq!(
            endpoint.endpoint(QueryTransport::Udp, socket("[::1]:53")),
            None
        );
        assert!(
            endpoint
                .endpoint(QueryTransport::Udp, socket("192.0.2.53:53"))
                .is_some()
        );
        assert_eq!(
            endpoint.endpoint(QueryTransport::Tcp, socket("192.0.2.53:53")),
            None
        );
    }
}
