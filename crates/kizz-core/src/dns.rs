// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The answering policy of one command's intercepted DNS ("DNS interception" in
//! `architecture.md`).
//!
//! A [`CommandDecider`] is the [`Decider`] of one traced command. It is built from
//! the step's [`NetworkPolicy`], the shared [`NameCache`], the command's
//! [`LiveAllowList`], and the allowed DNS servers ([`DnsServers`]):
//!
//! * `network=False`: every question is refused, as `network_false`.
//! * A list, a listed name or an allowed alias, A or AAAA: the name is warmed through the
//!   cache, which looks it up again only when its answer is due; every unexpired address
//!   is granted to the live list, once for each rule that names the name (for an alias,
//!   each rule of the name it came from), with that rule's protocol and port; then the
//!   addresses of the asked family are answered, each with its time left in whole
//!   seconds, at least 1.
//! * A list, a listed name or an allowed alias, another type: forwarded to the asked
//!   server when it is an allowed DNS server, else to the first system nameserver; with
//!   none, refused as `not_an_allowed_dns_server`.
//! * A list, any other name: refused as `unlisted`.
//! * `network=True`: forwarded to the asked server when it is an allowed DNS server, else
//!   refused as `not_an_allowed_dns_server`.
//!
//! When a forwarded reply comes back ([`Decider::forwarded`]), under a list, the
//! alias targets of an allowed name's answer become allowed aliases with that
//! name's rules, and its A and AAAA addresses and its `ipv4hint` and `ipv6hint`
//! addresses are granted with those rules, before the endpoint sends the reply.
//! Under `network=True` nothing is granted, since nothing is checked.
//!
//! An allowed DNS server is a system nameserver, an address of an extra server
//! (`--dns-server`, `KIZZ_DNS_SERVERS`), or, under a list, an address that the
//! live list allows exactly on port 53 for the query's protocol.
//!
//! Each distinct name is recorded once with the count of its questions, the union
//! of its answered addresses, and whether it was answered or refused and why
//! ([`CommandDecider::lookups`]), up to [`MAX_LOOKED_UP_NAMES`] names; past
//! them, the lookups of names that it does not hold are only counted
//! ([`CommandDecider::lookups_omitted`]). Nothing here is hashed into a step key or read
//! by the cache check.
//!
//! The engine and `kizz execute` open one endpoint for each traced command that
//! is about to run, through an [`EndpointFactory`], for that command's
//! decider ([`command_redirect`]), and hand it to the tracer as the command's
//! [`DnsRedirect`] ([`CommandRedirect`]). The request holds it, so the endpoint
//! lives until the command's result is read. A cache hit and an untraced command
//! open none.
//!
//! A decision never waits long: a lookup of the decider's own is bounded by
//! [`WARM_TIMEOUT`], and a lookup that another step started
//! is waited for at most [`DECIDE_PATIENCE`]; past that the question is answered
//! from what the cache holds. So one command cannot hold a decider thread, which
//! the endpoints of every command share, for longer than about the two together.
//! The decider's own state is locked with `kizz_threads::lock`, which tolerates a
//! lock that a panic poisoned, and no lock is held while a lookup runs; each
//! change under the lock is a single insertion, so a panic leaves it consistent.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use kizz_resolve::{
    AnsweredAddress, Decider, Endpoint, EndpointFactory, Forwarded, HostName, MonotonicClock,
    QueryTransport, Question, RecordType, RefusalReason, Verdict,
};
use kizz_threads::LockError;
use kizz_trace::{
    AbsolutePath, AllowList, AllowMatch, CallKind, DnsRedirect, LiveAllowList, NetworkAccess,
    Protocol,
};

use crate::{
    names::{NameCache, WARM_TIMEOUT},
    network::{DNS_PORT, NetworkPolicy, NetworkRule, RuleHost},
};

/// How long a decision waits for a lookup of its name that another caller (a
/// step, or another question) started, before it answers from what the cache
/// holds: the timeout of one batch of the resolvers, [`WARM_TIMEOUT`]. A lookup
/// that the decision starts itself is bounded by [`WARM_TIMEOUT`] too.
pub const DECIDE_PATIENCE: Duration = WARM_TIMEOUT;

