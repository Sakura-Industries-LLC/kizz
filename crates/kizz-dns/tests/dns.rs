// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Lookups of `kizz-dns` against DNS servers that the tests start on loopback: plain
//! DNS over UDP and TCP, a truncated UDP answer, a server that never answers, DNS over
//! TLS and DNS over HTTPS with a test certificate, and the TTLs of the answers. No test
//! sends a packet off the machine, and none reads the real system configuration.

#![allow(clippy::disallowed_macros, reason = "test code: the tests assert")]

use std::time::{Duration, Instant};

use kizz_dns::{DnsLookup, SYSTEM_RESOLVER};
use kizz_resolve::{DnsServer, LookupError, NameLookup};
#[cfg(test)]
use support::{
    Plain as _, RECORD_TTL, certificate, expected, host, resolver, silent_udp, spec, start_https,
    start_tcp, start_tls, start_udp, start_udp_and_tcp,
};

/// The timeout of the resolvers of the tests.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The servers, zone and certificates of the tests.
#[cfg(test)]
mod support {
    use std::{
        collections::BTreeSet,
        io::{Read, Write},
        net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use bytes::Bytes;
    use hickory_proto::{
        op::{Message, MessageType, ResponseCode},
        rr::{
            RData, Record, RecordType,
            rdata::{A, AAAA},
        },
    };
    use kizz_dns::DnsLookup;
    use kizz_resolve::{DnsServer, HostName, LookupError, NameLookup};
    use rustls::{
        ServerConfig, ServerConnection, StreamOwned,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    };

    use super::TIMEOUT;

    /// The names that the servers know, and their addresses.
    pub const ZONE: [(&str, &[&str]); 3] = [
        ("both.test", &["192.0.2.1", "2001:db8::1"]),
        ("four.test", &["192.0.2.4"]),
        ("many.test", &["192.0.2.10", "192.0.2.11", "2001:db8::10"]),
    ];

    /// The TTL of every record of the servers, in seconds.
    pub const RECORD_TTL: u32 = 60;

    /// The answers of a resolver without their TTLs: the addresses of each name.
    pub trait Plain {
        /// [`NameLookup::lookup`] of `names`, each answer without its TTLs.
        fn plain(
            &self,
            names: &[HostName],
        ) -> Vec<Result<BTreeSet<IpAddr>, LookupError>>;
    }

    impl<T: NameLookup> Plain for T {
        fn plain(
            &self,
            names: &[HostName],
        ) -> Vec<Result<BTreeSet<IpAddr>, LookupError>> {
            self.lookup(names)
                .into_iter()
                .map(|answer| answer.map(|addresses| addresses.into_keys().collect()))
                .collect()
        }
    }

    /// The host name `text`.
    pub fn host(text: &str) -> HostName {
        HostName::new(text).unwrap()
    }

    /// The address `text`.
    pub fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// A server that the tests started, and how many queries it answered.
    pub struct Server {
        /// Where it listens.
        pub address: SocketAddr,
        /// How many queries it answered over UDP.
        pub udp: Arc<AtomicUsize>,
        /// How many queries it answered over TCP, TLS or HTTPS.
        pub stream: Arc<AtomicUsize>,
    }

    impl Server {
        /// A server at `address` that has answered nothing yet.
        fn new(address: SocketAddr) -> Self {
            Self {
                address,
                udp: Arc::new(AtomicUsize::new(0)),
                stream: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// How many queries it answered over UDP.
        pub fn udp_queries(&self) -> usize {
            self.udp.load(Ordering::SeqCst)
        }

        /// How many queries it answered over TCP, TLS or HTTPS.
        pub fn stream_queries(&self) -> usize {
            self.stream.load(Ordering::SeqCst)
        }
    }

    /// The answer to the query `query` from the zone: its addresses of the asked
    /// family, or `NXDOMAIN` for a name outside the zone. With `truncate`, the answer
    /// holds no record and has its truncation bit set.
    pub fn answer(
        query: &[u8],
        truncate: bool,
    ) -> Option<Vec<u8>> {
        let request = Message::from_vec(query).ok()?;
        let mut response = Message::new(
            request.metadata.id,
            MessageType::Response,
            request.metadata.op_code,
        );
        response.metadata.recursion_desired = request.metadata.recursion_desired;
        response.metadata.recursion_available = true;
        for question in &request.queries {
            response.add_query(question.clone());
            let name = question.name().to_string().to_lowercase();
            let name = name.trim_end_matches('.');
            let Some((_, addresses)) = ZONE.iter().find(|(known, _)| *known == name) else {
                response.metadata.response_code = ResponseCode::NXDomain;
                continue;
            };
            if truncate {
                response.metadata.truncation = true;
                continue;
            }
            for address in addresses.iter().map(|text| ip(text)) {
                let data = match (address, question.query_type()) {
                    (IpAddr::V4(v4), RecordType::A) => RData::A(A(v4)),
                    (IpAddr::V6(v6), RecordType::AAAA) => RData::AAAA(AAAA(v6)),
                    _ => continue,
                };
                response.add_answer(Record::from_rdata(
                    question.name().clone(),
                    RECORD_TTL,
                    data,
                ));
            }
        }
        response.to_vec().ok()
    }

    /// Start a thread named `name` that runs `work`.
    fn spawn(
        name: &str,
        work: impl FnOnce() + Send + 'static,
    ) {
        drop(kizz_threads::spawn(name, "a test DNS server", work).unwrap());
    }

    /// Answer the queries that arrive on `socket`, forever.
    fn serve_udp(
        socket: &UdpSocket,
        truncate: bool,
        count: &AtomicUsize,
    ) {
        let mut buffer = [0_u8; 4096];
        while let Ok((length, peer)) = socket.recv_from(&mut buffer) {
            if let Some(reply) = answer(&buffer[..length], truncate) {
                count.fetch_add(1, Ordering::SeqCst);
                drop(socket.send_to(&reply, peer));
            }
        }
    }

    /// Answer the length-prefixed queries of the stream `stream` until it closes.
    fn serve_stream(
        mut stream: impl Read + Write,
        count: &AtomicUsize,
    ) {
        loop {
            let mut length = [0_u8; 2];
            if stream.read_exact(&mut length).is_err() {
                return;
            }
            let mut query = vec![0_u8; usize::from(u16::from_be_bytes(length))];
            if stream.read_exact(&mut query).is_err() {
                return;
            }
            let Some(reply) = answer(&query, false) else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let prefix = u16::try_from(reply.len()).unwrap().to_be_bytes();
            if stream.write_all(&prefix).is_err() || stream.write_all(&reply).is_err() {
                return;
            }
            drop(stream.flush());
        }
    }

    /// Accept the connections of `listener`, forever, and answer each on a thread of
    /// its own, through TLS when `tls` is given.
    fn serve_tcp(
        listener: &TcpListener,
        tls: Option<&Arc<ServerConfig>>,
        count: &Arc<AtomicUsize>,
    ) {
        while let Ok((stream, _)) = listener.accept() {
            let count = Arc::clone(count);
            let tls = tls.cloned();
            spawn("test-dns-connection", move || {
                match tls {
                    Some(config) => {
                        let connection = ServerConnection::new(config).unwrap();
                        serve_stream(StreamOwned::new(connection, stream), &count);
                    },
                    None => serve_stream(stream, &count),
                }
            });
        }
    }

    /// A UDP server on loopback; with `truncate`, it truncates every answer.
    pub fn start_udp(truncate: bool) -> Server {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = Server::new(socket.local_addr().unwrap());
        let count = Arc::clone(&server.udp);
        spawn("test-dns-udp", move || serve_udp(&socket, truncate, &count));
        server
    }

    /// A TCP server on loopback.
    pub fn start_tcp() -> Server {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = Server::new(listener.local_addr().unwrap());
        let count = Arc::clone(&server.stream);
        spawn("test-dns-tcp", move || serve_tcp(&listener, None, &count));
        server
    }

    /// A UDP server that truncates every answer and a TCP server that answers in
    /// full, on the same loopback port.
    pub fn start_udp_and_tcp() -> Server {
        for _ in 0..20 {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = socket.local_addr().unwrap();
            let Ok(listener) = TcpListener::bind(address) else {
                continue;
            };
            let server = Server::new(address);
            let udp = Arc::clone(&server.udp);
            spawn("test-dns-udp", move || serve_udp(&socket, true, &udp));
            let stream = Arc::clone(&server.stream);
            spawn("test-dns-tcp", move || serve_tcp(&listener, None, &stream));
            return server;
        }
        panic!("no loopback port was free for both UDP and TCP");
    }

    /// A UDP socket on loopback that never answers, kept open by the caller.
    pub fn silent_udp() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    /// A self-signed test certificate and its key.
    pub struct Certificate {
        /// The certificate, in PEM.
        pub pem: String,
        /// The certificate.
        der: CertificateDer<'static>,
        /// The key, in PKCS #8.
        key: Vec<u8>,
    }

    /// A self-signed certificate for `names`, host names or IP addresses.
    pub fn certificate(names: &[&str]) -> Certificate {
        let names = names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        let certified = rcgen::generate_simple_self_signed(names).unwrap();
        Certificate {
            pem: certified.cert.pem(),
            der: certified.cert.der().clone(),
            key: certified.signing_key.serialize_der(),
        }
    }

    /// The TLS server configuration of `certificate`, offering `protocols` by ALPN.
    fn server_config(
        certificate: &Certificate,
        protocols: Vec<Vec<u8>>,
    ) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certificate.key.clone()));
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.der.clone()], key)
            .unwrap();
        config.alpn_protocols = protocols;
        Arc::new(config)
    }

    /// A DNS over TLS server on loopback, with `certificate`.
    pub fn start_tls(certificate: &Certificate) -> Server {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = Server::new(listener.local_addr().unwrap());
        let count = Arc::clone(&server.stream);
        let config = server_config(certificate, Vec::new());
        spawn("test-dns-tls", move || {
            serve_tcp(&listener, Some(&config), &count);
        });
        server
    }

    /// A DNS over HTTPS server on loopback, with `certificate`, which answers at
    /// `/dns-query` and nowhere else.
    pub fn start_https(certificate: &Certificate) -> Server {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = Server::new(listener.local_addr().unwrap());
        let count = Arc::clone(&server.stream);
        let acceptor =
            tokio_rustls::TlsAcceptor::from(server_config(certificate, vec![b"h2".to_vec()]));
        spawn("test-dns-https", move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(serve_https(listener, acceptor, count));
        });
        server
    }

    /// Accept the HTTPS connections of `listener`, forever.
    async fn serve_https(
        listener: TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        count: Arc<AtomicUsize>,
    ) {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let count = Arc::clone(&count);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let Ok(mut connection) = h2::server::handshake(tls).await else {
                    return;
                };
                while let Some(Ok((request, respond))) = connection.accept().await {
                    let count = Arc::clone(&count);
                    tokio::spawn(respond_https(request, respond, count));
                }
            });
        }
    }

    /// Answer one HTTPS request.
    async fn respond_https(
        request: http::Request<h2::RecvStream>,
        mut respond: h2::server::SendResponse<Bytes>,
        count: Arc<AtomicUsize>,
    ) {
        let (parts, mut body) = request.into_parts();
        let mut query = Vec::new();
        while let Some(Ok(chunk)) = body.data().await {
            drop(body.flow_control().release_capacity(chunk.len()));
            query.extend_from_slice(&chunk);
        }
        let reply = (parts.uri.path() == "/dns-query")
            .then(|| answer(&query, false))
            .flatten();
        let (status, reply) = match reply {
            Some(reply) => {
                count.fetch_add(1, Ordering::SeqCst);
                (200, reply)
            },
            None => (404, Vec::new()),
        };
        let response = http::Response::builder()
            .status(status)
            .header("content-type", "application/dns-message")
            .header("content-length", reply.len())
            .body(())
            .unwrap();
        let Ok(mut send) = respond.send_response(response, false) else {
            return;
        };
        drop(send.send_data(Bytes::from(reply), true));
    }

    /// The addresses of the zone for `name`.
    pub fn expected(name: &str) -> BTreeSet<IpAddr> {
        ZONE.iter()
            .filter(|(known, _)| *known == name)
            .flat_map(|(_, addresses)| addresses.iter().map(|text| ip(text)))
            .collect()
    }

    /// The server of `prefix`, `address` and `suffix`.
    pub fn spec(
        prefix: &str,
        address: SocketAddr,
        suffix: &str,
    ) -> DnsServer {
        DnsServer::parse(&format!("{prefix}{address}{suffix}")).unwrap()
    }

    /// A resolver for the server of `prefix`, `server` and `suffix`, trusting `roots`.
    pub fn resolver(
        prefix: &str,
        server: &Server,
        suffix: &str,
        roots: &str,
    ) -> DnsLookup {
        DnsLookup::server_with(
            &spec(prefix, server.address, suffix),
            roots.as_bytes(),
            TIMEOUT,
        )
        .unwrap()
    }
}

