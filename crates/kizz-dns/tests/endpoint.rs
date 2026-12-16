// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The endpoint of one command, against a scripted decider and a fake upstream DNS
//! server that the tests start on loopback: answers, refusals and forwards over UDP
//! and TCP, on `127.0.0.1` and on `[::1]` where the machine has it; the call of
//! `forwarded` before the reply; a listener for each server; SERVFAIL for an upstream
//! that never answers; truncation over UDP; and the ports closed after a drop. No
//! test sends a packet off the machine.

#![allow(clippy::disallowed_macros, reason = "test code: the tests assert")]

use std::{
    io::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use hickory_proto::{
    op::ResponseCode,
    rr::{RData, Record, RecordType as HickoryType, rdata::A},
};
use kizz_dns::{DnsEndpoints, endpoint::MAX_LISTENERS};
use kizz_resolve::{
    AddressRecord, AnsweredAddress, EndpointFactory, Forwarded, QueryTransport, Question,
    RecordType, RefusalReason, Verdict,
    fake::{DeciderCall, ScriptedDecider},
};
#[cfg(test)]
use support::{
    Mode, SlowForwarded, Upstream, ask_tcp, ask_udp, has_ipv6_loopback, name, parsed, query,
    query_with_edns,
};

/// The forward timeout of the tests' endpoints.
const FORWARD: Duration = Duration::from_millis(400);

/// The idle TCP timeout of the tests' endpoints.
const IDLE: Duration = Duration::from_secs(5);

/// The fake upstream server, the clients and the decider of the tests.
#[cfg(test)]
mod support {
    use std::{
        io::{Read, Write},
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use hickory_proto::{
        op::{Edns, Message, MessageType, OpCode, Query},
        rr::{
            Name, RData, Record, RecordType as HickoryType,
            rdata::{
                A, AAAA, CNAME, HTTPS, SVCB,
                svcb::{IpHint, SvcParamKey, SvcParamValue},
            },
        },
    };
    use kizz_resolve::{
        Decider, Forwarded, QueryTransport, Question, Verdict, fake::ScriptedDecider,
    };

    /// How long a client of the tests waits for a reply.
    const CLIENT_WAIT: Duration = Duration::from_secs(3);

    /// What the fake upstream answers.
    #[derive(Clone, Copy, Debug)]
    pub enum Mode {
        /// A CNAME to `edge.example.net`, its A record, and an HTTPS record with
        /// both hints.
        Answer,
        /// 80 A records, more than 512 bytes.
        Large,
        /// Nothing at all.
        Silent,
    }

    /// A fake upstream DNS server on loopback, over UDP and TCP on one port.
    pub struct Upstream {
        /// Its address.
        pub address: SocketAddr,
        /// Every response it sent, in order.
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Upstream {
        /// Start a server of `mode` on the loopback address `ip`.
        pub fn start(
            ip: IpAddr,
            mode: Mode,
        ) -> Self {
            let (udp, tcp) = (0..50)
                .find_map(|_| {
                    let udp = UdpSocket::bind(SocketAddr::new(ip, 0)).ok()?;
                    let tcp = TcpListener::bind(udp.local_addr().ok()?).ok()?;
                    Some((udp, tcp))
                })
                .unwrap();
            let address = udp.local_addr().unwrap();
            let sent = Arc::new(Mutex::new(Vec::new()));
            let udp_sent = Arc::clone(&sent);
            spawn("test-upstream-udp", move || {
                let mut buffer = vec![0_u8; 65_535];
                while let Ok((length, client)) = udp.recv_from(&mut buffer) {
                    if let Some(response) = respond(&buffer[..length], mode) {
                        kizz_threads::lock(&udp_sent, "the sent responses")
                            .unwrap()
                            .push(response.clone());
                        drop(udp.send_to(&response, client));
                    }
                }
            });
            let tcp_sent = Arc::clone(&sent);
            spawn("test-upstream-tcp", move || {
                for stream in tcp.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let sent = Arc::clone(&tcp_sent);
                    spawn("test-upstream-conn", move || {
                        while let Some(query) = read_framed(&mut stream) {
                            if let Some(response) = respond(&query, mode) {
                                kizz_threads::lock(&sent, "the sent responses")
                                    .unwrap()
                                    .push(response.clone());
                                if stream.write_all(&framed(&response)).is_err() {
                                    return;
                                }
                            }
                        }
                    });
                }
            });
            Self { address, sent }
        }

        /// The last response it sent.
        pub fn last_sent(&self) -> Vec<u8> {
            kizz_threads::lock(&self.sent, "the sent responses")
                .unwrap()
                .last()
                .unwrap()
                .clone()
        }
    }

    /// Start a thread of the tests, named `name`, that runs `work`.
    fn spawn(
        name: &str,
        work: impl FnOnce() + Send + 'static,
    ) {
        drop(kizz_threads::spawn(name, "a thread of a test DNS server", work).unwrap());
    }

    /// The upstream's response of `mode` to the bytes `query`.
    fn respond(
        query: &[u8],
        mode: Mode,
    ) -> Option<Vec<u8>> {
        let message = Message::from_vec(query).ok()?;
        let owner = message.queries.first()?.name.clone();
        let mut response = message.into_response();
        match mode {
            Mode::Silent => return None,
            Mode::Answer => {
                let edge = name("edge.example.net.");
                response.add_answer(Record::from_rdata(
                    owner.clone(),
                    300,
                    RData::CNAME(CNAME(edge.clone())),
                ));
                response.add_answer(Record::from_rdata(
                    edge,
                    30,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 7))),
                ));
                response.add_answer(Record::from_rdata(
                    owner,
                    300,
                    RData::HTTPS(HTTPS(SVCB::new(1, name("."), vec![
                        (
                            SvcParamKey::Ipv4Hint,
                            SvcParamValue::Ipv4Hint(IpHint(vec![A(Ipv4Addr::new(192, 0, 2, 10))])),
                        ),
                        (
                            SvcParamKey::Ipv6Hint,
                            SvcParamValue::Ipv6Hint(IpHint(vec![AAAA(Ipv6Addr::new(
                                0x2001, 0xDB8, 0, 0, 0, 0, 0, 0x10,
                            ))])),
                        ),
                    ]))),
                ));
            },
            Mode::Large => {
                for last in 0..80_u8 {
                    response.add_answer(Record::from_rdata(
                        owner.clone(),
                        60,
                        RData::A(A(Ipv4Addr::new(192, 0, 2, last))),
                    ));
                }
            },
        }
        response.to_vec().ok()
    }

    /// The name `text`, which is valid.
    pub fn name(text: &str) -> Name {
        Name::from_ascii(text).unwrap()
    }

    /// A query with `id` for `text` and type `kind`, without EDNS.
    pub fn query(
        id: u16,
        text: &str,
        kind: HickoryType,
    ) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        message.metadata.recursion_desired = true;
        message.add_query(Query::query(name(text), kind));
        message.to_vec().unwrap()
    }

    /// A query with `id` for `text` and type `kind`, with EDNS and `size`.
    pub fn query_with_edns(
        id: u16,
        text: &str,
        kind: HickoryType,
        size: u16,
    ) -> Vec<u8> {
        let mut message = Message::from_vec(&query(id, text, kind)).unwrap();
        let mut edns = Edns::new();
        edns.set_max_payload(size);
        message.set_edns(edns);
        message.to_vec().unwrap()
    }

    /// The reply bytes `reply`, parsed.
    pub fn parsed(reply: &[u8]) -> Message {
        Message::from_vec(reply).unwrap()
    }

    /// `message` with its two-byte length.
    fn framed(message: &[u8]) -> Vec<u8> {
        let mut framed = u16::try_from(message.len()).unwrap().to_be_bytes().to_vec();
        framed.extend_from_slice(message);
        framed
    }

    /// The next message of `stream`, or `None` at its end.
    fn read_framed(stream: &mut TcpStream) -> Option<Vec<u8>> {
        let mut length = [0_u8; 2];
        stream.read_exact(&mut length).ok()?;
        let mut message = vec![0_u8; usize::from(u16::from_be_bytes(length))];
        stream.read_exact(&mut message).ok()?;
        Some(message)
    }

    /// The reply of `endpoint` to the datagram `query`, or `None` when none came.
    pub fn ask_udp(
        endpoint: SocketAddr,
        query: &[u8],
    ) -> Option<Vec<u8>> {
        let local = SocketAddr::new(endpoint.ip(), 0);
        let socket = UdpSocket::bind(local).unwrap();
        socket.set_read_timeout(Some(CLIENT_WAIT)).unwrap();
        socket.send_to(query, endpoint).ok()?;
        let mut buffer = vec![0_u8; 65_535];
        let (length, _) = socket.recv_from(&mut buffer).ok()?;
        Some(buffer[..length].to_vec())
    }

    /// The replies of `endpoint` to `queries`, sent in turn over one connection.
    pub fn ask_tcp(
        endpoint: SocketAddr,
        queries: &[Vec<u8>],
    ) -> Vec<Vec<u8>> {
        let mut stream = TcpStream::connect(endpoint).unwrap();
        stream.set_read_timeout(Some(CLIENT_WAIT)).unwrap();
        queries
            .iter()
            .map(|query| {
                stream.write_all(&framed(query)).unwrap();
                read_framed(&mut stream).unwrap()
            })
            .collect()
    }

    /// Whether the machine has the IPv6 loopback address.
    pub fn has_ipv6_loopback() -> bool {
        UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)).is_ok()
    }

    /// A scripted decider whose `forwarded` takes a while before it logs, so that a
    /// reply sent before it returned would arrive before the log holds it.
    #[derive(Debug)]
    pub struct SlowForwarded(pub ScriptedDecider);

    impl Decider for SlowForwarded {
        fn decide(
            &self,
            server: SocketAddr,
            transport: QueryTransport,
            question: &Question,
        ) -> Verdict {
            self.0.decide(server, transport, question)
        }

        fn forwarded(
            &self,
            server: SocketAddr,
            question: &Question,
            answer: &Forwarded,
        ) {
            std::thread::sleep(Duration::from_millis(300));
            self.0.forwarded(server, question, answer);
        }
    }
}

