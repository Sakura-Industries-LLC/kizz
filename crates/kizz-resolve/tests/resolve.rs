// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Host names, DNS server specs, the `resolv.conf` parser, the fake resolver and the
//! clocks, used as another crate's tests use them: through the public API of
//! `kizz-resolve` only.

#![allow(clippy::disallowed_macros, reason = "test code: the tests assert")]

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    thread,
    time::Duration,
};

use kizz_resolve::{
    Clock, DnsServer, DnsServerProblem, HostName, HostNameError, LookupError, MonotonicClock,
    NameLookup, Transport,
    fake::{FakeClock, FakeFailure, FakeLookup},
    nameservers,
};
#[cfg(test)]
use support::{host, ip, problem, server};

/// The helpers of the tests.
#[cfg(test)]
mod support {
    use std::net::IpAddr;

    use kizz_resolve::{DnsServer, DnsServerProblem, HostName};

    /// The host name `text`.
    pub fn host(text: &str) -> HostName {
        HostName::new(text).unwrap()
    }

    /// The address `text`.
    pub fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// The server of `spec`.
    pub fn server(spec: &str) -> DnsServer {
        DnsServer::parse(spec).unwrap()
    }

    /// The problem of the invalid `spec`, after checking that its message quotes it.
    pub fn problem(spec: &str) -> DnsServerProblem {
        let error = DnsServer::parse(spec).unwrap_err();
        assert_eq!(error.spec, spec);
        assert!(error.to_string().contains(&format!("`{spec}`")), "{error}");
        error.problem
    }
}

#[test]
fn host_names_are_lower_case_without_the_trailing_dot() {
    assert_eq!(host("Dogs.COM.").as_str(), "dogs.com");
    assert_eq!(host("localhost").to_string(), "localhost");
    assert_eq!(host("a-1.b2.example"), host("A-1.B2.EXAMPLE"));
    assert_eq!("x.y".parse::<HostName>().unwrap(), host("x.y"));
}

#[test]
fn invalid_host_names_are_refused() {
    assert_eq!(HostName::new(""), Err(HostNameError::Empty));
    assert_eq!(HostName::new("."), Err(HostNameError::Empty));
    for text in [
        "*.dogs.com",
        "dogs..com",
        "-dogs.com",
        "dogs-.com",
        "dogs com",
        "d\u{f6}.com",
        "[::1]",
    ] {
        assert!(
            matches!(HostName::new(text), Err(HostNameError::InvalidLabel { .. })),
            "{text}"
        );
    }
    assert_eq!(
        HostName::new("1.2.3.4"),
        Err(HostNameError::Numeric("1.2.3.4".to_owned()))
    );
    let long_label: String = std::iter::repeat_n('a', 64).collect();
    assert!(HostName::new(&format!("{long_label}.com")).is_err());
    let long_name = vec!["abcdefghi"; 26].join(".");
    assert_eq!(
        HostName::new(&long_name),
        Err(HostNameError::TooLong(long_name.clone()))
    );
}

#[test]
fn a_comma_list_of_the_design_parses_to_three_servers() {
    let servers = DnsServer::parse_list("doh:1.1.1.1,dot:9.9.9.9,8.8.8.8").unwrap();
    let parsed: Vec<_> = servers
        .iter()
        .map(|server| (server.transport(), server.address()))
        .collect();
    assert_eq!(parsed, [
        (Transport::Https, SocketAddr::new(ip("1.1.1.1"), 443)),
        (Transport::Tls, SocketAddr::new(ip("9.9.9.9"), 853)),
        (Transport::Plain, SocketAddr::new(ip("8.8.8.8"), 53)),
    ]);
}

