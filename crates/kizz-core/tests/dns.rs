// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tests of the answering policy of one command ([`CommandDecider`]): its verdict
//! for each policy and question, the grants that it adds to the command's live
//! allow-list before the verdict returns, and its record of names looked up.
//!
//! Each test uses the fake resolver ([`FakeLookup`]) and the fake clock
//! ([`FakeClock`]) of `kizz_resolve`, and opens no socket.

#![allow(
    clippy::assert_is_empty,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::unwrap_used,
    reason = "test code: the tests assert and unwrap"
)]

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use kizz_core::{
    CommandDecider, DnsServers, LookedUp, LookupOutcome, MAX_LOOKED_UP_NAMES, NameCache,
    NetworkPolicy, NetworkRule,
};
use kizz_resolve::{
    AddressRecord, AnsweredAddress, Decider, Forwarded, HostName, NameLookup, QueryTransport,
    Question, RecordType, RefusalReason, Verdict,
    fake::{FakeClock, FakeFailure, FakeLookup},
};
use kizz_trace::{CallKind, LiveAllowList, Protocol};

/// The TTL of the answers of the tests that do not look at it.
const TTL: Duration = Duration::from_secs(300);

/// The record type TXT, which is neither A nor AAAA.
const TXT: RecordType = RecordType(16);

/// The system nameserver of the tests.
const NAMESERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// A server that nothing allows.
const STRANGER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));

/// The IPv4 address `10.0.0.n`.
const fn ip(n: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
}

/// The IPv6 address `2001:db8::n`.
const fn ip6(n: u16) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, n))
}

/// `seconds` seconds.
const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// The host name of `text`.
fn name(text: &str) -> HostName {
    HostName::new(text).unwrap()
}

/// Port 53 of `server`, as the command asked it.
const fn asked(server: IpAddr) -> SocketAddr {
    SocketAddr::new(server, 53)
}

/// The policy of the rules `rules`.
fn rules(rules: &[&str]) -> NetworkPolicy {
    NetworkPolicy::Rules(
        rules
            .iter()
            .map(|rule| NetworkRule::parse(rule).unwrap())
            .collect(),
    )
}

/// The allowed DNS servers: `NAMESERVER` and the extra servers `extra`.
fn servers(extra: &[IpAddr]) -> DnsServers {
    DnsServers {
        system: vec![NAMESERVER],
        extra: extra.to_vec(),
    }
}

/// One command's decider with its parts.
struct Command {
    /// The decider.
    decider: CommandDecider,
    /// The command's live allow-list.
    live: Arc<LiveAllowList>,
    /// The resolver behind the name cache.
    resolver: Arc<FakeLookup>,
    /// The clock of the name cache.
    clock: Arc<FakeClock>,
    /// The name cache.
    cache: Arc<NameCache>,
}

impl Command {
    /// The decider of a command under `policy`, with the allowed servers
    /// `servers` and a cache over `resolver`, whose list is activated as the
    /// engine does: the step's names warmed first.
    fn new(
        policy: NetworkPolicy,
        servers: DnsServers,
        resolver: FakeLookup,
    ) -> Self {
        let resolver = Arc::new(resolver);
        let clock = Arc::new(FakeClock::new());
        let lookup: Arc<dyn NameLookup> = Arc::<FakeLookup>::clone(&resolver);
        let cache = Arc::new(NameCache::new(
            vec![lookup],
            Arc::<FakeClock>::clone(&clock),
        ));
        if let NetworkPolicy::Rules(rules) = &policy {
            assert!(
                cache
                    .warm(rules.iter().map(|rule| &rule.host))
                    .unwrap()
                    .is_empty()
            );
        }
        let live = policy.activate(&cache).unwrap();
        let decider = CommandDecider::new(policy, Arc::clone(&cache), Arc::clone(&live), servers);
        Self {
            decider,
            live,
            resolver,
            clock,
            cache,
        }
    }

    /// The verdict for `text` of type `record_type`, asked of `server` over UDP.
    fn ask(
        &self,
        server: IpAddr,
        text: &str,
        record_type: RecordType,
    ) -> Verdict {
        self.decider.decide(
            asked(server),
            QueryTransport::Udp,
            &Question::new(text, record_type),
        )
    }

