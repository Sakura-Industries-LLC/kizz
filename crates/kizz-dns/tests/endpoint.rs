// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The endpoint of one command, against a scripted decider and a fake upstream DNS
//! server that the tests start on loopback: answers, refusals and forwards over UDP
//! and TCP, on `127.0.0.1` and on `[::1]` where the machine has it; the call of
//! `forwarded` before the reply; a listener for each server; SERVFAIL for an upstream
//! that never answers; truncation over UDP; and the ports closed after a drop. The
//! bounds of one command: UDP queries in flight, TCP connections and the TCP write
//! timeout; the shared queue of the deciders and a decider that panics; and the
//! check of a forwarded response's question. No test sends a packet off the
//! machine, and none waits for a production timeout.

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
use kizz_dns::{
    DnsEndpoints,
    endpoint::{MAX_LISTENERS, MAX_TCP_CONNECTIONS, MAX_UDP_IN_FLIGHT},
};
use kizz_resolve::{
    AddressRecord, AnsweredAddress, EndpointFactory, Forwarded, QueryTransport, Question,
    RecordType, RefusalReason, Verdict,
    fake::{DeciderCall, ScriptedDecider},
};
#[cfg(test)]
use support::{
    Gate, Mode, SlowForwarded, Upstream, ask_on, ask_tcp, ask_udp, closed_by_peer, eventually,
    has_ipv6_loopback, name, parsed, query, query_with_edns, try_ask_tcp, udp_drained,
};

/// The forward timeout of the tests' endpoints.
const FORWARD: Duration = Duration::from_millis(400);

/// The idle TCP timeout of the tests' endpoints.
const IDLE: Duration = Duration::from_secs(5);