#[test]
fn every_transport_has_its_default_port() {
    for (spec, transport, port) in [
        ("8.8.8.8", Transport::Plain, 53),
        ("udp:8.8.8.8", Transport::Udp, 53),
        ("tcp:8.8.8.8", Transport::Tcp, 53),
        ("dot:8.8.8.8", Transport::Tls, 853),
        ("doh:8.8.8.8", Transport::Https, 443),
        ("DoH:8.8.8.8", Transport::Https, 443),
        ("UDP:8.8.8.8", Transport::Udp, 53),
    ] {
        let server = server(spec);
        assert_eq!(server.transport(), transport, "{spec}");
        assert_eq!(server.address().port(), port, "{spec}");
        assert_eq!(server.tls_name(), None);
    }
    assert_eq!(Transport::DOH_PATH, "/dns-query");
}

#[test]
fn a_port_and_a_tls_name_are_taken() {
    let tcp = server("tcp:127.0.0.1:5353");
    assert_eq!(tcp.address(), SocketAddr::new(ip("127.0.0.1"), 5353));
    let dot = server("dot:9.9.9.9:8853#dns.quad9.net");
    assert_eq!(dot.address().port(), 8853);
    assert_eq!(dot.tls_name(), Some(&host("dns.quad9.net")));
    let doh = server("doh:1.1.1.1#Cloudflare-DNS.com");
    assert_eq!(doh.address().port(), 443);
    assert_eq!(doh.tls_name(), Some(&host("cloudflare-dns.com")));
    assert_eq!(doh.to_string(), "doh:1.1.1.1:443#cloudflare-dns.com");
    assert_eq!(server(" 8.8.8.8 ").to_string(), "8.8.8.8:53");
}

#[test]
fn ipv6_addresses_take_brackets_with_a_port() {
    let address = IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 1));
    assert_eq!(
        server("2001:db8::1").address(),
        SocketAddr::new(address, 53)
    );
    assert_eq!(
        server("[2001:db8::1]").address(),
        SocketAddr::new(address, 53)
    );
    assert_eq!(
        server("tcp:[2001:db8::1]:5353").address(),
        SocketAddr::new(address, 5353)
    );
    let dot = server("dot:[2001:db8::1]#dns.example");
    assert_eq!(dot.address(), SocketAddr::new(address, 853));
    assert_eq!(dot.to_string(), "dot:[2001:db8::1]:853#dns.example");
}

#[test]
fn each_invalid_spec_is_an_error_that_quotes_it() {
    assert_eq!(
        problem("9.9.9.9.9"),
        DnsServerProblem::Address("9.9.9.9.9".to_owned())
    );
    assert!(matches!(
        problem("dns.google"),
        DnsServerProblem::Address(_)
    ));
    assert!(matches!(
        problem("ftp:1.1.1.1"),
        DnsServerProblem::Address(_)
    ));
    assert!(matches!(
        problem("[2001:db8::1"),
        DnsServerProblem::Address(_)
    ));
    assert!(matches!(
        problem("[1.2.3.4]:53"),
        DnsServerProblem::Address(_)
    ));
    assert!(matches!(problem("[::1]53"), DnsServerProblem::Address(_)));
    assert!(matches!(
        problem("2001:db8::1:x"),
        DnsServerProblem::Address(_)
    ));
    assert_eq!(problem(""), DnsServerProblem::Empty);
    assert_eq!(problem("1.1.1.1:0"), DnsServerProblem::Port("0".to_owned()));
    assert_eq!(problem("1.1.1.1:"), DnsServerProblem::Port(String::new()));
    assert_eq!(
        problem("1.1.1.1:65536"),
        DnsServerProblem::Port("65536".to_owned())
    );
    assert_eq!(
        problem("1.1.1.1:+53"),
        DnsServerProblem::Port("+53".to_owned())
    );
    assert_eq!(
        problem("8.8.8.8#dns.google"),
        DnsServerProblem::NameWithoutTls
    );
    assert_eq!(
        problem("udp:8.8.8.8#dns.google"),
        DnsServerProblem::NameWithoutTls
    );
    assert_eq!(
        problem("tcp:8.8.8.8#dns.google"),
        DnsServerProblem::NameWithoutTls
    );
    assert!(matches!(problem("dot:8.8.8.8#"), DnsServerProblem::Name(_)));
    assert!(matches!(
        problem("doh:8.8.8.8#*.x"),
        DnsServerProblem::Name(_)
    ));
}