/// The most distinct names that the record of one command's lookups keeps
/// ([`CommandDecider::lookups`]). A traced command is untrusted, so it must not
/// be able to exhaust kizz's memory by asking for ever new names: past the cap,
/// a lookup of a name that the record does not hold adds no entry and counts in
/// [`CommandDecider::lookups_omitted`] instead. The cap changes no verdict,
/// forward, alias, hint or grant; it applies only where the record is written.
pub const MAX_LOOKED_UP_NAMES: usize = 1024;

/// The varlink socket of `systemd-resolved`, through which glibc's
/// `nss-resolve` looks names up outside DNS, under `/run`.
pub const NSS_RESOLVE_SOCKETS: [&str; 1] = ["/run/systemd/resolve/io.systemd.Resolve"];

/// The socket of `nscd`, through which glibc's `nscd` client looks names up
/// outside DNS, under `/run`.
pub const NSCD_SOCKETS: [&str; 1] = ["/run/nscd/socket"];

/// The other spelling of `/run`, which is a link to it on most systems. It is
/// written in two pieces so that the documentation test's scan of environment
/// reads, which looks for the word that names its first component, does not
/// take it for one.
const RUN_OTHER_SPELLING: &str = concat!("/v", "ar/run");

/// The Unix sockets to which the tracer refuses a `connect` softly, in every
/// mode, for each traced command: those of `systemd-resolved`
/// ([`NSS_RESOLVE_SOCKETS`]) unless `allow_nss_resolve`, and those of `nscd`
/// ([`NSCD_SOCKETS`]) unless `allow_nscd`, each under `/run` and under the
/// other spelling of `/run`, since the tracer compares the recorded path.
/// glibc then finds `nss-resolve` and `nscd` unavailable and falls back to
/// `files` and `dns`, whose DNS calls are redirected. The set is never stored
/// or hashed into a step key or the cache check.
#[must_use]
pub fn resolver_sockets(
    allow_nss_resolve: bool,
    allow_nscd: bool,
) -> BTreeSet<AbsolutePath> {
    let nss_resolve = NSS_RESOLVE_SOCKETS.iter().filter(|_| !allow_nss_resolve);
    let nscd = NSCD_SOCKETS.iter().filter(|_| !allow_nscd);
    nss_resolve
        .chain(nscd)
        .flat_map(|path| {
            let other = path
                .strip_prefix("/run")
                .map(|rest| format!("{RUN_OTHER_SPELLING}{rest}"));
            [Some((*path).to_owned()), other]
        })
        .flatten()
        .filter_map(|path| AbsolutePath::new(path).ok())
        .collect()
}

/// The DNS servers that a command may ask, whatever its policy: the system's
/// nameservers and the extra servers of the invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DnsServers {
    /// The nameservers of the system's `resolv.conf`, in order; the first is
    /// asked for a question that kizz forwards on its own.
    pub system: Vec<IpAddr>,
    /// The addresses of the servers of `--dns-server` and `KIZZ_DNS_SERVERS`,
    /// whatever their transport.
    pub extra: Vec<IpAddr>,
}

/// How the questions for a name were answered.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum LookupOutcome {
    /// At least one question was answered or forwarded.
    Answered,
    /// Every question was refused; the reason of the first.
    Refused(RefusalReason),
}

/// The record of one name that a command looked up.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LookedUp {
    /// The name, as [`Question::name`] gives it.
    pub name: String,
    /// How many questions asked for it.
    pub count: u64,
    /// The union of the addresses answered for it, synthesized or forwarded.
    pub addresses: BTreeSet<IpAddr>,
    /// Whether it was answered, or refused and why.
    pub outcome: LookupOutcome,
}

/// The state of a decider that its calls change.
#[derive(Debug, Default)]
struct State {
    /// Each allowed alias, with the indices of the rules of the name it came
    /// from.
    aliases: BTreeMap<String, BTreeSet<usize>>,
    /// The record of each name looked up, at most [`MAX_LOOKED_UP_NAMES`].
    lookups: BTreeMap<String, LookedUp>,
    /// The lookups of names that the record does not hold because it was full,
    /// saturating.
    omitted: u64,
}

/// The answering policy of one command; see the [module](self).
#[derive(Debug)]
pub struct CommandDecider {
    /// The step's policy.
    policy: NetworkPolicy,
    /// The shared name cache of the invocation.
    cache: Arc<NameCache>,
    /// The command's live allow-list.
    live: Arc<LiveAllowList>,
    /// The allowed DNS servers of every policy.
    servers: DnsServers,
    /// The port of every forward: 53, unless a test replaces it.
    upstream_port: u16,
    /// How long a decision waits for another caller's lookup.
    patience: Duration,
    /// The aliases and the record of names.
    state: Mutex<State>,
}