/// Write `text` to standard error as a notice.
fn notice(text: &str) {
    drop(writeln!(std::io::stderr(), "NOTICE: {text}"));
}

/// A factory with the tests' timeouts.
fn factory() -> DnsEndpoints {
    DnsEndpoints::new().with_timeouts(FORWARD, IDLE)
}

/// The loopback addresses of the machine: `127.0.0.1`, and `[::1]` if it has it.
fn loopback_addresses() -> Vec<IpAddr> {
    let mut loopback_addresses = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
    if has_ipv6_loopback() {
        loopback_addresses.push(IpAddr::V6(Ipv6Addr::LOCALHOST));
    } else {
        notice("this machine has no [::1]; the IPv6 cases are skipped");
    }
    loopback_addresses
}

/// A documentation address of the family of `ip`, as the original server.
fn server_like(ip: IpAddr) -> SocketAddr {
    match ip {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)), 53),
        IpAddr::V6(_) => {
            SocketAddr::new(
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 0x53)),
                53,
            )
        },
    }
}

/// The synthesized answer, REFUSED and the upstream's response byte for byte, over
/// UDP and TCP, on each loopback family.
#[test]
fn a_client_gets_the_answer_the_refusal_and_the_upstream_response() {
    for ip in loopback_addresses() {
        let upstream = Upstream::start(ip, Mode::Answer);
        let decider = Arc::new(
            ScriptedDecider::new(Verdict::Refuse(RefusalReason::Unlisted))
                .verdict(
                    Question::new("answer.test", RecordType::A),
                    Verdict::Answer(vec![AnsweredAddress {
                        address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
                        ttl: Duration::from_secs(60),
                    }]),
                )
                .verdict(
                    Question::new("forward.test", RecordType::A),
                    Verdict::Forward(upstream.address),
                ),
        );
        let factory = factory();
        let endpoint = factory.open(decider.clone());
        let server = server_like(ip);
        let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
        let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();
        assert_eq!(udp.ip(), ip);
        assert_eq!(tcp.ip(), ip);

        let queries = [
            query(1, "Answer.test.", HickoryType::A),
            query(2, "refused.test.", HickoryType::A),
            query(3, "forward.test.", HickoryType::A),
        ];
        let over_udp: Vec<Vec<u8>> = queries
            .iter()
            .map(|query| ask_udp(udp, query).unwrap())
            .collect();
        let upstream_udp = upstream.last_sent();
        let over_tcp = ask_tcp(tcp, &queries);
        let upstream_tcp = upstream.last_sent();

        for (replies, upstream_response) in [(over_udp, upstream_udp), (over_tcp, upstream_tcp)] {
            let answer = parsed(&replies[0]);
            assert_eq!(answer.metadata.id, 1);
            assert_eq!(answer.metadata.response_code, ResponseCode::NoError);
            assert_eq!(answer.answers, vec![Record::from_rdata(
                name("Answer.test."),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))
            )]);
            let refused = parsed(&replies[1]);
            assert_eq!(refused.metadata.id, 2);
            assert_eq!(refused.metadata.response_code, ResponseCode::Refused);
            assert_eq!(replies[2], upstream_response);
            assert_eq!(parsed(&replies[2]).metadata.id, 3);
        }
        assert!(decider.calls().iter().all(|call| {
            match call {
                DeciderCall::Decide { server: asked, .. } => *asked == server,
                DeciderCall::Forwarded {
                    server: forwarded, ..
                } => *forwarded == upstream.address,
            }
        }));
    }
}