#[test]
fn a_comma_list_fails_on_its_first_bad_item() {
    assert_eq!(DnsServer::parse_list("  ").unwrap(), []);
    let error = DnsServer::parse_list("8.8.8.8,9.9.9.9.9,x").unwrap_err();
    assert_eq!(error.spec, "9.9.9.9.9");
    let error = DnsServer::parse_list("8.8.8.8,,1.1.1.1").unwrap_err();
    assert_eq!(error.problem, DnsServerProblem::Empty);
    assert_eq!(DnsServer::parse_list("8.8.8.8, tcp:1.1.1.1").unwrap(), [
        server("8.8.8.8"),
        server("tcp:1.1.1.1")
    ]);
}

#[test]
fn resolv_conf_gives_its_nameservers_in_order() {
    let text = "\
# Generated by NetworkManager
search example.com
; nameserver 10.0.0.1
nameserver 192.168.1.1 # the router
nameserver\t2001:db8::53
  nameserver fe80::1%eth0
nameserver 192.168.1.1
nameserver not-an-address
nameserver
nameservers 10.9.9.9
options rotate
";
    assert_eq!(nameservers(text), [
        ip("192.168.1.1"),
        ip("2001:db8::53"),
        ip("fe80::1")
    ]);
    assert_eq!(nameservers(""), Vec::<IpAddr>::new());
    assert_eq!(nameservers("search example.com\n"), Vec::<IpAddr>::new());
    assert_eq!(nameservers("nameserver 127.0.0.53"), [IpAddr::V4(
        Ipv4Addr::new(127, 0, 0, 53)
    )]);
}

/// The TTL of the fake's answers in the tests that do not look at it.
const TTL: Duration = Duration::from_secs(300);

#[test]
fn the_fake_answers_from_its_script_and_logs_each_call() {
    let fake = FakeLookup::new("fake")
        .answer(&host("dogs.com"), [ip("192.0.2.1"), ip("2001:db8::1")], TTL)
        .answer(&host("empty.example"), [], TTL)
        .fail_name(&host("slow.example"), FakeFailure::TimedOut);
    assert_eq!(fake.name(), "fake");
    let names = [
        host("dogs.com"),
        host("cats.com"),
        host("empty.example"),
        host("slow.example"),
    ];
    let answers = fake.lookup(&names);
    assert_eq!(answers, [
        Ok(BTreeMap::from([
            (ip("192.0.2.1"), TTL),
            (ip("2001:db8::1"), TTL)
        ])),
        Err(LookupError::NotFound {
            resolver: "fake".to_owned(),
            name: host("cats.com"),
        }),
        Err(LookupError::NotFound {
            resolver: "fake".to_owned(),
            name: host("empty.example"),
        }),
        Err(LookupError::TimedOut {
            resolver: "fake".to_owned(),
            name: host("slow.example"),
        }),
    ]);
    fake.lookup(&[host("dogs.com")]);
    assert_eq!(fake.calls(), [names.to_vec(), vec![host("dogs.com")]]);
}