/// The fake upstream server, the clients and the decider of the tests.
#[cfg(test)]
mod support {
    use std::{
        io::{ErrorKind, Read, Write},
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
        sync::{Arc, Condvar, Mutex, PoisonError},
        time::{Duration, Instant},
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
        AnsweredAddress, Decider, Forwarded, QueryTransport, Question, Verdict,
        fake::ScriptedDecider,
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
        /// The query's ID, with another name in the question.
        WrongName,
        /// The query's ID, with another type in the question.
        WrongType,
        /// The answer of `Answer`, with the question's name in another case.
        CaseChanged,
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
        let asked = message.queries.first()?.clone();
        let owner = asked.name.clone();
        let mut response = message.into_response();
        match mode {
            Mode::Silent => return None,
            Mode::WrongName | Mode::WrongType => {
                let question = if matches!(mode, Mode::WrongName) {
                    Query::query(name("other.test."), asked.query_type)
                } else {
                    let other = if asked.query_type == HickoryType::A {
                        HickoryType::AAAA
                    } else {
                        HickoryType::A
                    };
                    Query::query(owner.clone(), other)
                };
                response.queries = vec![question];
                response.add_answer(Record::from_rdata(
                    owner,
                    60,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 9))),
                ));
            },
            Mode::CaseChanged => {
                let swapped: String = owner
                    .to_ascii()
                    .chars()
                    .map(|letter| {
                        if letter.is_ascii_lowercase() {
                            letter.to_ascii_uppercase()
                        } else {
                            letter.to_ascii_lowercase()
                        }
                    })
                    .collect();
                let swapped = name(&swapped);
                response.queries = vec![Query::query(swapped.clone(), asked.query_type)];
                response.add_answer(Record::from_rdata(
                    swapped,
                    60,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 8))),
                ));
            },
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

    /// The reply of `endpoint` to `query` over a new connection, or `None` when the
    /// connection was closed or failed first.
    pub fn try_ask_tcp(
        endpoint: SocketAddr,
        query: &[u8],
    ) -> Option<Vec<u8>> {
        let mut stream = TcpStream::connect(endpoint).ok()?;
        stream.set_read_timeout(Some(CLIENT_WAIT)).ok()?;
        stream.write_all(&framed(query)).ok()?;
        read_framed(&mut stream)
    }

    /// The reply to `query` on the open connection `stream`.
    pub fn ask_on(
        stream: &mut TcpStream,
        query: &[u8],
    ) -> Vec<u8> {
        stream.set_read_timeout(Some(CLIENT_WAIT)).unwrap();
        stream.write_all(&framed(query)).unwrap();
        read_framed(stream).unwrap()
    }

    /// Whether the peer closed `stream`: reading what is left ends with end of
    /// file or a reset, not with the client's wait running out.
    pub fn closed_by_peer(stream: &mut TcpStream) -> bool {
        stream.set_read_timeout(Some(CLIENT_WAIT)).unwrap();
        let mut buffer = vec![0_u8; 65_536];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => return true,
                Ok(_) => {},
                Err(error) => {
                    return !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
                },
            }
        }
    }

    /// Whether `check` holds within ten seconds, tried again and again: a bound
    /// on a wait for a state, never a delay that a test needs.
    pub fn eventually(mut check: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now().checked_add(Duration::from_secs(10)).unwrap();
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Whether the endpoint's UDP socket on `port` of the loopback address of
    /// IPv4 has read every datagram sent to it, as `/proc/net/udp` shows.
    pub fn udp_drained(port: u16) -> bool {
        let Ok(table) = std::fs::read_to_string("/proc/net/udp") else {
            return false;
        };
        let local = format!("0100007F:{port:04X}");
        table.lines().skip(1).any(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.get(1) == Some(&local.as_str())
                && fields
                    .get(4)
                    .and_then(|queues| queues.split(':').nth(1))
                    .is_some_and(|received| u64::from_str_radix(received, 16) == Ok(0))
        })
    }

    /// What [`Gate`] keeps.
    #[derive(Debug, Default)]
    struct GateState {
        /// Whether the names that start with `hold` wait.
        held: bool,
        /// How many calls of `decide` wait now.
        waiting: usize,
        /// How many calls of `decide` came.
        decided: usize,
        /// How many calls of `forwarded` came.
        forwarded: usize,
    }

    /// A decider that the test steers by the name asked: a name that starts with
    /// `hold` waits while the gate is held, one that starts with `boom` panics,
    /// one that starts with `big` gets 2000 IPv6 addresses, one that starts with
    /// `fwd` is forwarded to the upstream, and `forwarded` panics for one that
    /// starts with `fwd-boom`. Every other name gets 192.0.2.1.
    #[derive(Debug, Default)]
    pub struct Gate {
        /// What it keeps.
        state: Mutex<GateState>,
        /// Notified at each change.
        changed: Condvar,
        /// The upstream of the `fwd` names.
        upstream: Option<SocketAddr>,
    }

    impl Gate {
        /// A gate whose `fwd` names are forwarded to `upstream`.
        pub fn forwarding_to(upstream: SocketAddr) -> Self {
            Self {
                upstream: Some(upstream),
                ..Self::default()
            }
        }

        /// The state, locked.
        fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
            kizz_threads::lock(&self.state, "the gate").unwrap()
        }

        /// Make the `hold` names wait.
        pub fn hold(&self) {
            self.state().held = true;
        }

        /// Let the `hold` names go.
        pub fn release(&self) {
            self.state().held = false;
            self.changed.notify_all();
        }

        /// Whether `count` calls of `decide` wait, within ten seconds.
        pub fn wait_for_waiting(
            &self,
            count: usize,
        ) -> bool {
            eventually(|| self.state().waiting >= count)
        }

        /// How many calls of `decide` came.
        pub fn decided(&self) -> usize {
            self.state().decided
        }

        /// How many calls of `forwarded` came.
        pub fn forwarded_calls(&self) -> usize {
            self.state().forwarded
        }
    }

    impl Decider for Gate {
        fn decide(
            &self,
            _server: SocketAddr,
            _transport: QueryTransport,
            question: &Question,
        ) -> Verdict {
            let name = question.name();
            {
                let mut state = self.state();
                state.decided = state.decided.saturating_add(1);
                if name.starts_with("hold") && state.held {
                    state.waiting = state.waiting.saturating_add(1);
                    let deadline = Instant::now().checked_add(Duration::from_secs(30)).unwrap();
                    while state.held && Instant::now() < deadline {
                        state = self
                            .changed
                            .wait_timeout(state, Duration::from_millis(100))
                            .unwrap_or_else(PoisonError::into_inner)
                            .0;
                    }
                    state.waiting = state.waiting.saturating_sub(1);
                }
            }
            if name.starts_with("boom") {
                std::panic::panic_any("a test decider panics");
            }
            if name.starts_with("fwd") {
                return Verdict::Forward(self.upstream.unwrap());
            }
            let addresses = if name.starts_with("big") {
                (0..2000_u16)
                    .map(|last| IpAddr::V6(Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, last)))
                    .collect()
            } else {
                vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))]
            };
            Verdict::Answer(
                addresses
                    .into_iter()
                    .map(|address| {
                        AnsweredAddress {
                            address,
                            ttl: Duration::from_secs(60),
                        }
                    })
                    .collect(),
            )
        }

        fn forwarded(
            &self,
            _server: SocketAddr,
            question: &Question,
            _answer: &Forwarded,
        ) {
            {
                let mut state = self.state();
                state.forwarded = state.forwarded.saturating_add(1);
            }
            if question.name().starts_with("fwd-boom") {
                std::panic::panic_any("a test decider panics");
            }
        }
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

