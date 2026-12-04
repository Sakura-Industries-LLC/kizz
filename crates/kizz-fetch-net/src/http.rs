// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `https` and `http` fetcher.
//!
//! * The cheap check, [`Fetcher::resolve`], is a conditional `GET`: `If-None-Match` with
//!   the previous `ETag` and `If-Modified-Since` with the previous Last-Modified time. An
//!   answer of 304 is "unchanged". An answer with an `ETag` or a Last-Modified time gives
//!   the new validator without reading the body. A server that sends neither is
//!   downloaded at every check: the body is hashed as it streams, and the validator is
//!   its BLAKE3 hash, so the same body answers "unchanged".
//! * [`Fetcher::get`] streams the body to the sink in parts of at most [`BUFFER_SIZE`]
//!   bytes. An `https` or `http` URL is always one file and has no executable bit.
//! * The URL is sent as written, its path and query verbatim, a trailing `/` included,
//!   and its userinfo as the credentials of basic authentication. The request's headers
//!   are sent to the URL's origin (scheme, host and port), and to no other origin that a
//!   redirect names. Neither a header value nor a password is in an error or a `Debug`
//!   form.
//! * Redirects are followed, at most [`MAX_REDIRECTS`], and never from `https` to `http`.
//! * A request goes through the proxy of its scheme: `https_proxy`
//!   ([`HTTPS_PROXY_LOWER`]) or [`HTTPS_PROXY`] for `https`, `http_proxy`
//!   ([`HTTP_PROXY_LOWER`]) or [`HTTP_PROXY`] for `http`, else `all_proxy`
//!   ([`ALL_PROXY_LOWER`]) or [`ALL_PROXY`], unless `no_proxy` ([`NO_PROXY_LOWER`]), else
//!   [`NO_PROXY`], names its host. Of each pair, the lower-case name wins when both are
//!   set. A proxy is an `http` or `https` proxy, which `CONNECT` opens a tunnel through,
//!   or a SOCKS proxy.
//! * Certificates are checked against [`SSL_CERT_FILE`] and [`SSL_CERT_DIR`] when either
//!   is set, else against the system trust store, the distribution's bundle.
//! * [`CONNECT_TIMEOUT`] bounds a connection, proxy and TLS included, and
//!   [`INACTIVITY_TIMEOUT`] the time without a byte received or sent; a transfer has no
//!   limit on its total time.
//! * The request's cancellation ends an operation within a fraction of a second, with
//!   [`FetchProblem::Cancelled`], whatever the transport was doing.

mod settings;
pub(crate) mod target;
mod transport;

use std::{
    collections::BTreeMap,
    fmt, io,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use kizz_fetch::{
    FetchError, FetchProblem, Fetcher, FileInfo, Request, Resolution, Resolved, Revision, Scheme,
    Source, Validator, ValidatorKind, sink_error,
};
use rustls::crypto::CryptoProvider;
pub use settings::{
    ALL_PROXY, ALL_PROXY_LOWER, HTTP_PROXY, HTTP_PROXY_LOWER, HTTPS_PROXY, HTTPS_PROXY_LOWER,
    NO_PROXY, NO_PROXY_LOWER, SSL_CERT_DIR, SSL_CERT_FILE,
};
use settings::{Settings, load_certificates};
use target::{Target, is_redirect, redirect_allowed};
use transport::{CallingThreadResolver, CancellableTcp, Cancelled, Lookup, system_lookup};
pub(crate) use transport::{LookupFailed, Pinned, addresses_of};
use ureq::{
    Agent, Body, Error, Proxy, Timeout,
    http::{HeaderMap, Response},
    tls::{Certificate, RootCerts, TlsConfig, TlsProvider},
    unversioned::transport::{ConnectProxyConnector, Connector, RustlsConnector, SocksConnector},
};

/// The longest wait for a connection, proxy and TLS handshake included: 30 seconds.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest wait without a byte received or sent: 60 seconds. A transfer has no
/// limit on its total time.
pub const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(60);

/// The most redirects that one operation follows: 10.
pub const MAX_REDIRECTS: u32 = 10;

/// The largest part of a body that the fetcher holds, and so writes to a sink at
/// once: 64 KiB, whatever the size of the body.
pub const BUFFER_SIZE: usize = 64 * 1024;

/// The start of the value of the validator of a body that came with no `ETag` and
/// no Last-Modified time: its BLAKE3 hash follows, in hexadecimal.
const DIGEST_PREFIX: &str = "blake3:";

/// What the user can do about a certificate that is not trusted.
const TRUST_HINT: &str = "kizz trusts the certificates of `SSL_CERT_FILE` and `SSL_CERT_DIR` when \
                          either is set, and otherwise those of the system trust store";

/// The time limits of the HTTP fetcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// The longest wait for a connection, proxy and TLS handshake included.
    pub connect: Duration,
    /// The longest wait without a byte received or sent.
    pub inactivity: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: CONNECT_TIMEOUT,
            inactivity: INACTIVITY_TIMEOUT,
        }
    }
}