#[test]
fn a_name_with_a_and_aaaa_records_gives_both() {
    let server = start_udp(false);
    let lookup = resolver("udp:", &server, "", "");
    let answers = lookup.plain(&[host("both.test")]);
    assert_eq!(answers, [Ok(expected("both.test"))]);
    assert_eq!(expected("both.test").len(), 2);
    assert!(server.udp_queries() >= 2, "an A and an AAAA query");
    assert_eq!(server.stream_queries(), 0);
}

#[test]
fn a_batch_answers_every_name_in_order() {
    let server = start_udp(false);
    let lookup = resolver("", &server, "", "");
    let names = [host("many.test"), host("missing.test"), host("four.test")];
    let answers = lookup.plain(&names);
    assert_eq!(answers.len(), 3);
    assert_eq!(answers[0], Ok(expected("many.test")));
    assert_eq!(
        answers[1],
        Err(LookupError::NotFound {
            resolver: format!("{}", spec("", server.address, "")),
            name: host("missing.test"),
        })
    );
    assert_eq!(answers[2], Ok(expected("four.test")));
    assert_eq!(lookup.plain(&[]), []);
}

#[test]
fn nxdomain_is_not_found() {
    let server = start_tcp();
    let lookup = resolver("tcp:", &server, "", "");
    let answers = lookup.plain(&[host("nowhere.test")]);
    let [Err(error)] = answers.as_slice() else {
        panic!("expected one error, got {answers:?}");
    };
    assert!(matches!(error, LookupError::NotFound { .. }), "{error}");
    assert_eq!(error.resolver(), lookup.name());
    assert_eq!(lookup.name(), format!("tcp:{}", server.address));
}