/// More decider calls than the endpoints have decider threads (8).
const MORE_THAN_THE_THREADS: usize = 10;

/// The loopback address of IPv4.
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The response code of the reply bytes `reply`.
fn code(reply: &[u8]) -> ResponseCode {
    parsed(reply).metadata.response_code
}

/// Past [`MAX_UDP_IN_FLIGHT`] queries in flight a datagram is dropped, with no
/// decider call, and the places are free again once the queries end.
#[test]
fn past_the_udp_bound_a_datagram_is_dropped() {
    let gate = Arc::new(Gate::default());
    gate.hold();
    let factory = factory();
    let endpoint = factory.open(gate.clone());
    let udp = endpoint
        .endpoint(QueryTransport::Udp, server_like(LOCALHOST))
        .unwrap();
    let client = UdpSocket::bind(SocketAddr::new(LOCALHOST, 0)).unwrap();
    for index in 0..MAX_UDP_IN_FLIGHT + 36 {
        let id = u16::try_from(index).unwrap();
        client
            .send_to(
                &query(id, &format!("hold-{index}.test."), HickoryType::A),
                udp,
            )
            .unwrap();
    }
    // Every datagram has been read, so none is left for a place freed later.
    assert!(eventually(|| udp_drained(udp.port())));
    gate.release();

    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut buffer = vec![0_u8; 65_535];
    let mut ids = Vec::new();
    for _ in 0..MAX_UDP_IN_FLIGHT {
        let (length, _) = client.recv_from(&mut buffer).unwrap();
        let reply = parsed(&buffer[..length]);
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        ids.push(reply.metadata.id);
    }
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), MAX_UDP_IN_FLIGHT);
    // A correct endpoint sends nothing more; this wait only bounds the check.
    client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert!(client.recv_from(&mut buffer).is_err());
    assert_eq!(gate.decided(), MAX_UDP_IN_FLIGHT);

    let reply = ask_udp(udp, &query(500, "after.test.", HickoryType::A)).unwrap();
    assert_eq!(code(&reply), ResponseCode::NoError);
    assert_eq!(gate.decided(), MAX_UDP_IN_FLIGHT + 1);
}

/// Past [`MAX_TCP_CONNECTIONS`] a connection is closed at once, while the others
/// are served, and a place is free again once a connection closes.
#[test]
fn past_the_tcp_bound_a_connection_is_closed() {
    let gate = Arc::new(Gate::default());
    let factory = DnsEndpoints::new().with_timeouts(FORWARD, Duration::from_secs(60));
    let endpoint = factory.open(gate.clone());
    let tcp = endpoint
        .endpoint(QueryTransport::Tcp, server_like(LOCALHOST))
        .unwrap();
    let ask = query(51, "name.test.", HickoryType::A);
    let mut open: Vec<TcpStream> = (0..MAX_TCP_CONNECTIONS)
        .map(|_| {
            let mut stream = TcpStream::connect(tcp).unwrap();
            // Answered, so its connection holds a place.
            assert_eq!(code(&ask_on(&mut stream, &ask)), ResponseCode::NoError);
            stream
        })
        .collect();
    let decided = gate.decided();

    let mut extra = TcpStream::connect(tcp).unwrap();
    drop(extra.write_all(&ask));
    assert!(closed_by_peer(&mut extra));
    assert_eq!(gate.decided(), decided);
    assert_eq!(code(&ask_on(&mut open[0], &ask)), ResponseCode::NoError);

    drop(open.pop());
    assert!(eventually(|| try_ask_tcp(tcp, &ask).is_some()));
}