/// The fetcher of `https` and `http` URLs.
///
/// It is built from the caller environment and keeps nothing between operations
/// but the trusted certificates, which it reads at its first `https` request. Its
/// `Debug` form shows the time limits, whether a proxy is set, and the paths that
/// the certificates come from (the values of [`SSL_CERT_FILE`] and [`SSL_CERT_DIR`]
/// when either is set); it shows no proxy URL, credential or header value.
pub struct HttpFetcher {
    /// What it takes from the caller environment.
    settings: Settings,
    /// The time limits.
    timeouts: Timeouts,
    /// The cryptography of TLS: `aws-lc-rs`'s, which offers the post-quantum
    /// hybrid key exchange X25519MLKEM768 first.
    provider: Arc<CryptoProvider>,
    /// The trusted certificates, read at the first request that needs them.
    roots: OnceLock<Arc<Vec<Certificate<'static>>>>,
    /// How a host name is looked up: the C library's lookup, on the calling
    /// thread.
    lookup: Lookup,
}

impl HttpFetcher {
    /// The fetcher of the caller environment `environment`, with the time limits
    /// [`CONNECT_TIMEOUT`] and [`INACTIVITY_TIMEOUT`]. It reads the proxy and
    /// certificate names of [`VARIABLES`](crate::VARIABLES) there, and never the
    /// process environment.
    #[must_use]
    pub fn new(environment: &BTreeMap<String, String>) -> Self {
        Self::with_limits(environment, Timeouts::default())
    }