/// `forwarded` gets the upstream address, after the seam's port, and the response's
/// addresses, aliases and hints, before the client gets the reply.
#[test]
fn forwarded_is_told_before_the_reply_is_sent() {
    let upstream = Upstream::start(IpAddr::V4(Ipv4Addr::LOCALHOST), Mode::Answer);
    let question = Question::new("www.example.org", RecordType::A);
    // The verdict names port 53; the seam sends it to the fake upstream's port.
    let named = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53);
    let decider = Arc::new(SlowForwarded(
        ScriptedDecider::new(Verdict::Refuse(RefusalReason::Unlisted))
            .verdict(question.clone(), Verdict::Forward(named)),
    ));
    let factory = factory().with_upstream_port(upstream.address.port());
    let endpoint = factory.open(decider.clone());
    let server = server_like(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let expected = Forwarded {
        response_code: 0,
        addresses: vec![AddressRecord {
            owner: "edge.example.net".to_owned(),
            address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)),
            ttl: Duration::from_secs(30),
        }],
        aliases: vec!["edge.example.net".to_owned()],
        hints: vec![
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 0x10)),
        ],
    };
    for transport in [QueryTransport::Udp, QueryTransport::Tcp] {
        let address = endpoint.endpoint(transport, server).unwrap();
        let ask = query(7, "WWW.example.org.", HickoryType::A);
        let reply = match transport {
            QueryTransport::Udp => ask_udp(address, &ask).unwrap(),
            QueryTransport::Tcp => ask_tcp(address, &[ask]).into_iter().next().unwrap(),
        };
        assert_eq!(reply, upstream.last_sent());
        // The reply is here, so `forwarded` has returned and logged.
        assert_eq!(decider.0.calls().last().unwrap(), &DeciderCall::Forwarded {
            server: upstream.address,
            question: question.clone(),
            answer: expected.clone(),
        });
    }
}