#[test]
fn tcp_answers_a_and_aaaa_records() {
    let server = start_tcp();
    let lookup = resolver("tcp:", &server, "", "");
    assert_eq!(lookup.plain(&[host("both.test")]), [Ok(expected(
        "both.test"
    ))]);
    assert!(server.stream_queries() >= 2);
}

#[test]
fn a_truncated_udp_answer_is_asked_again_over_tcp() {
    let server = start_udp_and_tcp();
    let lookup = resolver("", &server, "", "");
    assert_eq!(lookup.plain(&[host("both.test")]), [Ok(expected(
        "both.test"
    ))]);
    assert!(server.udp_queries() >= 1, "UDP first");
    assert!(server.stream_queries() >= 1, "then TCP");
}

#[test]
fn a_server_that_never_answers_times_out_within_the_bound() {
    let socket = silent_udp();
    let server = DnsServer::parse(&format!("udp:{}", socket.local_addr().unwrap())).unwrap();
    let timeout = Duration::from_millis(600);
    let lookup = DnsLookup::server_with(&server, b"", timeout).unwrap();
    assert_eq!(lookup.timeout(), timeout);
    let started = Instant::now();
    let answers = lookup.plain(&[host("both.test"), host("four.test")]);
    let elapsed = started.elapsed();
    assert!(
        elapsed < timeout + Duration::from_secs(1),
        "took {elapsed:?}"
    );
    assert_eq!(answers.len(), 2);
    for answer in &answers {
        assert!(
            matches!(answer, Err(LookupError::TimedOut { .. })),
            "{answer:?}"
        );
    }
}