    /// The fetcher of `environment`, with the time limits `timeouts`: for the
    /// crate's tests, which shorten them. Only the feature `testing` offers it.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_timeouts(
        environment: &BTreeMap<String, String>,
        timeouts: Timeouts,
    ) -> Self {
        Self::with_limits(environment, timeouts)
    }

    /// The fetcher of `environment`, with the time limits `timeouts`.
    fn with_limits(
        environment: &BTreeMap<String, String>,
        timeouts: Timeouts,
    ) -> Self {
        Self {
            settings: Settings::new(environment),
            timeouts,
            provider: Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
            roots: OnceLock::new(),
            lookup: system_lookup,
        }
    }

    /// Look host names up with `lookup` in place of the C library: for the crate's
    /// tests, which give the addresses of a name. Only the crate's tests and the
    /// feature `testing` offer it.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_lookup(
        &mut self,
        lookup: Lookup,
    ) {
        self.lookup = lookup;
    }

    /// How the fetcher looks a host name up.
    pub(crate) fn lookup(&self) -> Lookup {
        self.lookup
    }

    /// The name of the variable whose proxy a request to `url` would go through,
    /// or `None` when it would go straight to the host (or `url` is not an
    /// `https` or `http` URL).
    pub(crate) fn proxy_name(
        &self,
        url: &str,
    ) -> Option<&'static str> {
        let target = Target::parse(url)?;
        self.settings.proxy_for(&target).map(|setting| setting.name)
    }

    /// The trusted certificates, read once.
    fn roots(&self) -> Arc<Vec<Certificate<'static>>> {
        Arc::clone(
            self.roots
                .get_or_init(|| Arc::new(load_certificates(&self.settings.certificate_sources()))),
        )
    }

    /// The HTTP client of one request to `target`: no redirect followed, no status
    /// taken as an error, the proxy of `target`, the trusted certificates, the time
    /// limits, and the resolver and connector that start no thread and see the
    /// cancellation of `request`. With `pinned`, the resolver gives its addresses
    /// for its host and port without a lookup, and a request that a proxy would
    /// carry is refused, since the connection would not go to those addresses.
    fn agent(
        &self,
        source: &Source,
        target: &Target,
        request: &Request,
        pinned: Option<&Pinned>,
    ) -> Result<Agent, FetchError> {
        let proxy = match self.settings.proxy_for(target) {
            Some(setting) if pinned.is_some() => {
                return Err(FetchError::new(
                    source,
                    FetchProblem::Usage(format!(
                        "the request must go straight to its checked address, and `{}` would \
                         send it through a proxy",
                        setting.name
                    )),
                ));
            },
            Some(setting) => {
                Some(Proxy::new(&setting.url).map_err(|_| {
                    FetchError::new(
                        source,
                        FetchProblem::Usage(format!(
                            "`{}` is not a proxy URL that kizz can use",
                            setting.name
                        )),
                    )
                })?)
            },
            None => None,
        };
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::Specific(self.roots()))
            .unversioned_rustls_crypto_provider(Arc::clone(&self.provider))
            .build();
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(self.timeouts.connect))
            .timeout_per_read(Some(self.timeouts.inactivity))
            .timeout_per_write(Some(self.timeouts.inactivity))
            .proxy(proxy)
            .tls_config(tls)
            .build();
        let connector = ()
            .chain(SocksConnector::default())
            .chain(ConnectProxyConnector::default())
            .chain(CancellableTcp {
                cancellation: request.cancellation().clone(),
            })
            .chain(RustlsConnector::default());
        let resolver = CallingThreadResolver {
            lookup: self.lookup,
            pinned: pinned.cloned(),
        };
        Ok(Agent::with_parts(config, connector, resolver))
    }

    /// The answer to a `GET` of `source`, after the redirects, with the
    /// conditional headers `conditional`; any status but a redirect is returned.
    fn open(
        &self,
        source: &Source,
        conditional: &[(&'static str, String)],
        request: &Request,
    ) -> Result<Response<Body>, FetchError> {
        let usage = |text: &str| FetchError::new(source, FetchProblem::Usage(text.to_owned()));
        if !matches!(source.scheme(), Scheme::Https | Scheme::Http) {
            return Err(usage(
                "the HTTP fetcher serves `https` and `http` URLs only",
            ));
        }
        let original = Target::parse(source.written())
            .ok_or_else(|| usage("the URL is not an `https` or `http` URL that kizz can send"))?;
        self.follow(
            source,
            &original,
            request.headers(),
            conditional,
            request,
            None,
        )
    }

    /// The answer to a `GET` of `url`, an operation on `source`, after the
    /// redirects; any status but a redirect is returned. `origin_headers`, such as
    /// an authorization header, go to the origin of `url` only, and `headers` to
    /// every request of the chain. For the fetchers whose requests go to a URL of
    /// their own, such as the GitHub fetcher's API requests.
    pub(crate) fn open_url(
        &self,
        source: &Source,
        url: &str,
        origin_headers: &[(String, String)],
        headers: &[(&'static str, String)],
        request: &Request,
    ) -> Result<Response<Body>, FetchError> {
        self.open_pinned(source, url, origin_headers, headers, request, None)
    }

    /// [`HttpFetcher::open_url`], with the requests to the origin of `url`, when
    /// `pinned` is given, made only to its addresses: the resolver gives them for
    /// its host and port without a lookup, and such a request that a proxy would
    /// carry is refused. A redirect to another origin is resolved as usual.
    pub(crate) fn open_pinned(
        &self,
        source: &Source,
        url: &str,
        origin_headers: &[(String, String)],
        headers: &[(&'static str, String)],
        request: &Request,
        pinned: Option<&Pinned>,
    ) -> Result<Response<Body>, FetchError> {
        let original = Target::parse(url).ok_or_else(|| {
            FetchError::new(
                source,
                FetchProblem::Usage(
                    "the request's URL is not an `https` or `http` URL that kizz can send"
                        .to_owned(),
                ),
            )
        })?;
        self.follow(source, &original, origin_headers, headers, request, pinned)
    }

    /// The answer to a `GET` of `original` for an operation on `source`, after the
    /// redirects, with `origin_headers` on the requests to the origin of `original`
    /// and `headers` on every request; any status but a redirect is returned. The
    /// requests to the origin of `original` go to the addresses of `pinned` when
    /// it is given.
    fn follow(
        &self,
        source: &Source,
        original: &Target,
        origin_headers: &[(String, String)],
        headers: &[(&'static str, String)],
        request: &Request,
        pinned: Option<&Pinned>,
    ) -> Result<Response<Body>, FetchError> {
        let mut current = original.clone();
        let mut followed: u32 = 0;
        loop {
            request.check_cancelled(source)?;
            let (own, pin) = if current.same_origin(original) {
                (origin_headers, pinned)
            } else {
                (&[][..], None)
            };
            let response = self.send(source, &current, own, headers, request, pin)?;
            let status = response.status().as_u16();
            if !is_redirect(status) {
                return Ok(response);
            }
            let refused = |hint: &str| {
                FetchError::new(source, FetchProblem::Refused(status)).with_hint(hint.to_owned())
            };
            let next = header_text(response.headers(), "location")
                .ok_or_else(|| refused("the redirect names no `Location`"))?;
            let next = current.join(&next).ok_or_else(|| {
                refused("the redirect names no `https` or `http` URL that kizz can follow")
            })?;
            if !redirect_allowed(current.scheme(), next.scheme()) {
                return Err(refused(
                    "the redirect goes from `https` to `http`, which kizz never follows",
                ));
            }
            if followed >= MAX_REDIRECTS {
                return Err(refused(&format!(
                    "kizz follows at most {MAX_REDIRECTS} redirects, and this is one more"
                )));
            }
            followed = followed.saturating_add(1);
            current = next;
        }
    }

    /// Whether `url` is an `https` or `http` URL that the fetcher can send.
    pub(crate) fn can_send(url: &str) -> bool {
        Target::parse(url).is_some()
    }

    /// The answer to one `GET` of `target`, with `headers` and the conditional
    /// headers `conditional`, to the addresses of `pinned` when it is given.
    fn send(
        &self,
        source: &Source,
        target: &Target,
        headers: &[(String, String)],
        conditional: &[(&'static str, String)],
        request: &Request,
        pinned: Option<&Pinned>,
    ) -> Result<Response<Body>, FetchError> {
        let agent = self.agent(source, target, request, pinned)?;
        let mut builder = agent.get(target.url());
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        for (name, value) in conditional {
            builder = builder.header(*name, value.as_str());
        }
        builder
            .call()
            .map_err(|error| self.error(source, &error, request))
    }

    /// Stream the body of `response` to `sink`, in parts of at most
    /// [`BUFFER_SIZE`] bytes, checking the cancellation of `request` before each.
    pub(crate) fn copy(
        &self,
        source: &Source,
        response: Response<Body>,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        let mut reader = response.into_body().into_reader();
        let mut buffer = vec![0_u8; BUFFER_SIZE];
        loop {
            request.check_cancelled(source)?;
            let read = match io::Read::read(&mut reader, &mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(self.error(source, &Error::from(error), request)),
            };
            if read == 0 {
                return Ok(());
            }
            let part = buffer.get(..read).ok_or_else(|| {
                FetchError::new(
                    source,
                    FetchProblem::Local("the HTTP client read more than its buffer".to_owned()),
                )
            })?;
            sink.write_all(part)
                .map_err(|error| sink_error(source, &error))?;
        }
    }

    /// The fetcher error of `error`, from an operation on `source`: "cancelled"
    /// whenever `request` was cancelled.
    fn error(
        &self,
        source: &Source,
        error: &Error,
        request: &Request,
    ) -> FetchError {
        let problem = if request.is_cancelled() {
            FetchProblem::Cancelled
        } else {
            self.problem(error)
        };
        let untrusted = matches!(&problem, FetchProblem::Tls(_));
        let error = FetchError::new(source, problem);
        if untrusted {
            error.with_hint(TRUST_HINT)
        } else {
            error
        }
    }

    /// The problem that `error` of the HTTP client is. Its text holds no URL and
    /// no header value.
    fn problem(
        &self,
        error: &Error,
    ) -> FetchProblem {
        match error {
            Error::Timeout(Timeout::Connect) => {
                FetchProblem::Timeout(format!(
                    "no connection within {}",
                    duration_text(self.timeouts.connect)
                ))
            },
            Error::Timeout(_) => self.inactive(),
            Error::HostNotFound => FetchProblem::Dns("the host name has no address".to_owned()),
            Error::Other(inner) => {
                if let Some(lookup) = inner.downcast_ref::<LookupFailed>() {
                    FetchProblem::Dns(lookup.to_string())
                } else if inner.is::<Cancelled>() {
                    FetchProblem::Cancelled
                } else {
                    FetchProblem::Connection("the connection failed".to_owned())
                }
            },
            Error::Io(io_error) => self.io_problem(io_error),
            Error::Rustls(tls) => FetchProblem::Tls(tls.to_string()),
            Error::Tls(text) => FetchProblem::Tls((*text).to_owned()),
            Error::Pem(_) => {
                FetchProblem::Tls("a trusted certificate could not be read".to_owned())
            },
            Error::TlsRequired => FetchProblem::Tls("the connection is not encrypted".to_owned()),
            Error::Protocol(_) | Error::BodyStalled => {
                FetchProblem::Connection("the server's answer is not valid HTTP/1.1".to_owned())
            },
            Error::LargeResponseHeader(..) => {
                FetchProblem::Connection(
                    "the server's answer has headers that are too large".to_owned(),
                )
            },
            Error::ConnectProxyFailed(reason) => {
                FetchProblem::Connection(format!("the proxy refused the connection: {reason}"))
            },
            Error::InvalidProxyUrl => FetchProblem::Usage("a proxy URL is not valid".to_owned()),
            Error::BadUri(_) | Error::RequireHttpsOnly(_) => {
                FetchProblem::Usage("the URL is not a valid HTTP URL".to_owned())
            },
            Error::Http(_) => {
                FetchProblem::Usage(
                    "a request header has a name or a value that HTTP does not allow".to_owned(),
                )
            },
            Error::StatusCode(status) => {
                FetchProblem::from_http_status(*status).unwrap_or(FetchProblem::Refused(*status))
            },
            _ => FetchProblem::Connection("the HTTP client failed".to_owned()),
        }
    }

    /// The problem that the I/O error `error` is.
    fn io_problem(
        &self,
        error: &io::Error,
    ) -> FetchProblem {
        if let Some(inner) = error.get_ref() {
            if inner.is::<Cancelled>() {
                return FetchProblem::Cancelled;
            }
            if let Some(tls) = inner.downcast_ref::<rustls::Error>() {
                return FetchProblem::Tls(tls.to_string());
            }
            if let Some(lookup) = inner.downcast_ref::<LookupFailed>() {
                return FetchProblem::Dns(lookup.to_string());
            }
            if let Some(wrapped) = inner.downcast_ref::<Error>() {
                return self.problem(wrapped);
            }
        }
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => self.inactive(),
            _ => FetchProblem::Connection(error.to_string()),
        }
    }

    /// The problem of a transfer that stalled for the inactivity time limit.
    fn inactive(&self) -> FetchProblem {
        FetchProblem::Timeout(format!(
            "nothing was received or sent for {}",
            duration_text(self.timeouts.inactivity)
        ))
    }
}

impl fmt::Debug for HttpFetcher {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("HttpFetcher")
            .field("timeouts", &self.timeouts)
            .field("proxy", &self.settings.has_proxy())
            .field("certificates", &self.settings.certificate_sources())
            .finish_non_exhaustive()
    }
}

impl Fetcher for HttpFetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        let conditional = previous.map_or_default(conditional_headers);
        let response = self.open(source, &conditional, request)?;
        if response.status().as_u16() == 304 {
            return if conditional.is_empty() {
                Err(FetchError::new(source, FetchProblem::Refused(304)))
            } else {
                Ok(Resolution::Unchanged(None))
            };
        }
        if let Some(error) = refusal(source, &response) {
            return Err(error);
        }
        let sent = validator_of(response.headers());
        let resolved = if sent.is_empty() {
            let mut hasher = blake3::Hasher::new();
            self.copy(source, response, request, &mut hasher)?;
            Resolved {
                validator: Validator::new([(
                    ValidatorKind::Object,
                    format!("{DIGEST_PREFIX}{}", hasher.finalize().to_hex()),
                )]),
                revision: None,
            }
        } else {
            Resolved {
                revision: sent.get(ValidatorKind::ETag).map(Revision::new),
                validator: sent,
            }
        };
        Ok(
            if previous.is_some_and(|previous| previous.matches(&resolved.validator)) {
                Resolution::Unchanged(None)
            } else {
                Resolution::Changed(resolved)
            },
        )
    }

    fn get(
        &self,
        source: &Source,
        _at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        let response = self.open(source, &[], request)?;
        if response.status().as_u16() == 304 {
            return Err(FetchError::new(source, FetchProblem::Refused(304)));
        }
        if let Some(error) = refusal(source, &response) {
            return Err(error);
        }
        self.copy(source, response, request, sink)?;
        Ok(FileInfo::default())
    }
}

/// The conditional headers of a check against `previous`: `If-None-Match` with
/// its `ETag`, and `If-Modified-Since` with its Last-Modified time.
fn conditional_headers(previous: &Validator) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    if let Some(etag) = previous.get(ValidatorKind::ETag) {
        headers.push(("If-None-Match", etag.to_owned()));
    }
    if let Some(modified) = previous.get(ValidatorKind::LastModified) {
        headers.push(("If-Modified-Since", modified.to_owned()));
    }
    headers
}

/// The validator that the headers `headers` of an answer give: its `ETag` and its
/// Last-Modified time, as sent; empty when it has neither.
fn validator_of(headers: &HeaderMap) -> Validator {
    let mut parts = Vec::new();
    if let Some(etag) = header_text(headers, "etag") {
        parts.push((ValidatorKind::ETag, etag));
    }
    if let Some(modified) = header_text(headers, "last-modified") {
        parts.push((ValidatorKind::LastModified, modified));
    }
    Validator::new(parts)
}

/// The value of the header `name` of `headers` as text, trimmed, or `None` when
/// it is missing, empty or not text.
pub(crate) fn header_text(
    headers: &HeaderMap,
    name: &str,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The error of an answer whose status is not a success, or `None` for a
/// success. A 429 says when to ask again when its `Retry-After` gives seconds.
fn refusal(
    source: &Source,
    response: &Response<Body>,
) -> Option<FetchError> {
    let problem = match FetchProblem::from_http_status(response.status().as_u16())? {
        FetchProblem::TooManyRequests { .. } => {
            FetchProblem::TooManyRequests {
                resets_at: retry_after(response.headers()),
            }
        },
        problem => problem,
    };
    Some(FetchError::new(source, problem))
}

/// When to ask again, in seconds since the Unix epoch, from a `Retry-After` that
/// gives a number of seconds.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let seconds: u64 = header_text(headers, "retry-after")?.parse().ok()?;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs()
        .checked_add(seconds)
}

/// `duration` as text: whole seconds, or milliseconds when it is not a whole
/// number of seconds.
fn duration_text(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        format!("{} seconds", duration.as_secs())
    } else {
        format!("{} milliseconds", duration.as_millis())
    }
}

/// Unit tests for the fetcher's cryptography, which open no connection.
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rustls::NamedGroup;

    use super::HttpFetcher;

    /// The provider that the fetcher hands to `rustls` offers the post-quantum
    /// hybrid key exchange X25519MLKEM768, and offers it first.
    #[test]
    fn provider_offers_post_quantum_key_exchange_first() -> Result<(), String> {
        let fetcher = HttpFetcher::new(&BTreeMap::new());
        let groups: Vec<NamedGroup> = fetcher
            .provider
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect();
        if groups.first() == Some(&NamedGroup::X25519MLKEM768) {
            Ok(())
        } else {
            Err(format!(
                "X25519MLKEM768 is not the first key exchange group: {groups:?}"
            ))
        }
    }
}