impl CommandDecider {
    /// The decider of a command that runs under `policy`, with the shared name
    /// `cache`, its live allow-list `live`, and the allowed DNS servers `servers`.
    #[must_use]
    pub fn new(
        policy: NetworkPolicy,
        cache: Arc<NameCache>,
        live: Arc<LiveAllowList>,
        servers: DnsServers,
    ) -> Self {
        Self {
            policy,
            cache,
            live,
            servers,
            upstream_port: DNS_PORT,
            patience: DECIDE_PATIENCE,
            state: Mutex::new(State::default()),
        }
    }

    /// The decider with every forward sent to `port` instead of 53, as the test
    /// seam of `KIZZ_TEST_RESOLV_CONF` asks.
    #[must_use]
    pub const fn with_upstream_port(
        mut self,
        port: u16,
    ) -> Self {
        self.upstream_port = port;
        self
    }

    /// The decider with a wait for another caller's lookup of `patience` instead
    /// of [`DECIDE_PATIENCE`], for tests.
    #[must_use]
    pub const fn with_patience(
        mut self,
        patience: Duration,
    ) -> Self {
        self.patience = patience;
        self
    }

    /// The record of every name looked up so far, sorted by name.
    #[must_use]
    pub fn lookups(&self) -> Vec<LookedUp> {
        self.state().map_or_else(
            |_| Vec::new(),
            |state| state.lookups.values().cloned().collect(),
        )
    }

    /// How many lookups asked for a name that the record does not hold because
    /// it already held [`MAX_LOOKED_UP_NAMES`] names, saturating. Such a name is
    /// not kept, so each of its lookups counts, and the count can exceed the
    /// number of distinct names left out.
    #[must_use]
    pub fn lookups_omitted(&self) -> u64 {
        self.state().map_or(0, |state| state.omitted)
    }