    /// The record of `text`.
    fn record(
        &self,
        text: &str,
    ) -> LookedUp {
        self.decider
            .lookups()
            .into_iter()
            .find(|record| record.name == text)
            .unwrap()
    }

    /// Whether the live list lets a TCP `connect` reach `address` on `port`.
    fn tcp(
        &self,
        address: IpAddr,
        port: u16,
    ) -> bool {
        self.live.allows(
            CallKind::Connect,
            Some(Protocol::Tcp),
            SocketAddr::new(address, port),
        )
    }

    /// Whether the live list lets a UDP send reach `address` on `port`.
    fn udp(
        &self,
        address: IpAddr,
        port: u16,
    ) -> bool {
        self.live.allows(
            CallKind::Send,
            Some(Protocol::Udp),
            SocketAddr::new(address, port),
        )
    }

    /// The names that the live list's grants give for `address`.
    fn names(
        &self,
        address: IpAddr,
    ) -> Vec<String> {
        self.live
            .names(address)
            .iter()
            .map(ToString::to_string)
            .collect()
    }
}

/// The answer of `addresses`, each with the TTL `ttl`.
fn answer(
    addresses: &[IpAddr],
    ttl: Duration,
) -> Verdict {
    Verdict::Answer(
        addresses
            .iter()
            .map(|address| {
                AnsweredAddress {
                    address: *address,
                    ttl,
                }
            })
            .collect(),
    )
}

/// The record of `text` with `count`, `addresses` and `outcome`.
fn looked_up(
    text: &str,
    count: u64,
    addresses: &[IpAddr],
    outcome: LookupOutcome,
) -> LookedUp {
    LookedUp {
        name: text.to_owned(),
        count,
        addresses: addresses.iter().copied().collect(),
        outcome,
    }
}