#[test]
fn the_system_resolver_asks_the_nameservers_of_its_configuration() {
    let server = start_udp_and_tcp();
    let text = format!(
        "# test\nnameserver {}\noptions ndots:1\n",
        server.address.ip()
    );
    let lookup = DnsLookup::system_with(&text, server.address.port(), TIMEOUT).unwrap();
    assert_eq!(lookup.name(), SYSTEM_RESOLVER);
    assert_eq!(lookup.plain(&[host("both.test")]), [Ok(expected(
        "both.test"
    ))]);
    let answers = lookup.plain(&[host("nowhere.test")]);
    assert!(
        matches!(answers.as_slice(), [Err(LookupError::NotFound { .. })]),
        "{answers:?}"
    );
}

#[test]
fn a_system_configuration_without_nameservers_is_an_error() {
    let error = DnsLookup::system_with("# nothing\n", 53, TIMEOUT).unwrap_err();
    assert_eq!(error.resolver(), SYSTEM_RESOLVER);
}

#[test]
fn tls_verifies_the_certificate_against_the_address() {
    let certificate = certificate(&["127.0.0.1"]);
    let server = start_tls(&certificate);
    let lookup = resolver("dot:", &server, "", &certificate.pem);
    assert_eq!(lookup.plain(&[host("both.test")]), [Ok(expected(
        "both.test"
    ))]);
    assert!(server.stream_queries() >= 2);
}