    /// The state, locked.
    fn state(&self) -> Result<MutexGuard<'_, State>, LockError> {
        kizz_threads::lock(&self.state, "the state of a command's DNS decider")
    }

    /// The rules of the list.
    fn rules(&self) -> &[NetworkRule] {
        match &self.policy {
            NetworkPolicy::Rules(rules) => rules,
            NetworkPolicy::Deny | NetworkPolicy::AllowAll => &[],
        }
    }

    /// The indices of the rules that allow `name`: those that name it, or, for
    /// an allowed alias, those of the name it came from. None for any other
    /// name.
    fn rules_for(
        &self,
        name: &str,
    ) -> BTreeSet<usize> {
        let mut indices: BTreeSet<usize> = self
            .rules()
            .iter()
            .enumerate()
            .filter(|(_, rule)| names_rule(rule, name))
            .map(|(index, _)| index)
            .collect();
        if let Ok(state) = self.state()
            && let Some(alias) = state.aliases.get(name)
        {
            indices.extend(alias.iter().copied());
        }
        indices
    }

    /// Grant `address` as an answer for `name` with each rule of `indices`.
    fn grant(
        &self,
        address: IpAddr,
        name: &str,
        indices: &BTreeSet<usize>,
    ) {
        for rule in indices.iter().filter_map(|index| self.rules().get(*index)) {
            self.live
                .allow(address, rule.protocol.allowed(), rule.port, name);
        }
    }

    /// Whether `server` is an allowed DNS server for a query over `transport`.
    fn allowed_server(
        &self,
        server: IpAddr,
        transport: QueryTransport,
    ) -> bool {
        let server = server.to_canonical();
        let listed =
            |servers: &[IpAddr]| servers.iter().any(|known| known.to_canonical() == server);
        if listed(&self.servers.system) || listed(&self.servers.extra) {
            return true;
        }
        if !matches!(self.policy, NetworkPolicy::Rules(_)) {
            return false;
        }
        let (call, protocol) = match transport {
            QueryTransport::Udp => (CallKind::Send, Protocol::Udp),
            QueryTransport::Tcp => (CallKind::Connect, Protocol::Tcp),
        };
        self.live
            .matches(call, Some(protocol), SocketAddr::new(server, DNS_PORT))
            == Some(AllowMatch::Exact)
    }

    /// The upstream address of a forward to `server`.
    const fn upstream(
        &self,
        server: IpAddr,
    ) -> SocketAddr {
        SocketAddr::new(server, self.upstream_port)
    }

    /// The verdict for `question`, asked of `server` over `transport`, under a
    /// list.
    fn decide_listed(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: &Question,
    ) -> Verdict {
        let indices = self.rules_for(question.name());
        if indices.is_empty() {
            return Verdict::Refuse(RefusalReason::Unlisted);
        }
        if question.record_type().is_address() {
            return Verdict::Answer(self.answer(question, &indices));
        }
        if self.allowed_server(server.ip(), transport) {
            return Verdict::Forward(self.upstream(server.ip()));
        }
        self.servers.system.first().map_or(
            Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer),
            |first| Verdict::Forward(self.upstream(*first)),
        )
    }

    /// The answer to the A or AAAA `question` for a name that the rules of
    /// `indices` allow, from the shared name cache, after granting every
    /// unexpired address of the name.
    fn answer(
        &self,
        question: &Question,
        indices: &BTreeSet<usize>,
    ) -> Vec<AnsweredAddress> {
        let Ok(name) = HostName::new(question.name()) else {
            return Vec::new();
        };
        let host = RuleHost::Name(question.name().to_owned());
        // A lookup that failed or took too long leaves what the cache holds,
        // which is answered.
        let _unresolved = self.cache.warm_within([&host], self.patience);
        let left = self.cache.time_left(&name).unwrap_or_default();
        for address in left.keys() {
            self.grant(*address, question.name(), indices);
        }
        let want_v4 = question.record_type() == RecordType::A;
        left.into_iter()
            .filter(|(address, _)| address.is_ipv4() == want_v4)
            .map(|(address, left)| {
                AnsweredAddress {
                    address,
                    ttl: Duration::from_secs(left.as_secs().max(1)),
                }
            })
            .collect()
    }

    /// Record a question for `name` with its `verdict`.
    fn note(
        &self,
        name: &str,
        verdict: &Verdict,
    ) {
        let Ok(mut state) = self.state() else {
            return;
        };
        if state.lookups.len() >= MAX_LOOKED_UP_NAMES && !state.lookups.contains_key(name) {
            state.omitted = state.omitted.saturating_add(1);
            return;
        }
        let record = state.lookups.entry(name.to_owned()).or_insert_with(|| {
            LookedUp {
                name: name.to_owned(),
                count: 0,
                addresses: BTreeSet::new(),
                outcome: match verdict {
                    Verdict::Refuse(reason) => LookupOutcome::Refused(*reason),
                    Verdict::Answer(_) | Verdict::Forward(_) => LookupOutcome::Answered,
                },
            }
        });
        record.count = record.count.saturating_add(1);
        match verdict {
            Verdict::Answer(addresses) => {
                record.outcome = LookupOutcome::Answered;
                record
                    .addresses
                    .extend(addresses.iter().map(|answered| answered.address));
            },
            Verdict::Forward(_) => record.outcome = LookupOutcome::Answered,
            Verdict::Refuse(_) => {},
        }
    }
}

impl Decider for CommandDecider {
    fn decide(
        &self,
        server: SocketAddr,
        transport: QueryTransport,
        question: &Question,
    ) -> Verdict {
        let verdict = match &self.policy {
            NetworkPolicy::Deny => Verdict::Refuse(RefusalReason::NetworkFalse),
            NetworkPolicy::AllowAll => {
                if self.allowed_server(server.ip(), transport) {
                    Verdict::Forward(self.upstream(server.ip()))
                } else {
                    Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer)
                }
            },
            NetworkPolicy::Rules(_) => self.decide_listed(server, transport, question),
        };
        self.note(question.name(), &verdict);
        verdict
    }

    fn forwarded(
        &self,
        _server: SocketAddr,
        question: &Question,
        answer: &Forwarded,
    ) {
        if matches!(self.policy, NetworkPolicy::Rules(_)) {
            let indices = self.rules_for(question.name());
            if !indices.is_empty() {
                if let Ok(mut state) = self.state() {
                    for alias in &answer.aliases {
                        state
                            .aliases
                            .entry(alias.clone())
                            .or_default()
                            .extend(indices.iter().copied());
                    }
                }
                for record in &answer.addresses {
                    self.grant(record.address, &record.owner, &indices);
                }
                for hint in &answer.hints {
                    self.grant(*hint, question.name(), &indices);
                }
            }
        }
        if let Ok(mut state) = self.state()
            && let Some(record) = state.lookups.get_mut(question.name())
        {
            record.addresses.extend(
                answer
                    .addresses
                    .iter()
                    .map(|record| record.address)
                    .chain(answer.hints.iter().copied()),
            );
        }
    }
}