/// Under `network=False` every question is refused, nothing is looked up, and
/// nothing is granted.
#[test]
fn network_false_refuses_every_question() {
    let command = Command::new(
        NetworkPolicy::Deny,
        servers(&[]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    for record_type in [RecordType::A, RecordType::AAAA, TXT] {
        assert_eq!(
            command.ask(NAMESERVER, "dogs.com", record_type),
            Verdict::Refuse(RefusalReason::NetworkFalse)
        );
    }
    assert!(command.resolver.calls().is_empty());
    assert!(command.live.is_empty());
    assert_eq!(command.decider.lookups(), vec![looked_up(
        "dogs.com",
        3,
        &[],
        LookupOutcome::Refused(RefusalReason::NetworkFalse)
    )]);
}

/// A listed name's A and AAAA questions are answered from the cache with the
/// time left, whatever server was asked; every address is granted with each
/// rule that names the name before the verdict returns.
#[test]
fn a_listed_name_is_answered_and_granted() {
    let command = Command::new(
        rules(&["TCP:Dogs.com.:443", "UDP:dogs.com:8443", "TCP:cats.com:22"]),
        servers(&[]),
        FakeLookup::new("fake")
            .answer(&name("dogs.com"), [ip(1), ip6(1)], TTL)
            .answer(&name("cats.com"), [ip(2)], TTL),
    );
    command.clock.advance(Duration::from_millis(100_500));
    assert_eq!(
        command.ask(STRANGER, "DOGS.com.", RecordType::A),
        answer(&[ip(1)], secs(199))
    );
    assert!(command.tcp(ip(1), 443));
    assert!(command.udp(ip(1), 8443));
    assert!(!command.tcp(ip(1), 22));
    assert!(!command.udp(ip(1), 443));
    assert_eq!(command.names(ip(1)), vec!["dogs.com".to_owned()]);
    assert_eq!(
        command.ask(NAMESERVER, "dogs.com", RecordType::AAAA),
        answer(&[ip6(1)], secs(199))
    );
    assert!(command.tcp(ip6(1), 443));
    assert!(command.udp(ip6(1), 8443));
    assert_eq!(command.resolver.calls(), vec![vec![
        name("cats.com"),
        name("dogs.com")
    ]]);
    assert_eq!(command.decider.lookups(), vec![looked_up(
        "dogs.com",
        2,
        &[ip(1), ip6(1)],
        LookupOutcome::Answered
    )]);
}

/// The time left is in whole seconds, at least 1: here the refetch at half the
/// TTL fails, so the cache keeps the first answer until it expires.
#[test]
fn the_time_left_is_at_least_one_second() {
    let command = Command::new(
        rules(&["dogs.com"]),
        servers(&[]),
        FakeLookup::new("fake")
            .answer(&name("dogs.com"), [ip(1)], secs(40))
            .then_fail(&name("dogs.com"), FakeFailure::NotFound),
    );
    command.clock.advance(Duration::from_millis(20_500));
    assert_eq!(
        command.ask(NAMESERVER, "dogs.com", RecordType::A),
        answer(&[ip(1)], secs(19))
    );
    command.clock.advance(Duration::from_millis(19_200));
    assert_eq!(
        command.cache.time_left(&name("dogs.com")),
        Some([(ip(1), Duration::from_millis(300))].into())
    );
    assert_eq!(
        command.ask(NAMESERVER, "dogs.com", RecordType::A),
        answer(&[ip(1)], secs(1))
    );
}

/// A listed name with no address of the asked family gets an empty answer, not a
/// refusal.
#[test]
fn no_address_of_the_family_is_an_empty_answer() {
    let command = Command::new(
        rules(&["dogs.com", "10.1.2.3"]),
        servers(&[]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    assert_eq!(
        command.ask(NAMESERVER, "dogs.com", RecordType::AAAA),
        Verdict::Answer(Vec::new())
    );
    assert_eq!(
        command.record("dogs.com"),
        looked_up("dogs.com", 1, &[], LookupOutcome::Answered)
    );
}

/// A listed name asked five times, with three search-domain variants refused as
/// unlisted, gives one record with the count 5 and three refused records.
#[test]
fn each_name_is_recorded_once_with_its_count() {
    let command = Command::new(
        rules(&["dogs.com"]),
        servers(&[]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    for variant in ["dogs.com.lan", "dogs.com.home.arpa", "dogs.com.corp"] {
        assert_eq!(
            command.ask(NAMESERVER, variant, RecordType::A),
            Verdict::Refuse(RefusalReason::Unlisted)
        );
    }
    for _ in 0..5 {
        assert_eq!(
            command.ask(NAMESERVER, "dogs.com", RecordType::A),
            answer(&[ip(1)], TTL)
        );
    }
    let unlisted = LookupOutcome::Refused(RefusalReason::Unlisted);
    assert_eq!(command.decider.lookups(), vec![
        looked_up("dogs.com", 5, &[ip(1)], LookupOutcome::Answered),
        looked_up("dogs.com.corp", 1, &[], unlisted),
        looked_up("dogs.com.home.arpa", 1, &[], unlisted),
        looked_up("dogs.com.lan", 1, &[], unlisted),
    ]);
    // The name was looked up once, when the step's names were warmed.
    assert_eq!(command.resolver.calls(), vec![vec![name("dogs.com")]]);
}

/// Under a list an unlisted name is refused, whatever its type and whatever
/// server was asked; it is not looked up, and nothing is granted.
#[test]
fn an_unlisted_name_is_refused() {
    let command = Command::new(
        rules(&["dogs.com", "UDP:192.0.2.1:53"]),
        servers(&[]),
        FakeLookup::new("fake")
            .answer(&name("dogs.com"), [ip(1)], TTL)
            .answer(&name("cats.com"), [ip(2)], TTL),
    );
    let entries = command.live.entries();
    for record_type in [RecordType::A, TXT] {
        assert_eq!(
            command.ask(NAMESERVER, "cats.com", record_type),
            Verdict::Refuse(RefusalReason::Unlisted)
        );
    }
    assert_eq!(command.live.entries(), entries);
    assert_eq!(command.resolver.calls(), vec![vec![name("dogs.com")]]);
    assert_eq!(
        command.record("cats.com"),
        looked_up(
            "cats.com",
            2,
            &[],
            LookupOutcome::Refused(RefusalReason::Unlisted)
        )
    );
}

/// Under a list a listed name's question of another type is forwarded to the
/// asked server when it is allowed (a system nameserver, an extra server, or an
/// address that a rule allows on port 53 for the query's protocol), else to the
/// first system nameserver; with no system nameserver it is refused.
#[test]
fn another_type_is_forwarded_to_an_allowed_server() {
    let extra = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5));
    let ruled = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 53));
    let lookup = || FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL);
    let policy = rules(&["dogs.com", "UDP:203.0.113.53:53"]);
    let command = Command::new(policy.clone(), servers(&[extra]), lookup());
    let forward = |server| Verdict::Forward(asked(server));
    for server in [NAMESERVER, extra, ruled] {
        assert_eq!(command.ask(server, "dogs.com", TXT), forward(server));
    }
    assert_eq!(command.ask(STRANGER, "dogs.com", TXT), forward(NAMESERVER));
    let question = Question::new("dogs.com", RecordType::HTTPS);
    assert_eq!(
        command
            .decider
            .decide(asked(ruled), QueryTransport::Tcp, &question),
        forward(NAMESERVER),
        "the rule allows UDP only"
    );
    assert_eq!(
        command.record("dogs.com"),
        looked_up("dogs.com", 5, &[], LookupOutcome::Answered)
    );

    let alone = Command::new(policy, DnsServers::default(), lookup());
    assert_eq!(
        alone.ask(STRANGER, "dogs.com", TXT),
        Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer)
    );
    assert_eq!(alone.ask(ruled, "dogs.com", TXT), forward(ruled));
}