/// A client that sends queries with large answers and never reads is closed after
/// the write timeout, which frees its place.
#[test]
fn a_client_that_never_reads_is_closed_after_the_write_timeout() {
    let factory = DnsEndpoints::new()
        .with_timeouts(FORWARD, Duration::from_secs(60))
        .with_write_timeout(Duration::from_millis(300));
    let endpoint = factory.open(Arc::new(Gate::default()));
    let tcp = endpoint
        .endpoint(QueryTransport::Tcp, server_like(LOCALHOST))
        .unwrap();
    let ask = query(61, "name.test.", HickoryType::A);
    let _others: Vec<TcpStream> = (1..MAX_TCP_CONNECTIONS)
        .map(|_| {
            let mut stream = TcpStream::connect(tcp).unwrap();
            assert_eq!(code(&ask_on(&mut stream, &ask)), ResponseCode::NoError);
            stream
        })
        .collect();
    // The last place: queries with large replies, sent until the client's own
    // writes stall, so the sockets are full whatever the host's buffer sizes.
    let mut stalled = TcpStream::connect(tcp).unwrap();
    stalled
        .set_write_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let big = query(62, "big.test.", HickoryType::AAAA);
    let mut framed = u16::try_from(big.len()).unwrap().to_be_bytes().to_vec();
    framed.extend_from_slice(&big);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    // Any write error means the client stalled (timed out) or was already closed.
    while stalled.write_all(&framed).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "client writes never stalled"
        );
    }
    // Every place is taken until the write timeout closes the stalled client.
    assert!(eventually(|| try_ask_tcp(tcp, &ask).is_some()));
    assert!(closed_by_peer(&mut stalled));
}

/// While one endpoint is at its UDP and TCP bounds, another endpoint of the same
/// factory answers.
#[test]
fn the_bounds_are_of_one_command() {
    let upstream = Upstream::start(LOCALHOST, Mode::Silent);
    let busy = Arc::new(
        ScriptedDecider::new(Verdict::Refuse(RefusalReason::Unlisted)).verdict(
            Question::new("fwd.test", RecordType::A),
            Verdict::Forward(upstream.address),
        ),
    );
    let factory =
        DnsEndpoints::new().with_timeouts(Duration::from_secs(60), Duration::from_secs(60));
    let endpoint = factory.open(busy.clone());
    let server = server_like(LOCALHOST);
    let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
    let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();

    // Each forward waits on the silent upstream, holding its place.
    let client = UdpSocket::bind(SocketAddr::new(LOCALHOST, 0)).unwrap();
    for index in 0..MAX_UDP_IN_FLIGHT + 10 {
        let id = u16::try_from(index).unwrap();
        client
            .send_to(&query(id, "fwd.test.", HickoryType::A), udp)
            .unwrap();
    }
    assert!(eventually(|| udp_drained(udp.port())));
    assert!(eventually(|| busy.calls().len() == MAX_UDP_IN_FLIGHT));
    let ask = query(71, "plain.test.", HickoryType::A);
    let _open: Vec<TcpStream> = (0..MAX_TCP_CONNECTIONS)
        .map(|_| {
            let mut stream = TcpStream::connect(tcp).unwrap();
            assert_eq!(code(&ask_on(&mut stream, &ask)), ResponseCode::Refused);
            stream
        })
        .collect();
    assert_eq!(try_ask_tcp(tcp, &ask), None);

    let other = factory.open(Arc::new(Gate::default()));
    let other_udp = other.endpoint(QueryTransport::Udp, server).unwrap();
    let other_tcp = other.endpoint(QueryTransport::Tcp, server).unwrap();
    assert_eq!(
        code(&ask_udp(other_udp, &ask).unwrap()),
        ResponseCode::NoError
    );
    assert_eq!(
        code(&try_ask_tcp(other_tcp, &ask).unwrap()),
        ResponseCode::NoError
    );
    assert_eq!(busy.calls().len(), MAX_UDP_IN_FLIGHT + MAX_TCP_CONNECTIONS);
}

/// While one `decide` blocks, later queries, more than twice the number of
/// decider threads, are all answered: the threads share one queue.
#[test]
fn a_slow_decider_holds_one_thread_only() {
    let gate = Arc::new(Gate::default());
    gate.hold();
    let factory = factory();
    let endpoint = factory.open(gate.clone());
    let udp = endpoint
        .endpoint(QueryTransport::Udp, server_like(LOCALHOST))
        .unwrap();
    let slow = UdpSocket::bind(SocketAddr::new(LOCALHOST, 0)).unwrap();
    slow.send_to(&query(80, "hold.test.", HickoryType::A), udp)
        .unwrap();
    assert!(gate.wait_for_waiting(1));
    for index in 0..20_u16 {
        let ask = query(index, &format!("q{index}.test."), HickoryType::A);
        let reply = ask_udp(udp, &ask).unwrap();
        assert_eq!(parsed(&reply).metadata.id, index);
        assert_eq!(code(&reply), ResponseCode::NoError);
    }
    gate.release();
    slow.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buffer = vec![0_u8; 65_535];
    let (length, _) = slow.recv_from(&mut buffer).unwrap();
    assert_eq!(parsed(&buffer[..length]).metadata.id, 80);
}

