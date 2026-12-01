// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Loopback servers for the tests of the HTTP fetcher: plain HTTP and TLS, each on
//! `127.0.0.1` at a port of its own, which record every request and answer with a
//! handler. Every server also acts as a proxy: it answers a `CONNECT` with 200 and
//! then serves the request that comes through the tunnel itself.

#![allow(
    dead_code,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    reason = "test code: each test executable uses the part of the support that it needs, and \
              the servers start threads, lock and unwrap"
)]

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use kizz_fetch::{Cancellation, Request};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};

/// The longest request head that a server reads.
const LONGEST_HEAD: usize = 64 * 1024;

/// How long a stalled server waits before it gives up its connection.
const STALL: Duration = Duration::from_secs(30);

/// The path of the test file `name` of `tests/data`.
pub fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

/// A caller environment of `pairs`.
pub fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// A caller environment that trusts the test authority, `tests/data/ca.pem`, and
/// holds `pairs`.
pub fn trusting(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut environment = environment(pairs);
    environment.insert(
        "SSL_CERT_FILE".to_owned(),
        data("ca.pem").display().to_string(),
    );
    environment
}

/// A request that is not cancelled and has no header.
pub fn request() -> Request {
    Request::new(Cancellation::new())
}

/// One request that a server received.
#[derive(Debug, Clone)]
pub struct Recorded {
    /// The request line, such as `GET /file HTTP/1.1`.
    pub line: String,
    /// The headers, names lower-cased, in the order received.
    pub headers: Vec<(String, String)>,
}

impl Recorded {
    /// The value of the header `name`, lower-case.
    pub fn header(
        &self,
        name: &str,
    ) -> Option<&str> {
        self.headers
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    /// The path and query of the request line.
    pub fn target(&self) -> &str {
        self.line.split(' ').nth(1).unwrap_or_default()
    }
}

/// How a server stalls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stall {
    /// It answers in full.
    Never,
    /// It sends nothing back.
    BeforeHeaders,
    /// It sends the headers, with a `Content-Length` of this many bytes, and the
    /// body it has, and then nothing more.
    MidBody(usize),
}

/// A server's answer.
#[derive(Debug, Clone)]
pub struct Reply {
    /// The status.
    pub status: u16,
    /// The headers, beside `Content-Length` and `Connection`.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
    /// How it stalls.
    pub stall: Stall,
}

impl Reply {
    /// An answer of `status` with `body`.
    pub fn new(
        status: u16,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            stall: Stall::Never,
        }
    }

    /// The answer with the header `name: value`.
    pub fn header(
        mut self,
        name: &str,
        value: &str,
    ) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// The answer, stalling as `stall` says.
    pub const fn stalling(
        mut self,
        stall: Stall,
    ) -> Self {
        self.stall = stall;
        self
    }
}

/// What answers a request.
pub type Handler = Arc<dyn Fn(&Recorded) -> Reply + Send + Sync>;

/// A loopback server that runs until the test executable ends.
pub struct Server {
    /// Its port on `127.0.0.1`.
    pub port: u16,
    /// Whether it speaks TLS.
    tls: bool,
    /// Every request it received, in order.
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Server {
    /// A plain HTTP server that answers with `handler`.
    pub fn http(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        Self::start(None, Arc::new(handler))
    }

    /// A TLS server, with the certificate of `localhost` and `127.0.0.1` that the
    /// test authority signed, that answers with `handler`.
    pub fn https(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        let certificates: Vec<CertificateDer<'static>> =
            CertificateDer::pem_file_iter(data("server.pem"))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
        let key = PrivateKeyDer::from_pem_file(data("server-key.pem")).unwrap();
        let config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certificates, key)
                .unwrap();
        Self::start(Some(Arc::new(config)), Arc::new(handler))
    }

    /// A server that answers with `handler`, over TLS with `tls` when given.
    fn start(
        tls: Option<Arc<ServerConfig>>,
        handler: Handler,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let secure = tls.is_some();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let outcome = if let Some(config) = &tls {
                    ServerConnection::new(Arc::clone(config))
                        .map_err(io::Error::other)
                        .and_then(|connection| {
                            serve(&mut StreamOwned::new(connection, stream), &handler, &log)
                        })
                } else {
                    let mut stream = stream;
                    serve(&mut stream, &handler, &log)
                };
                drop(outcome);
            }
        });
        Self {
            port,
            tls: secure,
            requests,
        }
    }

    /// The URL of `path` on this server, by the host name `localhost`.
    pub fn url(
        &self,
        path: &str,
    ) -> String {
        self.url_on("localhost", path)
    }

    /// The URL of `path` on this server, by the host `host`.
    pub fn url_on(
        &self,
        host: &str,
        path: &str,
    ) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{host}:{}{path}", self.port)
    }

    /// Every request received so far.
    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

/// Serve one connection: read a request, record it, and answer it; after a
/// `CONNECT`, answer 200 and serve the request that the tunnel carries.
fn serve(
    stream: &mut (impl Read + Write),
    handler: &Handler,
    log: &Mutex<Vec<Recorded>>,
) -> io::Result<()> {
    loop {
        let recorded = read_head(stream)?;
        log.lock().unwrap().push(recorded.clone());
        if recorded.line.starts_with("CONNECT ") {
            stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
            stream.flush()?;
            continue;
        }
        let reply = handler(&recorded);
        return answer(stream, &reply);
    }
}

/// Write `reply` to `stream`, stalling as it says.
fn answer(
    stream: &mut impl Write,
    reply: &Reply,
) -> io::Result<()> {
    if reply.stall == Stall::BeforeHeaders {
        thread::sleep(STALL);
        return Ok(());
    }
    let length = match reply.stall {
        Stall::MidBody(length) => length,
        Stall::Never | Stall::BeforeHeaders => reply.body.len(),
    };
    let mut head = format!("HTTP/1.1 {} Test\r\n", reply.status);
    for (name, value) in &reply.headers {
        head = format!("{head}{name}: {value}\r\n");
    }
    let head = format!("{head}Content-Length: {length}\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&reply.body)?;
    stream.flush()?;
    if matches!(reply.stall, Stall::MidBody(_)) {
        thread::sleep(STALL);
    }
    Ok(())
}

/// Read a request head from `stream`, up to the empty line.
fn read_head(stream: &mut impl Read) -> io::Result<Recorded> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > LONGEST_HEAD || stream.read(&mut byte)? == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n").filter(|line| !line.is_empty());
    let line = lines.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|header| header.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Ok(Recorded { line, headers })
}

/// A port on `127.0.0.1` that nothing listens on: it was bound, then released.
pub fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}