/// Each server has a listener of its own, the same one each time, and the decider
/// sees which server each query asked.
#[test]
fn each_server_has_its_own_listener() {
    let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::NotAnAllowedDnsServer,
    )));
    let factory = factory();
    let endpoint = factory.open(decider.clone());
    let first = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 53);
    let second = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)), 53);
    for transport in [QueryTransport::Udp, QueryTransport::Tcp] {
        let one = endpoint.endpoint(transport, first).unwrap();
        let other = endpoint.endpoint(transport, second).unwrap();
        assert_ne!(one, other);
        assert_eq!(endpoint.endpoint(transport, first), Some(one));
        assert_eq!(endpoint.endpoint(transport, second), Some(other));
    }
    let question = Question::new("name.test", RecordType::A);
    let ask = query(9, "name.test.", HickoryType::A);
    for server in [second, first] {
        let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
        let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();
        let reply = parsed(&ask_udp(udp, &ask).unwrap());
        assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
        let reply = parsed(&ask_tcp(tcp, std::slice::from_ref(&ask))[0]);
        assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
    }
    let decide = |server, transport| {
        DeciderCall::Decide {
            server,
            transport,
            question: question.clone(),
        }
    };
    assert_eq!(decider.calls(), [
        decide(second, QueryTransport::Udp),
        decide(second, QueryTransport::Tcp),
        decide(first, QueryTransport::Udp),
        decide(first, QueryTransport::Tcp),
    ]);
}