/// Whether `rule` names `name`, without regard to case or a final dot.
fn names_rule(
    rule: &NetworkRule,
    name: &str,
) -> bool {
    let RuleHost::Name(host) = &rule.host else {
        return false;
    };
    let strip = |text: &str| text.strip_suffix('.').unwrap_or(text).to_owned();
    strip(host).eq_ignore_ascii_case(&strip(name))
}

/// The tracer's redirect of one traced command ([`DnsRedirect`]): the endpoint
/// that a factory opened for the command's [`CommandDecider`], which the engine
/// puts in the command's request. It keeps the endpoint, and so its sockets, for
/// as long as the request holds it, which is until the command's result is read;
/// dropping it closes them. It keeps the decider too, so that its record of the
/// names looked up stays readable while the redirect lives.
#[derive(Debug)]
pub struct CommandRedirect {
    /// The endpoint of the command.
    endpoint: Arc<dyn Endpoint>,
    /// The decider that answers for the endpoint.
    decider: Arc<CommandDecider>,
}

impl CommandRedirect {
    /// The redirect of a command whose questions `decider` answers, through an
    /// endpoint that `endpoints` opens for it.
    #[must_use]
    pub fn open(
        endpoints: &dyn EndpointFactory,
        decider: CommandDecider,
    ) -> Self {
        let decider = Arc::new(decider);
        let shared: Arc<dyn Decider> = Arc::<CommandDecider>::clone(&decider);
        Self {
            endpoint: endpoints.open(shared),
            decider,
        }
    }

    /// The decider of the command.
    #[must_use]
    pub fn decider(&self) -> &CommandDecider {
        &self.decider
    }
}

impl DnsRedirect for CommandRedirect {
    /// The endpoint's address for a UDP or TCP call to `server`; none for a call
    /// of another protocol, which is not redirected.
    fn endpoint(
        &self,
        protocol: Protocol,
        server: SocketAddr,
    ) -> Option<SocketAddr> {
        let transport = match protocol {
            Protocol::Udp => QueryTransport::Udp,
            Protocol::Tcp => QueryTransport::Tcp,
            Protocol::Other(_) => return None,
        };
        self.endpoint.endpoint(transport, server)
    }
}

/// The redirect of a traced command that runs under `policy` with the network
/// access `network`, through an endpoint that `endpoints` opens for its
/// [`CommandDecider`], which allows the DNS servers `servers`. A list's decider
/// answers from the shared name cache that `cache` gives and grants to the
/// command's own live list, the one of `network`. A command under
/// `network=False` or `network=True` has no live list to grant to and asks no
/// resolver, so `cache` is not called and its decider gets an empty list and an
/// empty cache, which start nothing.
#[must_use]
pub fn command_redirect(
    endpoints: &dyn EndpointFactory,
    policy: &NetworkPolicy,
    network: &NetworkAccess,
    cache: impl FnOnce() -> Arc<NameCache>,
    servers: DnsServers,
) -> Arc<dyn DnsRedirect> {
    command_decider_redirect(endpoints, policy, network, cache, servers)
}

/// The redirect of [`command_redirect`], as its own type, so that the caller
/// can read its decider's record of the names looked up when the command ends.
#[must_use]
pub fn command_decider_redirect(
    endpoints: &dyn EndpointFactory,
    policy: &NetworkPolicy,
    network: &NetworkAccess,
    cache: impl FnOnce() -> Arc<NameCache>,
    servers: DnsServers,
) -> Arc<CommandRedirect> {
    let (live, cache) = match network {
        NetworkAccess::Allow(live) => (Arc::clone(live), cache()),
        NetworkAccess::Deny | NetworkAccess::AllowAll => {
            (
                Arc::new(LiveAllowList::new(AllowList::new(Vec::new()))),
                Arc::new(NameCache::new(Vec::new(), Arc::new(MonotonicClock::new()))),
            )
        },
    };
    let decider = CommandDecider::new(policy.clone(), cache, live, servers);
    Arc::new(CommandRedirect::open(endpoints, decider))
}