#[test]
fn a_failing_fake_fails_every_name() {
    let fake = FakeLookup::new("broken")
        .answer(&host("dogs.com"), [ip("192.0.2.1")], TTL)
        .fail(FakeFailure::ServerFailure("refused".to_owned()));
    let answers = fake.lookup(&[host("dogs.com")]);
    let error = answers.into_iter().next().unwrap().unwrap_err();
    assert_eq!(error.resolver(), "broken");
    assert_eq!(error.name(), &host("dogs.com"));
    assert_eq!(
        error.to_string(),
        "broken: the lookup of dogs.com failed: refused"
    );
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn the_gate_holds_lookups_until_released() {
    let fake = FakeLookup::new("held").answer(&host("dogs.com"), [ip("192.0.2.1")], TTL);
    fake.hold();
    thread::scope(|scope| {
        let first = kizz_threads::spawn_scoped(scope, "lookup-1", "a held lookup", || {
            fake.lookup(&[host("dogs.com")])
        })
        .unwrap();
        let second = kizz_threads::spawn_scoped(scope, "lookup-2", "a held lookup", || {
            fake.lookup(&[host("dogs.com")])
        })
        .unwrap();
        assert!(fake.wait_for_waiting(2, Duration::from_secs(30)));
        assert_eq!(fake.waiting(), 2);
        assert_eq!(fake.calls().len(), 2);
        fake.release();
        for handle in [first, second] {
            let answers = handle.join().unwrap();
            assert_eq!(answers, [Ok(BTreeMap::from([(ip("192.0.2.1"), TTL)]))]);
        }
    });
    assert_eq!(fake.waiting(), 0);
    assert!(!fake.wait_for_waiting(1, Duration::from_millis(10)));
    assert_eq!(fake.lookup(&[host("dogs.com")]).len(), 1);
}

/// A sequence of answers gives each lookup of a name the next answer, each with its
/// own TTL, and repeats the last one; a scripted failure in the sequence fails that
/// lookup only; the turns of one name do not move those of another.
#[test]
fn the_fake_gives_a_sequence_of_answers_each_with_a_ttl() {
    let short = Duration::from_secs(10);
    let long = Duration::from_secs(600);
    let fake = FakeLookup::new("rotating")
        .then_answer(&host("dogs.com"), [ip("192.0.2.1")], short)
        .then_fail(&host("dogs.com"), FakeFailure::TimedOut)
        .then_answer(
            &host("dogs.com"),
            [ip("192.0.2.2"), ip("2001:db8::2")],
            long,
        )
        .answer(&host("cats.com"), [ip("192.0.2.9")], TTL);
    let dogs = || fake.lookup(&[host("dogs.com")]).into_iter().next().unwrap();
    assert_eq!(dogs(), Ok(BTreeMap::from([(ip("192.0.2.1"), short)])));
    assert_eq!(fake.lookup(&[host("cats.com"), host("dogs.com")]), [
        Ok(BTreeMap::from([(ip("192.0.2.9"), TTL)])),
        Err(LookupError::TimedOut {
            resolver: "rotating".to_owned(),
            name: host("dogs.com"),
        }),
    ]);
    let last = Ok(BTreeMap::from([
        (ip("192.0.2.2"), long),
        (ip("2001:db8::2"), long),
    ]));
    assert_eq!(dogs(), last);
    assert_eq!(dogs(), last);
    assert_eq!(fake.lookup(&[host("cats.com")]), [Ok(BTreeMap::from([(
        ip("192.0.2.9"),
        TTL
    )]))]);
    // `answer` replaces a sequence with one answer for every lookup.
    let fixed = FakeLookup::new("fixed")
        .then_answer(&host("dogs.com"), [ip("192.0.2.1")], short)
        .answer(&host("dogs.com"), [ip("192.0.2.3")], long);
    for _ in 0..2 {
        assert_eq!(fixed.lookup(&[host("dogs.com")]), [Ok(BTreeMap::from([(
            ip("192.0.2.3"),
            long
        )]))]);
    }
}

/// The fake clock starts at zero and moves only when the test advances it; the
/// real clock never goes back.
#[test]
fn the_clocks() {
    let fake = FakeClock::new();
    assert_eq!(fake.now(), Duration::ZERO);
    assert_eq!(fake.now(), Duration::ZERO);
    fake.advance(Duration::from_secs(15));
    fake.advance(Duration::from_millis(500));
    assert_eq!(fake.now(), Duration::from_millis(15_500));
    let clock: &dyn Clock = &fake;
    assert_eq!(clock.now(), Duration::from_millis(15_500));

    let real = MonotonicClock::new();
    let first = real.now();
    let second = real.now();
    assert!(second >= first);
}