/// An upstream that never answers gives SERVFAIL after the timeout.
#[test]
fn a_silent_upstream_gives_servfail_after_the_timeout() {
    let upstream = Upstream::start(IpAddr::V4(Ipv4Addr::LOCALHOST), Mode::Silent);
    let decider = Arc::new(ScriptedDecider::new(Verdict::Forward(upstream.address)));
    let factory = factory();
    let endpoint = factory.open(decider.clone());
    let server = server_like(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let ask = query(11, "silent.test.", HickoryType::A);
    for transport in [QueryTransport::Udp, QueryTransport::Tcp] {
        let address = endpoint.endpoint(transport, server).unwrap();
        let started = Instant::now();
        let reply = match transport {
            QueryTransport::Udp => ask_udp(address, &ask).unwrap(),
            QueryTransport::Tcp => {
                ask_tcp(address, std::slice::from_ref(&ask))
                    .into_iter()
                    .next()
                    .unwrap()
            },
        };
        assert!(started.elapsed() >= FORWARD);
        let reply = parsed(&reply);
        assert_eq!(reply.metadata.id, 11);
        assert_eq!(reply.metadata.response_code, ResponseCode::ServFail);
    }
    assert!(
        decider
            .calls()
            .iter()
            .all(|call| matches!(call, DeciderCall::Decide { .. }))
    );
}

/// A response larger than the client's UDP size arrives truncated over UDP, and
/// whole over TCP.
#[test]
fn a_large_response_is_truncated_over_udp_and_whole_over_tcp() {
    let upstream = Upstream::start(IpAddr::V4(Ipv4Addr::LOCALHOST), Mode::Large);
    let decider = Arc::new(ScriptedDecider::new(Verdict::Forward(upstream.address)));
    let factory = factory();
    let endpoint = factory.open(decider);
    let server = server_like(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
    let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();

    let ask = query(21, "large.test.", HickoryType::A);
    let reply = ask_udp(udp, &ask).unwrap();
    let whole = upstream.last_sent();
    assert!(whole.len() > 512);
    assert!(reply.len() <= 512);
    let truncated = parsed(&reply);
    assert!(truncated.metadata.truncation);
    assert_eq!(truncated.metadata.id, 21);

    // A size the query advertises is honoured: the whole response fits in 4096.
    let ask_large = query_with_edns(22, "large.test.", HickoryType::A, 4096);
    let reply = ask_udp(udp, &ask_large).unwrap();
    assert_eq!(reply, upstream.last_sent());
    assert!(!parsed(&reply).metadata.truncation);

    let reply = ask_tcp(tcp, &[ask]).into_iter().next().unwrap();
    assert_eq!(reply, upstream.last_sent());
    assert_eq!(reply.len(), whole.len());
    assert!(!parsed(&reply).metadata.truncation);
}

/// After the endpoint is dropped its ports refuse connections and answer no
/// datagram.
#[test]
fn a_dropped_endpoint_closes_its_ports() {
    let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::Unlisted,
    )));
    let factory = factory();
    let endpoint = factory.open(decider);
    let server = server_like(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
    let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();
    let ask = query(31, "gone.test.", HickoryType::A);
    assert!(ask_udp(udp, &ask).is_some());
    // An open connection, which the drop closes too.
    let mut open = TcpStream::connect(tcp).unwrap();
    drop(endpoint);

    assert!(TcpStream::connect(tcp).is_err());
    open.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut byte = [0_u8; 1];
    assert!(matches!(
        std::io::Read::read(&mut open, &mut byte),
        Ok(0) | Err(_)
    ));
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    drop(socket.send_to(&ask, udp));
    let mut buffer = [0_u8; 512];
    assert!(socket.recv_from(&mut buffer).is_err());
    // The address is free again.
    assert!(UdpSocket::bind(udp).is_ok());
}