/// Every forward goes to the upstream port of the test seam.
#[test]
fn a_forward_goes_to_the_upstream_port() {
    let resolver: Arc<dyn NameLookup> = Arc::new(FakeLookup::new("fake"));
    let cache = Arc::new(NameCache::new(vec![resolver], Arc::new(FakeClock::new())));
    let decider = CommandDecider::new(
        NetworkPolicy::AllowAll,
        cache,
        Arc::new(LiveAllowList::default()),
        servers(&[]),
    )
    .with_upstream_port(5353);
    assert_eq!(
        decider.decide(
            asked(NAMESERVER),
            QueryTransport::Udp,
            &Question::new("dogs.com", RecordType::A)
        ),
        Verdict::Forward(SocketAddr::new(NAMESERVER, 5353))
    );
}

/// Under `network=True` every question is forwarded to the asked server when it
/// is a system nameserver or an extra server, and refused otherwise; a forwarded
/// answer is recorded but grants nothing.
#[test]
fn network_true_forwards_to_an_allowed_server_only() {
    let extra = IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 0x53));
    let command = Command::new(
        NetworkPolicy::AllowAll,
        servers(&[extra]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    for server in [NAMESERVER, extra] {
        assert_eq!(
            command.ask(server, "dogs.com", RecordType::A),
            Verdict::Forward(asked(server))
        );
    }
    assert_eq!(
        command.ask(STRANGER, "cats.com", TXT),
        Verdict::Refuse(RefusalReason::NotAnAllowedDnsServer)
    );
    command.decider.forwarded(
        asked(NAMESERVER),
        &Question::new("dogs.com", RecordType::A),
        &Forwarded {
            addresses: vec![AddressRecord {
                owner: "dogs.com".to_owned(),
                address: ip(7),
                ttl: TTL,
            }],
            aliases: vec!["cdn.dogs.net".to_owned()],
            hints: vec![ip(8)],
            ..Forwarded::default()
        },
    );
    assert!(command.live.is_empty());
    assert!(command.resolver.calls().is_empty());
    assert_eq!(command.decider.lookups(), vec![
        looked_up(
            "cats.com",
            1,
            &[],
            LookupOutcome::Refused(RefusalReason::NotAnAllowedDnsServer)
        ),
        looked_up("dogs.com", 2, &[ip(7), ip(8)], LookupOutcome::Answered),
    ]);
}

/// An alias is allowed only after an allowed name's forwarded answer named it,
/// with that name's rules; its addresses, the answer's addresses and the hints
/// are granted with those rules before `forwarded` returns.
#[test]
fn an_alias_is_allowed_after_an_allowed_answer_names_it() {
    let command = Command::new(
        rules(&["TCP:dogs.com:443"]),
        servers(&[]),
        FakeLookup::new("fake")
            .answer(&name("dogs.com"), [ip(1)], TTL)
            .answer(&name("cdn.dogs.net"), [ip(9)], TTL),
    );
    assert_eq!(
        command.ask(NAMESERVER, "cdn.dogs.net", RecordType::A),
        Verdict::Refuse(RefusalReason::Unlisted)
    );
    assert!(!command.tcp(ip(9), 443));
    let https = Question::new("dogs.com", RecordType::HTTPS);
    assert_eq!(
        command
            .decider
            .decide(asked(NAMESERVER), QueryTransport::Udp, &https),
        Verdict::Forward(asked(NAMESERVER))
    );
    command
        .decider
        .forwarded(asked(NAMESERVER), &https, &Forwarded {
            addresses: vec![AddressRecord {
                owner: "cdn.dogs.net".to_owned(),
                address: ip(7),
                ttl: TTL,
            }],
            aliases: vec!["cdn.dogs.net".to_owned()],
            hints: vec![ip(8), ip6(8)],
            ..Forwarded::default()
        });
    assert!(command.tcp(ip(7), 443));
    assert!(!command.udp(ip(7), 443));
    assert_eq!(command.names(ip(7)), vec!["cdn.dogs.net".to_owned()]);
    for hint in [ip(8), ip6(8)] {
        assert!(command.tcp(hint, 443));
        assert!(!command.tcp(hint, 80));
        assert_eq!(command.names(hint), vec!["dogs.com".to_owned()]);
    }
    assert_eq!(
        command.ask(STRANGER, "CDN.dogs.net.", RecordType::A),
        answer(&[ip(9)], TTL)
    );
    assert!(command.tcp(ip(9), 443));
    assert_eq!(
        command.record("cdn.dogs.net"),
        looked_up("cdn.dogs.net", 2, &[ip(9)], LookupOutcome::Answered)
    );
    assert_eq!(
        command.record("dogs.com"),
        looked_up(
            "dogs.com",
            1,
            &[ip(7), ip(8), ip6(8)],
            LookupOutcome::Answered
        )
    );
    // An alias of an alias gets the rules of the name the chain started from.
    command.decider.forwarded(
        asked(NAMESERVER),
        &Question::new("cdn.dogs.net", TXT),
        &Forwarded {
            aliases: vec!["edge.example".to_owned()],
            ..Forwarded::default()
        },
    );
    assert_eq!(
        command.ask(NAMESERVER, "edge.example", TXT),
        Verdict::Forward(asked(NAMESERVER))
    );
}

/// The hints and addresses of an answer for an unlisted name are not granted,
/// and its aliases are not allowed, since the question was refused.
#[test]
fn an_unlisted_answer_grants_nothing() {
    let command = Command::new(
        rules(&["TCP:dogs.com:443"]),
        servers(&[]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    let https = Question::new("cats.com", RecordType::HTTPS);
    assert_eq!(
        command
            .decider
            .decide(asked(NAMESERVER), QueryTransport::Udp, &https),
        Verdict::Refuse(RefusalReason::Unlisted)
    );
    let entries = command.live.entries();
    command
        .decider
        .forwarded(asked(NAMESERVER), &https, &Forwarded {
            addresses: vec![AddressRecord {
                owner: "cats.com".to_owned(),
                address: ip(7),
                ttl: TTL,
            }],
            aliases: vec!["cdn.cats.net".to_owned()],
            hints: vec![ip(8)],
            ..Forwarded::default()
        });
    assert_eq!(command.live.entries(), entries);
    assert_eq!(
        command.ask(NAMESERVER, "cdn.cats.net", RecordType::A),
        Verdict::Refuse(RefusalReason::Unlisted)
    );
}

/// A name whose answer is due is looked up again through the cache once,
/// although two questions for it arrive together.
#[test]
fn a_due_name_is_looked_up_once_for_two_questions() {
    let command = Command::new(
        rules(&["dogs.com"]),
        servers(&[]),
        FakeLookup::new("fake")
            .answer(&name("dogs.com"), [ip(1)], secs(100))
            .then_answer(&name("dogs.com"), [ip(2)], secs(100)),
    );
    command.clock.advance(secs(60));
    command.resolver.hold();
    let (one, two) = std::thread::scope(|scope| {
        let ask = || command.ask(NAMESERVER, "dogs.com", RecordType::A);
        let one =
            kizz_threads::spawn_scoped(scope, "kizz-test", "the first question", ask).unwrap();
        assert!(command.resolver.wait_for_waiting(1, secs(30)));
        let two =
            kizz_threads::spawn_scoped(scope, "kizz-test", "the second question", ask).unwrap();
        command.resolver.release();
        (one.join().unwrap(), two.join().unwrap())
    });
    let expected = Verdict::Answer(vec![
        AnsweredAddress {
            address: ip(1),
            ttl: secs(40),
        },
        AnsweredAddress {
            address: ip(2),
            ttl: secs(100),
        },
    ]);
    assert_eq!(one, expected);
    assert_eq!(two, expected);
    assert_eq!(command.resolver.calls(), vec![
        vec![name("dogs.com")],
        vec![name("dogs.com")]
    ]);
    assert!(command.tcp(ip(2), 443));
    assert_eq!(command.record("dogs.com").count, 2);
}

/// A decision waits for a lookup that another caller started no longer than its
/// patience, and then answers from what the cache holds.
#[test]
fn a_decision_waits_for_another_lookup_within_its_patience() {
    let resolver = Arc::new(FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL));
    let lookup: Arc<dyn NameLookup> = Arc::<FakeLookup>::clone(&resolver);
    let cache = Arc::new(NameCache::new(vec![lookup], Arc::new(FakeClock::new())));
    let decider = CommandDecider::new(
        rules(&["dogs.com"]),
        Arc::clone(&cache),
        Arc::new(LiveAllowList::default()),
        servers(&[]),
    )
    .with_patience(Duration::from_millis(50));
    resolver.hold();
    std::thread::scope(|scope| {
        let step = kizz_threads::spawn_scoped(scope, "kizz-test", "a step's warm", || {
            cache.warm(&[kizz_core::RuleHost::Name("dogs.com".to_owned())])
        })
        .unwrap();
        assert!(resolver.wait_for_waiting(1, secs(30)));
        let started = Instant::now();
        assert_eq!(
            decider.decide(
                asked(NAMESERVER),
                QueryTransport::Udp,
                &Question::new("dogs.com", RecordType::A)
            ),
            Verdict::Answer(Vec::new())
        );
        assert!(started.elapsed() < secs(30));
        resolver.release();
        assert!(step.join().unwrap().unwrap().is_empty());
    });
    assert_eq!(
        decider.decide(
            asked(NAMESERVER),
            QueryTransport::Udp,
            &Question::new("dogs.com", RecordType::A)
        ),
        answer(&[ip(1)], TTL)
    );
    assert_eq!(resolver.calls(), vec![vec![name("dogs.com")]]);
}

/// The record of one command holds at most `MAX_LOOKED_UP_NAMES` names: past
/// them, a lookup of a name that it does not hold counts in the overflow
/// counter instead, once for each lookup, and a name that it holds keeps
/// counting; every verdict and grant is the same as without the cap.
#[test]
fn the_record_of_names_is_capped_and_counts_the_rest() {
    let command = Command::new(
        rules(&["TCP:dogs.com:443"]),
        servers(&[]),
        FakeLookup::new("fake").answer(&name("dogs.com"), [ip(1)], TTL),
    );
    let unlisted = Verdict::Refuse(RefusalReason::Unlisted);
    for index in 0..MAX_LOOKED_UP_NAMES {
        assert_eq!(
            command.ask(NAMESERVER, &format!("n{index:04}.example"), RecordType::A),
            unlisted
        );
    }
    assert_eq!(MAX_LOOKED_UP_NAMES, 1024);
    assert_eq!(command.decider.lookups().len(), MAX_LOOKED_UP_NAMES);
    assert_eq!(command.decider.lookups_omitted(), 0);
    // Past the cap: a refused name, asked twice, and a listed name, answered
    // and granted as without the cap.
    for _ in 0..2 {
        assert_eq!(
            command.ask(NAMESERVER, "over.example", RecordType::A),
            unlisted
        );
    }
    assert_eq!(
        command.ask(NAMESERVER, "dogs.com", RecordType::A),
        answer(&[ip(1)], TTL)
    );
    assert!(command.tcp(ip(1), 443));
    assert_eq!(command.names(ip(1)), vec!["dogs.com".to_owned()]);
    // A name in the record keeps counting, and not in the counter.
    assert_eq!(command.ask(NAMESERVER, "n0000.example", TXT), unlisted);
    let lookups = command.decider.lookups();
    assert_eq!(lookups.len(), MAX_LOOKED_UP_NAMES);
    assert!(
        lookups
            .iter()
            .all(|record| record.name.starts_with('n') && record.name.ends_with(".example"))
    );
    assert_eq!(
        command.record("n0000.example"),
        looked_up(
            "n0000.example",
            2,
            &[],
            LookupOutcome::Refused(RefusalReason::Unlisted)
        )
    );
    assert_eq!(command.decider.lookups_omitted(), 3);
}