#[test]
fn tls_verifies_the_name_of_the_spec_instead() {
    let certificate = certificate(&["dns.test"]);
    let server = start_tls(&certificate);
    let named = resolver("dot:", &server, "#dns.test", &certificate.pem);
    assert_eq!(named.plain(&[host("four.test")]), [Ok(expected(
        "four.test"
    ))]);
    // Without the name, the certificate does not match the address.
    let unnamed = resolver("dot:", &server, "", &certificate.pem);
    let answers = unnamed.plain(&[host("four.test")]);
    assert!(
        matches!(answers.as_slice(), [Err(LookupError::ServerFailure { .. })]),
        "{answers:?}"
    );
}

#[test]
fn tls_refuses_a_certificate_that_is_not_trusted() {
    let trusted = certificate(&["127.0.0.1"]);
    // A certificate of the same address that no server uses, so not the issuer.
    let other = certificate(&["127.0.0.1"]);
    let server = start_tls(&trusted);
    let lookup = resolver("dot:", &server, "", &other.pem);
    let answers = lookup.plain(&[host("four.test")]);
    assert!(
        matches!(answers.as_slice(), [Err(LookupError::ServerFailure { .. })]),
        "{answers:?}"
    );
    assert_eq!(server.stream_queries(), 0);
}

#[test]
fn https_asks_at_the_dns_query_path() {
    let certificate = certificate(&["127.0.0.1"]);
    let server = start_https(&certificate);
    let lookup = resolver("doh:", &server, "", &certificate.pem);
    assert_eq!(lookup.plain(&[host("both.test"), host("many.test")]), [
        Ok(expected("both.test")),
        Ok(expected("many.test"))
    ]);
    assert!(server.stream_queries() >= 4);
    let answers = lookup.plain(&[host("nowhere.test")]);
    assert!(
        matches!(answers.as_slice(), [Err(LookupError::NotFound { .. })]),
        "{answers:?}"
    );
}

#[test]
fn resolvers_answer_from_several_threads_at_once() {
    let server = start_udp(false);
    let lookup = resolver("udp:", &server, "", "");
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                kizz_threads::spawn_scoped(scope, "test-dns-caller", "a test caller", || {
                    lookup.plain(&[host("both.test")])
                })
                .unwrap()
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), [Ok(expected("both.test"))]);
        }
    });
}

/// Each address comes with the TTL of its record: positive and not larger than the
/// record's, for an answer from the server and for the same answer from hickory's own
/// cache, which asks the server nothing more.
#[test]
fn each_address_has_the_ttl_of_its_record() {
    let server = start_udp(false);
    let lookup = resolver("udp:", &server, "", "");
    let record = Duration::from_secs(u64::from(RECORD_TTL));
    let mut queries = Vec::new();
    for _ in 0..2 {
        let answers = lookup.lookup(&[host("many.test")]);
        let [Ok(addresses)] = answers.as_slice() else {
            panic!("expected the addresses, got {answers:?}");
        };
        assert_eq!(
            addresses
                .keys()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            expected("many.test")
        );
        for ttl in addresses.values() {
            assert!(
                *ttl > Duration::ZERO && *ttl <= record,
                "the TTL {ttl:?} of {addresses:?}"
            );
        }
        queries.push(server.udp_queries());
    }
    // An A and an AAAA query for the first lookup; the second came from the cache.
    assert!(queries[0] >= 2, "{queries:?}");
    assert_eq!(queries[0], queries[1]);
}