/// Past the limit of listeners the endpoint gives no address, and keeps those it
/// has.
#[test]
fn past_the_limit_the_endpoint_gives_no_address() {
    let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::Unlisted,
    )));
    let factory = factory();
    let endpoint = factory.open(decider);
    let server = |index: usize| {
        SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, u8::try_from(index).unwrap())),
            53,
        )
    };
    for index in 0..MAX_LISTENERS {
        assert!(
            endpoint
                .endpoint(QueryTransport::Udp, server(index))
                .is_some()
        );
    }
    assert_eq!(
        endpoint.endpoint(QueryTransport::Udp, server(MAX_LISTENERS)),
        None
    );
    assert_eq!(endpoint.endpoint(QueryTransport::Tcp, server(0)), None);
    assert!(endpoint.endpoint(QueryTransport::Udp, server(0)).is_some());
    // Another command has listeners of its own.
    let other = factory.open(Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::Unlisted,
    ))));
    assert!(other.endpoint(QueryTransport::Tcp, server(0)).is_some());
}

/// Without `[::1]` an IPv6 server gets no address.
#[test]
fn an_ipv6_server_without_ipv6_loopback_gets_no_address() {
    let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::Unlisted,
    )));
    let factory = factory();
    let endpoint = factory.open(decider);
    let server = server_like(IpAddr::V6(Ipv6Addr::LOCALHOST));
    if has_ipv6_loopback() {
        notice("this machine has [::1], so the case without it cannot be shown");
        let address = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
        assert_eq!(address.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    } else {
        assert_eq!(endpoint.endpoint(QueryTransport::Udp, server), None);
        assert_eq!(endpoint.endpoint(QueryTransport::Tcp, server), None);
    }
    assert!(factory.failure().is_none());
}

/// Bytes that are not a query get REFUSED or no reply, and the endpoint goes on.
#[test]
fn bytes_that_are_not_a_query_do_not_stop_the_endpoint() {
    let decider = Arc::new(ScriptedDecider::new(Verdict::Refuse(
        RefusalReason::Unlisted,
    )));
    let factory = factory();
    let endpoint = factory.open(decider.clone());
    let server = server_like(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
    let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();

    assert_eq!(ask_udp(udp, &[1, 2, 3]), None);
    let mut garbage = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01];
    garbage.extend_from_slice(&[0xFF; 30]);
    let reply = parsed(&ask_udp(udp, &garbage).unwrap());
    assert_eq!(reply.metadata.id, 0x1234);
    assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
    let reply = parsed(&ask_tcp(tcp, &[garbage])[0]);
    assert_eq!(reply.metadata.response_code, ResponseCode::Refused);

    let reply = parsed(&ask_udp(udp, &query(41, "after.test.", HickoryType::A)).unwrap());
    assert_eq!(reply.metadata.id, 41);
    assert_eq!(decider.calls().len(), 1);
}
