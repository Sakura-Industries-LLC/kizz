// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The HTTP fetcher against loopback servers that the tests start: the cheap
//! check, the content, the URL and headers as sent, redirects, the classes of
//! failures, TLS trust, proxies, streaming and cancellation. No test reaches the
//! network beyond `127.0.0.1`.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: the tests assert, compute, start threads, lock and unwrap"
)]

mod support;

use std::{
    io,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use kizz_fetch::{
    Cancellation, ErrorClass, FetchError, FetchProblem, Fetcher, Request, Resolution, Resolved,
    Revision, Source, Validator, ValidatorKind,
};
use kizz_fetch_net::{BUFFER_SIZE, HttpFetcher, MAX_REDIRECTS, Timeouts};
use support::{Recorded, Reply, Server, Stall, closed_port, data, environment, request, trusting};

/// A Last-Modified time that the servers send.
const MODIFIED: &str = "Wed, 21 Oct 2026 07:28:00 GMT";

/// The source of `url`.
fn source(url: &str) -> Source {
    Source::parse(url).unwrap()
}

/// The answer of a check of `url` against `previous`.
fn resolve(
    fetcher: &HttpFetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Result<Resolution, FetchError> {
    fetcher.resolve(&source(url), previous, &request())
}

/// The validator and revision of a check of `url` that must answer "changed".
fn changed(
    fetcher: &HttpFetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Resolved {
    match resolve(fetcher, url, previous).unwrap() {
        Resolution::Changed(resolved) => resolved,
        Resolution::Unchanged(newer) => panic!("{url} answered unchanged: {newer:?}"),
    }
}

/// The content of `url`, with `request`.
fn content_with(
    fetcher: &HttpFetcher,
    url: &str,
    request: &Request,
) -> Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    let at = Resolved {
        validator: Validator::none(),
        revision: None,
    };
    let info = fetcher.get(&source(url), &at, request, &mut bytes)?;
    assert!(!info.executable, "an http file has no executable bit");
    Ok(bytes)
}

/// The content of `url`.
fn content(
    fetcher: &HttpFetcher,
    url: &str,
) -> Result<Vec<u8>, FetchError> {
    content_with(fetcher, url, &request())
}

/// The error of `outcome`, which must have failed.
fn failure<T: std::fmt::Debug>(outcome: Result<T, FetchError>) -> FetchError {
    outcome.unwrap_err()
}

/// A fetcher of an empty environment.
fn plain() -> HttpFetcher {
    HttpFetcher::new(&environment(&[]))
}

/// A sink that records the size of each write.
#[derive(Default)]
struct Recording {
    /// The bytes received.
    bytes: Vec<u8>,
    /// The size of each write.
    writes: Vec<usize>,
}

impl io::Write for Recording {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        self.writes.push(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A first check and a download give the body and a validator; a second check
/// with that validator sends `If-None-Match` and `If-Modified-Since`, and the 304
/// answers "unchanged"; a changed `ETag` answers the new validator.
#[test]
fn checks_are_conditional_requests() {
    let current = Arc::new(Mutex::new(("\"v1\"".to_owned(), b"first".to_vec())));
    let state = Arc::clone(&current);
    let server = Server::http(move |recorded: &Recorded| {
        let (etag, body) = state.lock().unwrap().clone();
        if recorded.header("if-none-match") == Some(etag.as_str()) {
            Reply::new(304, "")
        } else {
            Reply::new(200, body)
                .header("ETag", &etag)
                .header("Last-Modified", MODIFIED)
        }
    });
    let fetcher = plain();
    let url = server.url("/file.txt");
    let first = changed(&fetcher, &url, None);
    assert_eq!(first.validator.get(ValidatorKind::ETag), Some("\"v1\""));
    assert_eq!(
        first.validator.get(ValidatorKind::LastModified),
        Some(MODIFIED)
    );
    assert_eq!(
        first.revision.as_ref().map(Revision::as_str),
        Some("\"v1\"")
    );
    assert_eq!(content(&fetcher, &url).unwrap(), b"first");
    let check = server.requests().len();
    assert_eq!(
        resolve(&fetcher, &url, Some(&first.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    let conditional = &server.requests()[check];
    assert_eq!(conditional.header("if-none-match"), Some("\"v1\""));
    assert_eq!(conditional.header("if-modified-since"), Some(MODIFIED));
    *current.lock().unwrap() = ("\"v2\"".to_owned(), b"second".to_vec());
    let second = changed(&fetcher, &url, Some(&first.validator));
    assert_eq!(second.validator.get(ValidatorKind::ETag), Some("\"v2\""));
    assert_ne!(second.validator, first.validator);
    assert_eq!(content(&fetcher, &url).unwrap(), b"second");
}

/// A server that sends no validator is downloaded at every check: the same body
/// answers "unchanged", a changed body answers a new validator.
#[test]
fn a_server_without_validators_is_compared_by_hash() {
    let body = Arc::new(Mutex::new(b"one".to_vec()));
    let state = Arc::clone(&body);
    let server = Server::http(move |_: &Recorded| Reply::new(200, state.lock().unwrap().clone()));
    let fetcher = plain();
    let url = server.url("/plain");
    let first = changed(&fetcher, &url, None);
    assert_eq!(first.validator.get(ValidatorKind::ETag), None);
    assert!(first.validator.get(ValidatorKind::Object).is_some());
    assert_eq!(first.revision, None);
    assert_eq!(
        resolve(&fetcher, &url, Some(&first.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    *body.lock().unwrap() = b"two".to_vec();
    let second = changed(&fetcher, &url, Some(&first.validator));
    assert_ne!(second.validator, first.validator);
    let requests = server.requests();
    assert_eq!(requests.len(), 3, "every check downloads");
    assert!(
        requests
            .iter()
            .all(|recorded| recorded.header("if-none-match").is_none())
    );
}

/// The request line carries the path and the query exactly as written, and the
/// request's headers reach the server.
#[test]
fn the_url_and_headers_are_sent_as_written() {
    let server = Server::http(|_: &Recorded| Reply::new(200, "ok"));
    let fetcher = plain();
    let url = server.url("/a/b%20c/file.txt?x=1&y=%2F&z");
    let with_headers = request().with_headers([
        ("Authorization".to_owned(), "Bearer s3cret-token".to_owned()),
        ("X-Kizz".to_owned(), "yes".to_owned()),
    ]);
    assert_eq!(content_with(&fetcher, &url, &with_headers).unwrap(), b"ok");
    let recorded = &server.requests()[0];
    assert_eq!(recorded.line, "GET /a/b%20c/file.txt?x=1&y=%2F&z HTTP/1.1");
    assert_eq!(
        recorded.header("authorization"),
        Some("Bearer s3cret-token")
    );
    assert_eq!(recorded.header("x-kizz"), Some("yes"));
    assert_eq!(recorded.header("accept-encoding"), None);
}

/// The userinfo of the URL is sent as basic authentication.
#[test]
fn userinfo_is_sent_as_basic_authentication() {
    let server = Server::http(|_: &Recorded| Reply::new(200, "ok"));
    let url = format!("http://user:secret@localhost:{}/private", server.port);
    assert_eq!(content(&plain(), &url).unwrap(), b"ok");
    assert_eq!(
        server.requests()[0].header("authorization"),
        // The base64 of `user:secret`.
        // cspell:disable-next-line
        Some("Basic dXNlcjpzZWNyZXQ=")
    );
}

/// No error text and no `Debug` form holds a header value, a password of the
/// URL or a password of a proxy.
#[test]
fn errors_and_debug_forms_hold_no_secret() {
    let server = Server::http(|_: &Recorded| Reply::new(404, "missing"));
    let fetcher = HttpFetcher::new(&environment(&[
        ("HTTPS_PROXY", "http://proxy-user:proxy-secret@127.0.0.1:1"),
        ("NO_PROXY", "*"),
    ]));
    let with_headers =
        request().with_headers([("Authorization".to_owned(), "Bearer s3cret-token".to_owned())]);
    let missing = failure(content_with(
        &fetcher,
        &server.url("/missing"),
        &with_headers,
    ));
    assert_eq!(missing.problem(), &FetchProblem::NotFound);
    let refused = failure(content_with(
        &fetcher,
        &format!("http://user:url-secret@localhost:{}/file", closed_port()),
        &with_headers,
    ));
    assert_eq!(refused.class(), ErrorClass::NoAnswer);
    for text in [
        missing.to_string(),
        format!("{missing:?}"),
        refused.to_string(),
        format!("{refused:?}"),
        format!("{fetcher:?}"),
        format!("{with_headers:?}"),
    ] {
        for secret in ["s3cret-token", "url-secret", "proxy-secret"] {
            assert!(!text.contains(secret), "{text} shows {secret}");
        }
    }
}

/// A URL whose path ends in `/` is one file: it is checked and fetched, and the
/// request line carries the trailing `/` (D3.2).
#[test]
fn a_trailing_slash_is_one_file() {
    let server = Server::http(|_: &Recorded| Reply::new(200, "latest").header("ETag", "\"l\""));
    let fetcher = plain();
    let url = server.url("/download/latest/");
    let resolved = changed(&fetcher, &url, None);
    assert_eq!(resolved.validator.get(ValidatorKind::ETag), Some("\"l\""));
    assert_eq!(content(&fetcher, &url).unwrap(), b"latest");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|recorded| recorded.line == "GET /download/latest/ HTTP/1.1")
    );
}

/// A server whose `/r/<n>` redirects to `/r/<n - 1>`, and whose `/r/0` answers.
fn chain() -> Server {
    Server::http(|recorded: &Recorded| {
        let left: u32 = recorded
            .target()
            .strip_prefix("/r/")
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        if left == 0 {
            Reply::new(200, "end")
        } else {
            Reply::new(302, "").header("Location", &format!("/r/{}", left - 1))
        }
    })
}

/// A chain of 10 redirects is followed, and a chain of 11 fails as a definite
/// answer.
#[test]
fn at_most_ten_redirects_are_followed() {
    let server = chain();
    let fetcher = plain();
    assert_eq!(
        content(&fetcher, &server.url(&format!("/r/{MAX_REDIRECTS}"))).unwrap(),
        b"end"
    );
    let too_many = failure(content(
        &fetcher,
        &server.url(&format!("/r/{}", MAX_REDIRECTS + 1)),
    ));
    assert_eq!(too_many.problem(), &FetchProblem::Refused(302));
    assert_eq!(too_many.class(), ErrorClass::Definite);
    assert!(
        too_many.to_string().contains("at most 10 redirects"),
        "{too_many}"
    );
}

/// A redirect from http to https and one from https to https are followed; one
/// from https to http is refused as a definite answer.
#[test]
fn redirects_never_go_from_https_to_http() {
    let plain_server = Server::http(|_: &Recorded| Reply::new(200, "plain"));
    let plain_url = plain_server.url("/file");
    let secure = Server::https(move |recorded: &Recorded| {
        match recorded.target() {
            "/down" => Reply::new(301, "").header("Location", &plain_url),
            "/moved" => Reply::new(307, "").header("Location", "/file"),
            _ => Reply::new(200, "secure"),
        }
    });
    let secure_url = secure.url("/file");
    let upgrade =
        Server::http(move |_: &Recorded| Reply::new(308, "").header("Location", &secure_url));
    let fetcher = HttpFetcher::new(&trusting(&[]));
    assert_eq!(content(&fetcher, &upgrade.url("/up")).unwrap(), b"secure");
    assert_eq!(content(&fetcher, &secure.url("/moved")).unwrap(), b"secure");
    let down = failure(content(&fetcher, &secure.url("/down")));
    assert_eq!(down.problem(), &FetchProblem::Refused(301));
    assert_eq!(down.class(), ErrorClass::Definite);
    assert!(
        down.to_string().contains("from `https` to `http`"),
        "{down}"
    );
    assert!(
        plain_server.requests().is_empty(),
        "the http URL was never requested"
    );
}

/// The request's headers go to the URL's origin, and not to another origin that
/// a redirect names.
#[test]
fn headers_stay_with_their_origin() {
    let other = Server::http(|_: &Recorded| Reply::new(200, "other"));
    let other_url = other.url_on("127.0.0.1", "/file");
    let first = Server::http(move |recorded: &Recorded| {
        if recorded.target() == "/away" {
            Reply::new(302, "").header("Location", &other_url)
        } else {
            Reply::new(302, "").header("Location", "/away")
        }
    });
    let with_headers =
        request().with_headers([("Authorization".to_owned(), "Bearer s3cret-token".to_owned())]);
    assert_eq!(
        content_with(&plain(), &first.url("/start"), &with_headers).unwrap(),
        b"other"
    );
    let firsts = first.requests();
    assert_eq!(firsts.len(), 2);
    assert!(
        firsts
            .iter()
            .all(|recorded| recorded.header("authorization").is_some())
    );
    assert_eq!(other.requests()[0].header("authorization"), None);
}

/// 404, 410, 401 and 403 are definite answers; 500, 503 and 429 are "no answer",
/// and a 429 with `Retry-After` says when to ask again.
#[test]
fn statuses_fall_into_their_classes() {
    let server = Server::http(|recorded: &Recorded| {
        let status: u16 = recorded
            .target()
            .trim_start_matches('/')
            .parse()
            .unwrap_or(500);
        let reply = Reply::new(status, "status");
        if status == 429 {
            reply.header("Retry-After", "120")
        } else {
            reply
        }
    });
    let fetcher = plain();
    for (status, class) in [
        (404, ErrorClass::Definite),
        (410, ErrorClass::Definite),
        (401, ErrorClass::Definite),
        (403, ErrorClass::Definite),
        (500, ErrorClass::NoAnswer),
        (503, ErrorClass::NoAnswer),
        (429, ErrorClass::NoAnswer),
    ] {
        let url = server.url(&format!("/{status}"));
        let checked = failure(resolve(&fetcher, &url, None));
        assert_eq!(checked.class(), class, "{status}: {checked}");
        let downloaded = failure(content(&fetcher, &url));
        assert_eq!(downloaded.class(), class, "{status}: {downloaded}");
    }
    let limited = failure(resolve(&fetcher, &server.url("/429"), None));
    assert!(
        matches!(limited.problem(), FetchProblem::TooManyRequests {
            resets_at: Some(_)
        }),
        "{limited:?}"
    );
}

/// A refused connection and a host name that cannot resolve are "no answer".
#[test]
fn connection_failures_are_no_answer() {
    let fetcher = plain();
    let refused = failure(resolve(
        &fetcher,
        &format!("http://localhost:{}/f", closed_port()),
        None,
    ));
    assert!(
        matches!(refused.problem(), FetchProblem::Connection(_)),
        "{refused:?}"
    );
    assert_eq!(refused.class(), ErrorClass::NoAnswer);
    let label: String = std::iter::repeat_n('a', 64).collect();
    let unresolvable = failure(resolve(
        &fetcher,
        &format!("http://{label}.invalid/f"),
        None,
    ));
    assert!(
        matches!(unresolvable.problem(), FetchProblem::Dns(_)),
        "{unresolvable:?}"
    );
    assert_eq!(unresolvable.class(), ErrorClass::NoAnswer);
}

/// A loopback TLS server is trusted when `SSL_CERT_FILE` or `SSL_CERT_DIR` of the
/// fetcher's environment holds its authority, and refused, as "no answer",
/// when it holds another authority or when the system trust store is used.
#[test]
fn tls_trusts_the_configured_authorities() {
    let server = Server::https(|_: &Recorded| Reply::new(200, "secure"));
    let url = server.url("/file");
    assert_eq!(
        content(&HttpFetcher::new(&trusting(&[])), &url).unwrap(),
        b"secure"
    );
    let directory = data("");
    let by_directory = HttpFetcher::new(&environment(&[(
        "SSL_CERT_DIR",
        directory.to_str().unwrap(),
    )]));
    assert_eq!(content(&by_directory, &url).unwrap(), b"secure");
    let other_ca = data("other-ca.pem");
    let other = HttpFetcher::new(&environment(&[(
        "SSL_CERT_FILE",
        other_ca.to_str().unwrap(),
    )]));
    for fetcher in [other, plain()] {
        let untrusted = failure(resolve(&fetcher, &url, None));
        assert!(
            matches!(untrusted.problem(), FetchProblem::Tls(_)),
            "{untrusted:?}"
        );
        assert_eq!(untrusted.class(), ErrorClass::NoAnswer);
        assert!(
            untrusted.to_string().contains("SSL_CERT_FILE"),
            "{untrusted}"
        );
    }
}

/// A server that stops sending, before its headers or in the middle of its body,
/// fails as a timeout, "no answer", once the inactivity limit passes.
#[test]
fn a_stalled_server_times_out() {
    let server = Server::http(|recorded: &Recorded| {
        let stall = if recorded.target() == "/before" {
            Stall::BeforeHeaders
        } else {
            Stall::MidBody(1000)
        };
        Reply::new(200, "partial").stalling(stall)
    });
    let fetcher = HttpFetcher::with_timeouts(&environment(&[]), Timeouts {
        connect: Duration::from_secs(5),
        inactivity: Duration::from_millis(300),
    });
    for path in ["/before", "/middle"] {
        let started = Instant::now();
        let stalled = failure(content(&fetcher, &server.url(path)));
        assert!(
            matches!(stalled.problem(), FetchProblem::Timeout(_)),
            "{path}: {stalled:?}"
        );
        assert_eq!(stalled.class(), ErrorClass::NoAnswer);
        assert!(started.elapsed() < Duration::from_secs(5), "{path}");
    }
}

/// A proxy named by `HTTP_PROXY` receives the request, and a host that
/// `NO_PROXY` lists bypasses it.
#[test]
fn proxies_come_from_the_environment() {
    let target = Server::http(|_: &Recorded| Reply::new(200, "direct"));
    let proxy = Server::http(|_: &Recorded| Reply::new(200, "proxied"));
    let proxy_url = proxy.url_on("127.0.0.1", "");
    let url = target.url("/file");
    let proxied = HttpFetcher::new(&environment(&[("HTTP_PROXY", &proxy_url)]));
    assert_eq!(content(&proxied, &url).unwrap(), b"proxied");
    let seen = proxy.requests();
    assert_eq!(
        seen[0].line,
        format!("CONNECT localhost:{} HTTP/1.1", target.port)
    );
    assert_eq!(seen[1].line, "GET /file HTTP/1.1");
    assert!(target.requests().is_empty());
    let bypassing = HttpFetcher::new(&environment(&[
        ("HTTP_PROXY", &proxy_url),
        ("NO_PROXY", "example.com,localhost"),
    ]));
    assert_eq!(content(&bypassing, &url).unwrap(), b"direct");
    assert_eq!(proxy.requests().len(), 2, "the proxy saw nothing more");
    assert_eq!(target.requests().len(), 1);
}

/// The lower-case proxy names are read too, and win over the upper-case ones: a
/// proxy that only `http_proxy` names receives the request; with `http_proxy` and
/// `HTTP_PROXY` naming two proxies, only the lower-case one does; a host that only
/// `no_proxy` lists bypasses the proxy; and with both `no_proxy` and `NO_PROXY`
/// set, only the lower-case list counts.
#[test]
fn lower_case_proxy_names_win() {
    let target = Server::http(|_: &Recorded| Reply::new(200, "direct"));
    let lower = Server::http(|_: &Recorded| Reply::new(200, "lower"));
    let upper = Server::http(|_: &Recorded| Reply::new(200, "upper"));
    let lower_url = lower.url_on("127.0.0.1", "");
    let upper_url = upper.url_on("127.0.0.1", "");
    let url = target.url("/file");
    let connect = format!("CONNECT localhost:{} HTTP/1.1", target.port);

    // (a) Only `http_proxy`, no upper-case proxy name.
    let only_lower = HttpFetcher::new(&environment(&[("http_proxy", &lower_url)]));
    assert_eq!(content(&only_lower, &url).unwrap(), b"lower");
    let seen = lower.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].line, connect);
    assert_eq!(seen[1].line, "GET /file HTTP/1.1");
    assert!(target.requests().is_empty());

    // (b) Both names, two proxies: the lower-case one receives the request.
    let both = HttpFetcher::new(&environment(&[
        ("http_proxy", &lower_url),
        ("HTTP_PROXY", &upper_url),
    ]));
    assert_eq!(content(&both, &url).unwrap(), b"lower");
    assert_eq!(lower.requests().len(), 4);
    assert!(
        upper.requests().is_empty(),
        "the upper-case proxy saw nothing"
    );
    assert!(target.requests().is_empty());

    // (c) `no_proxy` alone lists the target's host: the target answers.
    let bypassing = HttpFetcher::new(&environment(&[
        ("http_proxy", &lower_url),
        ("no_proxy", "example.com,localhost"),
    ]));
    assert_eq!(content(&bypassing, &url).unwrap(), b"direct");
    assert_eq!(lower.requests().len(), 4, "the proxy saw nothing more");
    assert_eq!(target.requests().len(), 1);

    // (d) `no_proxy` lists another host and `NO_PROXY` the target's: only the
    // lower-case list counts, so the request goes through the proxy.
    let listed_upper = HttpFetcher::new(&environment(&[
        ("http_proxy", &lower_url),
        ("no_proxy", "example.com"),
        ("NO_PROXY", "localhost"),
    ]));
    assert_eq!(content(&listed_upper, &url).unwrap(), b"lower");
    let seen = lower.requests();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[4].line, connect);
    assert_eq!(
        target.requests().len(),
        1,
        "the target saw nothing directly"
    );
    assert!(upper.requests().is_empty());
}

/// A body of several megabytes reaches the sink whole, in many writes, none
/// larger than the fetcher's buffer, so its memory does not grow with the body.
#[test]
fn large_bodies_stream_in_parts() {
    let size: usize = 5 * 1024 * 1024 + 17;
    let body: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let expected = body.clone();
    let server = Server::http(move |_: &Recorded| Reply::new(200, body.clone()));
    let mut sink = Recording::default();
    let at = Resolved {
        validator: Validator::none(),
        revision: None,
    };
    plain()
        .get(&source(&server.url("/large")), &at, &request(), &mut sink)
        .unwrap();
    assert!(sink.bytes == expected, "the body arrived whole");
    assert!(sink.writes.len() > 1, "{} writes", sink.writes.len());
    assert!(sink.writes.iter().all(|&write| write <= BUFFER_SIZE));
}

/// Setting the cancellation while a server stalls in the middle of the body ends
/// the transfer with "cancelled" in under 2 seconds.
#[test]
fn cancellation_ends_a_stalled_transfer() {
    let server = Server::http(|_: &Recorded| {
        Reply::new(200, "the first part").stalling(Stall::MidBody(1_000_000))
    });
    let cancellation = Cancellation::new();
    let cancelling = cancellation.clone();
    let started = Instant::now();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        cancelling.cancel();
    });
    let outcome = content_with(&plain(), &server.url("/stall"), &Request::new(cancellation));
    let elapsed = started.elapsed();
    trigger.join().unwrap();
    let stopped = failure(outcome);
    assert_eq!(stopped.problem(), &FetchProblem::Cancelled);
    assert_eq!(stopped.class(), ErrorClass::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}