/// A decider call that panics gives SERVFAIL, over UDP and TCP, and loses no
/// thread; a panic in `forwarded` gives SERVFAIL too.
#[test]
fn a_decider_that_panics_gives_servfail() {
    let upstream = Upstream::start(LOCALHOST, Mode::Answer);
    let gate = Arc::new(Gate::forwarding_to(upstream.address));
    let factory = factory();
    let endpoint = factory.open(gate.clone());
    let server = server_like(LOCALHOST);
    let udp = endpoint.endpoint(QueryTransport::Udp, server).unwrap();
    let tcp = endpoint.endpoint(QueryTransport::Tcp, server).unwrap();
    for index in 0..MORE_THAN_THE_THREADS {
        let id = u16::try_from(index).unwrap();
        let ask = query(id, &format!("boom{index}.test."), HickoryType::A);
        assert_eq!(code(&ask_udp(udp, &ask).unwrap()), ResponseCode::ServFail);
        let reply = ask_tcp(tcp, std::slice::from_ref(&ask));
        assert_eq!(code(&reply[0]), ResponseCode::ServFail);
    }
    let fine = query(90, "fine.test.", HickoryType::A);
    assert_eq!(code(&ask_udp(udp, &fine).unwrap()), ResponseCode::NoError);
    assert_eq!(code(&ask_tcp(tcp, &[fine])[0]), ResponseCode::NoError);

    let boom = query(91, "fwd-boom.test.", HickoryType::A);
    assert_eq!(code(&ask_udp(udp, &boom).unwrap()), ResponseCode::ServFail);
    assert_eq!(code(&ask_tcp(tcp, &[boom])[0]), ResponseCode::ServFail);
    assert_eq!(gate.forwarded_calls(), 2);
    let relayed = ask_udp(udp, &query(92, "fwd-ok.test.", HickoryType::A)).unwrap();
    assert_eq!(relayed, upstream.last_sent());
}

/// A response with the query's ID and another question gives SERVFAIL, and
/// `forwarded` is not called; one whose name differs only in case is relayed.
#[test]
fn a_response_to_another_question_gives_servfail() {
    let server = server_like(LOCALHOST);
    for mode in [Mode::WrongName, Mode::WrongType] {
        let upstream = Upstream::start(LOCALHOST, mode);
        let decider = Arc::new(ScriptedDecider::new(Verdict::Forward(upstream.address)));
        let factory = factory();
        let endpoint = factory.open(decider.clone());
        let ask = query(101, "asked.test.", HickoryType::A);
        for transport in [QueryTransport::Udp, QueryTransport::Tcp] {
            let address = endpoint.endpoint(transport, server).unwrap();
            let reply = match transport {
                QueryTransport::Udp => ask_udp(address, &ask).unwrap(),
                QueryTransport::Tcp => {
                    ask_tcp(address, std::slice::from_ref(&ask))
                        .into_iter()
                        .next()
                        .unwrap()
                },
            };
            let reply = parsed(&reply);
            assert_eq!(reply.metadata.id, 101);
            assert_eq!(reply.metadata.response_code, ResponseCode::ServFail);
            assert_eq!(reply.answers, Vec::<Record>::new());
        }
        assert!(
            decider
                .calls()
                .iter()
                .all(|call| matches!(call, DeciderCall::Decide { .. }))
        );
    }

    let upstream = Upstream::start(LOCALHOST, Mode::CaseChanged);
    let decider = Arc::new(ScriptedDecider::new(Verdict::Forward(upstream.address)));
    let factory = factory();
    let endpoint = factory.open(decider.clone());
    let ask = query(102, "Mixed.Test.", HickoryType::A);
    for transport in [QueryTransport::Udp, QueryTransport::Tcp] {
        let address = endpoint.endpoint(transport, server).unwrap();
        let reply = match transport {
            QueryTransport::Udp => ask_udp(address, &ask).unwrap(),
            QueryTransport::Tcp => {
                ask_tcp(address, std::slice::from_ref(&ask))
                    .into_iter()
                    .next()
                    .unwrap()
            },
        };
        assert_eq!(reply, upstream.last_sent());
        assert_eq!(parsed(&reply).queries[0].name.to_ascii(), "mIXED.tEST.");
    }
    assert_eq!(
        decider
            .calls()
            .iter()
            .filter(|call| matches!(call, DeciderCall::Forwarded { .. }))
            .count(),
        2
    );
}
