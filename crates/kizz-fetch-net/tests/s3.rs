// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The S3 fetcher against a loopback server that plays S3, reached through
//! `AWS_ENDPOINT_URL_S3` (or `AWS_ENDPOINT_URL`) in the fetcher's environment map:
//! anonymous and signed requests, the region and endpoint orders, objects and their
//! `ETags`, conditional checks, prefix listings across pages, directory markers, the
//! listing digest, the classes of refusals, the trailing-`/` hints, encoded keys,
//! secrecy of the keys, signed requests over `http` (to a loopback, private or
//! link-local address only, never through a proxy, and to the address that was
//! checked), redirects to another origin, path rules of tree entries, cancellation,
//! and that no profile file is read and no other host is contacted.
//!
//! The fake S3 checks every signed request itself, with its own Signature Version 4
//! code and the test's secret, and refuses a request whose signature does not match
//! with `SignatureDoesNotMatch`, echoing the string to sign and the signature as S3
//! does; so a test that succeeds with keys proves that what was sent is what was
//! signed. Most signed tests speak TLS, with the test authority trusted; those of the
//! `http` rule speak plain HTTP to `127.0.0.1`. Host names that the tests give
//! addresses for end in `.invalid`, which the C library never resolves. No test
//! reaches the network beyond `127.0.0.1`.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::string_slice,
    clippy::too_many_lines,
    clippy::unwrap_used,
    reason = "test code: the tests assert, compute, slice, start threads, lock and unwrap, and \
              a test runs a whole scenario"
)]

mod support;

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use hmac::{Hmac, KeyInit, Mac};
use kizz_fetch::{
    Cancellation, Entry, EntryKind, ErrorClass, FetchError, FetchProblem, Fetcher, Request,
    Resolution, Resolved, Revision, Scheme, Source, Validator, ValidatorKind,
};
use kizz_fetch_net::S3Fetcher;
use sha2::{Digest as _, Sha256};
use support::{Recorded, Reply, Server, Stall, closed_port, environment, request, trusting};

/// The access key of the tests that sign.
const ACCESS: &str = "access-key-0123456";

/// The secret key of the tests that sign.
const SECRET: &str = "s3cr3t/Key+Example0123456789";

/// The session token of the tests that set one.
const TOKEN: &str = "session/Token+0123456789";

/// The bucket that the fake serves.
const BUCKET: &str = "bucket";

/// The objects of the fake S3, and how it answers.
#[derive(Default)]
struct Store {
    /// The content and `ETag` of each key.
    objects: BTreeMap<String, (Vec<u8>, String)>,
    /// The most keys of a listing page.
    page: usize,
    /// An answer that replaces every answer, when set.
    forced: Option<Reply>,
}

impl Store {
    /// A store whose pages hold 2 keys, with `objects` of the given content, each
    /// with the `ETag` `"<key>-1"`.
    fn new(objects: &[(&str, &str)]) -> Self {
        let mut store = Self {
            page: 2,
            ..Self::default()
        };
        for (key, content) in objects {
            store.put(key, content, "1");
        }
        store
    }

    /// Put `content` at `key`, with the `ETag` `"<key>-<version>"`.
    fn put(
        &mut self,
        key: &str,
        content: &str,
        version: &str,
    ) {
        self.objects.insert(
            key.to_owned(),
            (content.as_bytes().to_vec(), format!("\"{key}-{version}\"")),
        );
    }
}

/// `text` with its `%XX` escapes decoded.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            decoded.push(u8::from_str_radix(&text[index + 1..index + 3], 16).unwrap());
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap()
}

/// `key` encoded as S3 encodes keys with `encoding-type=url`: a space is `+`, and
/// every byte but a letter, digit, `-`, `.`, `_`, `~` and `/` is `%XX`.
fn form_encode(key: &str) -> String {
    let mut encoded = String::new();
    for byte in key.bytes() {
        if byte == b' ' {
            encoded.push('+');
        } else if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").unwrap();
        }
    }
    encoded
}

/// The XML of an S3 error with `code`.
fn error_reply(
    status: u16,
    code: &str,
) -> Reply {
    Reply::new(
        status,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>it \
             failed</Message><RequestId>1</RequestId></Error>"
        ),
    )
    .header("Content-Type", "application/xml")
}

/// The answer of the fake S3 to `recorded`, from `store`.
fn answer(
    store: &Store,
    recorded: &Recorded,
) -> Reply {
    if let Some(forced) = &store.forced {
        return forced.clone();
    }
    let target = recorded.target();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(rest) = path.strip_prefix('/') else {
        return error_reply(400, "InvalidRequest");
    };
    let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket != BUCKET {
        return error_reply(404, "NoSuchBucket");
    }
    let parameters: BTreeMap<String, String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect();
    if parameters.get("list-type").map(String::as_str) == Some("2") {
        return listing(store, &parameters);
    }
    match store.objects.get(&decode(key)) {
        Some((content, etag)) => {
            if recorded.header("if-none-match") == Some(etag.as_str()) {
                Reply::new(304, "").header("ETag", etag)
            } else {
                Reply::new(200, content.clone()).header("ETag", etag)
            }
        },
        None => error_reply(404, "NoSuchKey"),
    }
}

/// The `ListObjectsV2` answer of `store` for `parameters`.
fn listing(
    store: &Store,
    parameters: &BTreeMap<String, String>,
) -> Reply {
    let prefix = parameters.get("prefix").cloned().unwrap_or_default();
    let start: usize = parameters.get("continuation-token").map_or(0, |token| {
        token.strip_prefix("tok-").unwrap().parse().unwrap()
    });
    let most: usize = parameters
        .get("max-keys")
        .map_or(store.page, |most| most.parse().unwrap());
    let keys: Vec<(&String, &(Vec<u8>, String))> = store
        .objects
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .collect();
    let end = (start + most).min(keys.len());
    let mut body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult \
         xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{BUCKET}</Name><Prefix>{}</Prefix>\
         <KeyCount>{}</KeyCount><MaxKeys>{most}</MaxKeys><EncodingType>url</EncodingType>",
        form_encode(&prefix),
        end - start
    );
    for (key, (content, etag)) in &keys[start..end] {
        write!(
            body,
            "<Contents><Key>{}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified>\
             <ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
            form_encode(key),
            etag.replace('"', "&quot;"),
            content.len()
        )
        .unwrap();
    }
    if end < keys.len() {
        write!(
            body,
            "<IsTruncated>true</IsTruncated><NextContinuationToken>tok-{end}</NextContinuationToken>"
        )
        .unwrap();
    } else {
        body.push_str("<IsTruncated>false</IsTruncated>");
    }
    body.push_str("</ListBucketResult>");
    Reply::new(200, body).header("Content-Type", "application/xml")
}

/// The HMAC-SHA256 of `data` with `key`.
fn hmac(
    key: &[u8],
    data: &[u8],
) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).unwrap();
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// `bytes` in lower-case hexadecimal.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

/// The refusal of a signed request whose signature, checked with [`SECRET`], does
/// not match what was received, echoing the string to sign and the signature as
/// S3 does; `None` for an anonymous request and a request that matches.
fn check_signature(recorded: &Recorded) -> Option<Reply> {
    let authorization = recorded.header("authorization")?;
    let fields = authorization
        .strip_prefix("AWS4-HMAC-SHA256 ")
        .unwrap_or_default();
    let field = |name: &str| {
        fields
            .split(", ")
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_default()
            .to_owned()
    };
    let credential = field("Credential=");
    let names = field("SignedHeaders=");
    let provided = field("Signature=");
    let scope = credential
        .split_once('/')
        .map_or("", |(_access, scope)| scope);
    let scope_fields: Vec<&str> = scope.split('/').collect();
    let (date, region) = (scope_fields[0], scope_fields[1]);
    let target = recorded.target();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut canonical_headers = String::new();
    for name in names.split(';') {
        writeln!(
            canonical_headers,
            "{name}:{}",
            recorded.header(name).unwrap_or_default()
        )
        .unwrap();
    }
    let method = recorded.line.split(' ').next().unwrap_or_default();
    let payload = recorded.header("x-amz-content-sha256").unwrap_or_default();
    let canonical = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{names}\n{payload}");
    let stamp = recorded.header("x-amz-date").unwrap_or_default();
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let key = [region, "s3", "aws4_request"].iter().fold(
        hmac(format!("AWS4{SECRET}").as_bytes(), date.as_bytes()),
        |key, part| hmac(&key, part.as_bytes()),
    );
    let expected = hex(&hmac(&key, to_sign.as_bytes()));
    if credential.starts_with(&format!("{ACCESS}/")) && expected == provided {
        return None;
    }
    Some(
        Reply::new(
            403,
            format!(
                "<Error><Code>SignatureDoesNotMatch</Code><Message>The request signature we \
                 calculated does not match the signature you provided.</Message><AWSAccessKeyId>{ACCESS}\
                 </AWSAccessKeyId><StringToSign>{to_sign}</StringToSign><SignatureProvided>{provided}\
                 </SignatureProvided><CanonicalRequest>{canonical}</CanonicalRequest></Error>"
            ),
        )
        .header("Content-Type", "application/xml"),
    )
}

/// A fake S3 that serves `store`, over TLS when `tls` is set.
fn s3(
    store: &Arc<Mutex<Store>>,
    tls: bool,
) -> Server {
    let shared = Arc::clone(store);
    let handler = move |recorded: &Recorded| {
        check_signature(recorded).unwrap_or_else(|| answer(&shared.lock().unwrap(), recorded))
    };
    if tls {
        Server::https(handler)
    } else {
        Server::http(handler)
    }
}

/// A fetcher of the endpoint `server`, named by `AWS_ENDPOINT_URL_S3`, with the
/// further `pairs` in its environment, which trusts the test authority.
fn fetcher(
    server: &Server,
    pairs: &[(&str, &str)],
) -> S3Fetcher {
    let endpoint = server.url("");
    let mut all = vec![("AWS_ENDPOINT_URL_S3", endpoint.as_str())];
    all.extend_from_slice(pairs);
    S3Fetcher::new(&trusting(&all))
}

/// The keys of the tests that sign, with the session token.
const KEYS: [(&str, &str); 3] = [
    ("AWS_ACCESS_KEY_ID", ACCESS),
    ("AWS_SECRET_ACCESS_KEY", SECRET),
    ("AWS_SESSION_TOKEN", TOKEN),
];

/// What every refusal of a signed request over `http` says about the rule.
const RULE: &str = "signed S3 requests over `http` only to a loopback, private or link-local \
                    address";

/// The source of `url`.
fn source(url: &str) -> Source {
    Source::parse(url).unwrap()
}

/// The answer of a check of `url` against `previous`.
fn resolve(
    fetcher: &S3Fetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Result<Resolution, FetchError> {
    fetcher.resolve(&source(url), previous, &request())
}

/// The validator and revision of a check of `url` that must answer "changed".
fn changed(
    fetcher: &S3Fetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Resolved {
    match resolve(fetcher, url, previous).unwrap() {
        Resolution::Changed(resolved) => resolved,
        Resolution::Unchanged(newer) => panic!("{url} answered unchanged: {newer:?}"),
    }
}

/// The content of the file `url` at `at`, with `request`.
fn content_with(
    fetcher: &S3Fetcher,
    url: &str,
    at: &Resolved,
    request: &Request,
) -> Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    let info = fetcher.get(&source(url), at, request, &mut bytes)?;
    assert!(!info.executable, "an S3 object is never executable");
    Ok(bytes)
}

/// The content of the file `url` at `at`.
fn content(
    fetcher: &S3Fetcher,
    url: &str,
    at: &Resolved,
) -> Result<Vec<u8>, FetchError> {
    content_with(fetcher, url, at, &request())
}

/// The entries of the tree `url` at `at`.
fn list(
    fetcher: &S3Fetcher,
    url: &str,
    at: &Resolved,
) -> Result<Vec<Entry>, FetchError> {
    fetcher.list(&source(url), at, &request())
}

/// The request targets that `server` received, in order.
fn targets(server: &Server) -> Vec<String> {
    server
        .requests()
        .iter()
        .map(|recorded| recorded.target().to_owned())
        .collect()
}

/// Anonymous requests carry no `Authorization` header and no `x-amz-` header.
#[test]
fn anonymous_requests_carry_no_signature() {
    let store = Arc::new(Mutex::new(Store::new(&[("dir/file.txt", "hello")])));
    let server = s3(&store, false);
    let fetcher = fetcher(&server, &[]);
    let url = "s3://bucket/dir/file.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"hello".to_vec()
    );
    let tree = changed(&fetcher, "s3://bucket/dir/", None);
    assert_eq!(list(&fetcher, "s3://bucket/dir/", &tree).unwrap().len(), 1);
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    for recorded in requests {
        assert_eq!(recorded.header("authorization"), None, "{recorded:?}");
        assert!(
            recorded
                .headers
                .iter()
                .all(|(name, _)| !name.starts_with("x-amz-")),
            "{recorded:?}"
        );
    }
}

/// With keys, every request is signed with Signature Version 4 for the region,
/// over the host, the payload hash, the date and the session token, which is sent
/// as `x-amz-security-token`; the fake checks each signature itself.
#[test]
fn signed_requests_carry_a_valid_signature() {
    let store = Arc::new(Mutex::new(Store::new(&[
        ("dir/file.txt", "hello"),
        ("dir/b.txt", "b"),
        ("dir/c.txt", "c"),
    ])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &KEYS);
    let url = "s3://bucket/dir/file.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"hello".to_vec()
    );
    let tree = changed(&fetcher, "s3://bucket/dir/", None);
    assert_eq!(list(&fetcher, "s3://bucket/dir/", &tree).unwrap().len(), 3);
    let requests = server.requests();
    assert!(requests.len() >= 6, "{requests:?}");
    let host = format!("localhost:{}", server.port);
    for recorded in requests {
        let authorization = recorded.header("authorization").unwrap();
        assert!(
            authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS}/")),
            "{authorization}"
        );
        assert!(
            authorization.contains("/us-east-1/s3/aws4_request, "),
            "{authorization}"
        );
        assert!(
            authorization.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token, \
                 Signature="
            ),
            "{authorization}"
        );
        assert_eq!(recorded.header("x-amz-security-token"), Some(TOKEN));
        assert_eq!(recorded.header("host"), Some(host.as_str()));
        assert_eq!(
            recorded.header("x-amz-content-sha256"),
            // cspell:disable-next-line
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    // Without a session token, none is sent or signed.
    let server = s3(&store, true);
    let fetcher = self::fetcher(&server, &KEYS[..2]);
    changed(&fetcher, url, None);
    let recorded = &server.requests()[0];
    assert_eq!(recorded.header("x-amz-security-token"), None);
    assert!(
        recorded
            .header("authorization")
            .unwrap()
            .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date, ")
    );
}

/// An access key without its secret is a usage error that names the missing
/// variable, made before any request.
#[test]
fn an_access_key_without_its_secret_is_refused() {
    let store = Arc::new(Mutex::new(Store::new(&[("file.txt", "hello")])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &[("AWS_ACCESS_KEY_ID", ACCESS)]);
    let error = resolve(&fetcher, "s3://bucket/file.txt", None).unwrap_err();
    assert!(matches!(error.problem(), FetchProblem::Usage(_)), "{error}");
    assert!(
        error.to_string().contains("`AWS_SECRET_ACCESS_KEY`"),
        "{error}"
    );
    assert!(server.requests().is_empty());
}

/// The region is `AWS_REGION`, then `AWS_DEFAULT_REGION`, else `us-east-1`: the
/// scope of the signature names it.
#[test]
fn the_region_follows_its_order() {
    let store = Arc::new(Mutex::new(Store::new(&[("file.txt", "hello")])));
    for (pairs, region) in [
        (&[][..], "us-east-1"),
        (&[("AWS_DEFAULT_REGION", "eu-west-1")][..], "eu-west-1"),
        (
            &[
                ("AWS_REGION", "ap-south-1"),
                ("AWS_DEFAULT_REGION", "eu-west-1"),
            ][..],
            "ap-south-1",
        ),
    ] {
        let server = s3(&store, true);
        let mut all = KEYS.to_vec();
        all.extend_from_slice(pairs);
        let fetcher = fetcher(&server, &all);
        changed(&fetcher, "s3://bucket/file.txt", None);
        let recorded = &server.requests()[0];
        let authorization = recorded.header("authorization").unwrap();
        assert!(
            authorization.contains(&format!("/{region}/s3/aws4_request, ")),
            "{pairs:?}: {authorization}"
        );
    }
}

/// The endpoint is `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`: the requests
/// reach the endpoint that wins, and the other none.
#[test]
fn the_endpoint_follows_its_order() {
    let store = Arc::new(Mutex::new(Store::new(&[("file.txt", "hello")])));
    let first = s3(&store, false);
    let second = s3(&store, false);
    let both = S3Fetcher::new(&environment(&[
        ("AWS_ENDPOINT_URL_S3", &first.url("")),
        ("AWS_ENDPOINT_URL", &second.url("")),
    ]));
    changed(&both, "s3://bucket/file.txt", None);
    assert_eq!(targets(&first), ["/bucket/file.txt"]);
    assert!(second.requests().is_empty());
    let general = S3Fetcher::new(&environment(&[("AWS_ENDPOINT_URL", &second.url("/"))]));
    changed(&general, "s3://bucket/file.txt", None);
    assert_eq!(targets(&second), ["/bucket/file.txt"]);
    assert_eq!(first.requests().len(), 1);
}

/// An object resolves with its `ETag` as validator and revision, is "unchanged" on
/// a matching conditional request, streams to the sink, and is "changed" when its
/// `ETag` changes.
#[test]
fn an_object_resolves_with_its_etag_and_streams() {
    let store = Arc::new(Mutex::new(Store::new(&[("dir/file.txt", "first")])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &KEYS);
    let url = "s3://bucket/dir/file.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        resolved.validator.get(ValidatorKind::S3ETag),
        Some("\"dir/file.txt-1\"")
    );
    assert_eq!(
        resolved.revision.as_ref().map(Revision::as_str),
        Some("\"dir/file.txt-1\"")
    );
    assert_eq!(
        resolve(&fetcher, url, Some(&resolved.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    assert_eq!(
        server.requests()[1].header("if-none-match"),
        Some("\"dir/file.txt-1\"")
    );
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"first".to_vec()
    );
    store.lock().unwrap().put("dir/file.txt", "second", "2");
    let newer = changed(&fetcher, url, Some(&resolved.validator));
    assert_eq!(
        newer.validator.get(ValidatorKind::S3ETag),
        Some("\"dir/file.txt-2\"")
    );
    assert_eq!(content(&fetcher, url, &newer).unwrap(), b"second".to_vec());
}

/// A prefix lists every object across pages, with paths relative to the prefix,
/// sizes from the listing, no executable bit and directory markers skipped; the
/// listing sends only `ListObjectsV2` requests, never one for an object; and the
/// listing digest is equal for an equal listing and changes when an `ETag`, a size
/// or a key changes.
#[test]
fn a_prefix_lists_every_object_across_pages() {
    let store = Arc::new(Mutex::new(Store::new(&[
        ("docs/", ""),
        ("docs/a.md", "a"),
        ("docs/guide/", ""),
        ("docs/guide/b.md", "bb"),
        ("docs/guide/c d.svg", "ccc"),
        ("docs/z.txt", "four"),
        ("docs-other/outside.md", "no"),
        ("other/file.md", "no"),
    ])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &KEYS);
    let url = "s3://bucket/docs/";
    let resolved = changed(&fetcher, url, None);
    let entries = list(&fetcher, url, &resolved).unwrap();
    let shown: Vec<(&str, &str, Option<u64>)> = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.id.as_str(), entry.size))
        .collect();
    assert_eq!(shown, [
        ("a.md", "\"docs/a.md-1\"", Some(1)),
        ("guide/b.md", "\"docs/guide/b.md-1\"", Some(2)),
        ("guide/c d.svg", "\"docs/guide/c d.svg-1\"", Some(3)),
        ("z.txt", "\"docs/z.txt-1\"", Some(4)),
    ]);
    for entry in &entries {
        assert!(!entry.executable);
        assert_eq!(entry.kind, EntryKind::File);
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 6, "three pages for each listing");
    for recorded in &requests {
        let target = recorded.target();
        assert!(
            target.starts_with("/bucket?") && target.contains("list-type=2"),
            "{target}"
        );
    }
    assert!(
        requests
            .iter()
            .any(|recorded| recorded.target().contains("continuation-token=tok-4"))
    );
    assert_eq!(
        resolved.validator.get(ValidatorKind::Listing),
        resolved.revision.as_ref().map(Revision::as_str)
    );

    // An equal listing is "unchanged".
    assert_eq!(
        resolve(&fetcher, url, Some(&resolved.validator)).unwrap(),
        Resolution::Unchanged(None)
    );

    // A changed ETag, size or key changes the digest.
    let mut previous = resolved;
    let changes: [fn(&mut Store); 3] = [
        |store: &mut Store| store.put("docs/a.md", "a", "2"),
        |store: &mut Store| store.put("docs/a.md", "a longer", "2"),
        |store: &mut Store| {
            store.objects.remove("docs/z.txt");
            store.put("docs/y.txt", "four", "1");
        },
    ];
    for change in changes {
        change(&mut store.lock().unwrap());
        let next = changed(&fetcher, url, Some(&previous.validator));
        assert_ne!(next.validator, previous.validator);
        previous = next;
    }

    // An entry's content is fetched by its key.
    let entry = list(&fetcher, url, &previous)
        .unwrap()
        .into_iter()
        .find(|entry| entry.path == "guide/c d.svg")
        .unwrap();
    let mut bytes = Vec::new();
    fetcher
        .get_entry(&source(url), &previous, &entry, &request(), &mut bytes)
        .unwrap();
    assert_eq!(bytes, b"ccc".to_vec());
    assert_eq!(
        server.requests().last().unwrap().target(),
        "/bucket/docs/guide/c%20d.svg"
    );
}

/// The whole bucket is the tree `s3://bucket/`, and an empty bucket is an empty
/// tree.
#[test]
fn the_whole_bucket_is_a_tree() {
    let store = Arc::new(Mutex::new(Store::new(&[("a", "1"), ("b/c", "2")])));
    let server = s3(&store, false);
    let fetcher = fetcher(&server, &[]);
    let resolved = changed(&fetcher, "s3://bucket/", None);
    let paths: Vec<String> = list(&fetcher, "s3://bucket/", &resolved)
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(paths, ["a", "b/c"]);
    store.lock().unwrap().objects.clear();
    let empty = changed(&fetcher, "s3://bucket/", Some(&resolved.validator));
    assert_eq!(
        list(&fetcher, "s3://bucket/", &empty).unwrap(),
        Vec::<Entry>::new()
    );
}

/// 404 (`NoSuchKey`, `NoSuchBucket`) and 403 (`AccessDenied`) are "definite"; 500,
/// 503 (`SlowDown`) and a connection that fails are "no answer".
#[test]
fn refusals_have_their_classes() {
    let store = Arc::new(Mutex::new(Store::new(&[("file.txt", "hello")])));
    let server = s3(&store, false);
    let fetcher = fetcher(&server, &[]);

    let missing = resolve(&fetcher, "s3://bucket/missing.txt", None).unwrap_err();
    assert_eq!(missing.problem(), &FetchProblem::NotFound);
    assert_eq!(missing.class(), ErrorClass::Definite);

    let bucket = resolve(&fetcher, "s3://elsewhere/file.txt", None).unwrap_err();
    assert_eq!(bucket.problem(), &FetchProblem::NotFound);
    assert_eq!(bucket.class(), ErrorClass::Definite);
    assert!(
        bucket
            .to_string()
            .contains("the bucket `elsewhere` does not exist"),
        "{bucket}"
    );
    let tree = resolve(&fetcher, "s3://elsewhere/dir/", None).unwrap_err();
    assert_eq!(tree.problem(), &FetchProblem::NotFound);

    for (reply, problem, class) in [
        (
            error_reply(403, "AccessDenied"),
            FetchProblem::AccessDenied,
            ErrorClass::Definite,
        ),
        (
            error_reply(500, "InternalError"),
            FetchProblem::ServerError(500),
            ErrorClass::NoAnswer,
        ),
        (
            error_reply(503, "SlowDown"),
            FetchProblem::ServerError(503),
            ErrorClass::NoAnswer,
        ),
    ] {
        store.lock().unwrap().forced = Some(reply);
        for url in ["s3://bucket/file.txt", "s3://bucket/dir/"] {
            let error = resolve(&fetcher, url, None).unwrap_err();
            assert_eq!(error.problem(), &problem, "{url}: {error}");
            assert_eq!(error.class(), class, "{url}: {error}");
        }
    }
    let denied = {
        store.lock().unwrap().forced = Some(error_reply(403, "AccessDenied"));
        resolve(&fetcher, "s3://bucket/file.txt", None).unwrap_err()
    };
    let text = denied.to_string();
    assert!(text.contains("`AccessDenied`"), "{text}");
    assert!(text.contains("`AWS_ACCESS_KEY_ID`"), "{text}");
    let slow = {
        store.lock().unwrap().forced = Some(error_reply(503, "SlowDown"));
        resolve(&fetcher, "s3://bucket/file.txt", None).unwrap_err()
    };
    assert!(slow.to_string().contains("`SlowDown`"), "{slow}");

    let unreachable = S3Fetcher::new(&environment(&[(
        "AWS_ENDPOINT_URL_S3",
        &format!("http://127.0.0.1:{}", closed_port()),
    )]));
    let error = resolve(&unreachable, "s3://bucket/file.txt", None).unwrap_err();
    assert!(
        matches!(error.problem(), FetchProblem::Connection(_)),
        "{error}"
    );
    assert_eq!(error.class(), ErrorClass::NoAnswer);
}

/// An object asked for as a tree gives the hint to remove the trailing `/`, a key
/// that exists only as a prefix the hint to add it, and both are found with
/// listings, never by reading an object; a prefix with nothing under it is "not
/// found".
#[test]
fn a_wrong_trailing_slash_has_its_hint() {
    let store = Arc::new(Mutex::new(Store::new(&[
        ("file.txt", "hello"),
        ("dir/a.txt", "a"),
    ])));
    let server = s3(&store, false);
    let fetcher = fetcher(&server, &[]);

    let as_tree = resolve(&fetcher, "s3://bucket/file.txt/", None).unwrap_err();
    assert_eq!(as_tree.problem(), &FetchProblem::FileNotTree);
    assert_eq!(as_tree.class(), ErrorClass::Definite);
    assert!(as_tree.to_string().contains("remove the trailing `/`"));
    for recorded in server.requests() {
        assert!(
            recorded.target().starts_with("/bucket?"),
            "{}",
            recorded.target()
        );
    }

    let as_file = resolve(&fetcher, "s3://bucket/dir", None).unwrap_err();
    assert_eq!(as_file.problem(), &FetchProblem::TreeNotFile);
    assert_eq!(as_file.class(), ErrorClass::Definite);
    assert!(as_file.to_string().contains("add a trailing `/`"));

    let nothing = resolve(&fetcher, "s3://bucket/nothing/", None).unwrap_err();
    assert_eq!(nothing.problem(), &FetchProblem::NotFound);
    let missing = resolve(&fetcher, "s3://bucket/nothing", None).unwrap_err();
    assert_eq!(missing.problem(), &FetchProblem::NotFound);
}

/// A `?` in an `s3` URL is refused with the percent-encoding hint, and a key with
/// percent-encoded characters reaches S3 encoded as the signature names it.
#[test]
fn keys_are_encoded_and_queries_refused() {
    let refused = Source::parse("s3://bucket/a?b").unwrap_err().to_string();
    assert!(refused.contains("%3F"), "{refused}");

    let store = Arc::new(Mutex::new(Store::new(&[("a b/c?d+e#f%g.txt", "special")])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &KEYS);
    let url = "s3://bucket/a%20b/c%3Fd%2Be%23f%25g.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"special".to_vec()
    );
    assert_eq!(targets(&server), [
        "/bucket/a%20b/c%3Fd%2Be%23f%25g.txt",
        "/bucket/a%20b/c%3Fd%2Be%23f%25g.txt"
    ]);

    let tree = "s3://bucket/a%20b/";
    let at = changed(&fetcher, tree, None);
    let entries = list(&fetcher, tree, &at).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "c?d+e#f%g.txt");
    assert!(
        server
            .requests()
            .iter()
            .any(|recorded| recorded.target().contains("prefix=a%20b%2F"))
    );
}

/// No key, session token or signature appears in an error, a validator, a revision
/// or the fetcher's `Debug` form, even when S3 echoes the signature in its answer.
#[test]
fn no_secret_ever_appears() {
    let store = Arc::new(Mutex::new(Store::new(&[
        ("file.txt", "hello"),
        ("dir/a.txt", "a"),
    ])));
    let server = s3(&store, true);
    let fetcher = fetcher(&server, &KEYS);
    let mut shown = vec![format!("{fetcher:?}")];
    for url in ["s3://bucket/file.txt", "s3://bucket/dir/"] {
        let resolved = changed(&fetcher, url, None);
        shown.push(format!("{resolved:?}"));
    }
    for url in [
        "s3://bucket/missing",
        "s3://elsewhere/file.txt",
        "s3://bucket/file.txt/",
    ] {
        shown.push(resolve(&fetcher, url, None).unwrap_err().to_string());
    }
    let wrong = self::fetcher(&server, &[
        ("AWS_ACCESS_KEY_ID", ACCESS),
        ("AWS_SECRET_ACCESS_KEY", "not-the-secret"),
        ("AWS_SESSION_TOKEN", TOKEN),
    ]);
    let refused = resolve(&wrong, "s3://bucket/file.txt", None).unwrap_err();
    assert_eq!(refused.problem(), &FetchProblem::AccessDenied);
    assert!(refused.to_string().contains("`SignatureDoesNotMatch`"));
    shown.push(refused.to_string());
    shown.push(format!("{refused:?}"));
    for reply in [error_reply(500, "InternalError"), error_reply(400, "Bad")] {
        store.lock().unwrap().forced = Some(reply);
        let error = resolve(&fetcher, "s3://bucket/file.txt", None).unwrap_err();
        shown.push(error.to_string());
        shown.push(format!("{error:?}"));
    }
    let signatures: Vec<String> = server
        .requests()
        .iter()
        .filter_map(|recorded| recorded.header("authorization"))
        .map(|authorization| {
            authorization
                .rsplit_once("Signature=")
                .unwrap()
                .1
                .to_owned()
        })
        .collect();
    assert_ne!(signatures, Vec::<String>::new());
    for text in &shown {
        assert!(!text.contains(SECRET), "{text}");
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains("not-the-secret"), "{text}");
        assert!(!text.contains(ACCESS), "{text}");
        for signature in &signatures {
            assert!(!text.contains(signature.as_str()), "{text}");
        }
    }
}

/// Every operation that reaches S3 (file check, get, tree check, list) on
/// `s3://bucket/file.txt` and `s3://bucket/dir/`, each with its outcome; `get` and
/// `list` run at an empty revision, so they run even when the checks fail.
fn every_operation(fetcher: &S3Fetcher) -> Vec<Result<(), FetchError>> {
    let at = Resolved {
        validator: Validator::none(),
        revision: None,
    };
    vec![
        resolve(fetcher, "s3://bucket/file.txt", None).map(drop),
        content(fetcher, "s3://bucket/file.txt", &at).map(drop),
        resolve(fetcher, "s3://bucket/dir/", None).map(drop),
        list(fetcher, "s3://bucket/dir/", &at).map(drop),
    ]
}

/// The objects of the tests of `http` endpoints: a file and a tree.
fn http_store() -> Arc<Mutex<Store>> {
    Arc::new(Mutex::new(Store::new(&[
        ("file.txt", "hello"),
        ("dir/a.txt", "a"),
    ])))
}

/// Every request that `server` received is signed (and the fake verified each
/// signature, or it would have refused it), and there are `count` of them.
fn all_signed(
    server: &Server,
    count: usize,
) {
    let requests = server.requests();
    assert_eq!(requests.len(), count, "{requests:?}");
    for recorded in requests {
        assert!(
            recorded
                .header("authorization")
                .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 ")),
            "{recorded:?}"
        );
        assert_eq!(recorded.header("x-amz-security-token"), Some(TOKEN));
    }
}

/// A lookup for `public.invalid` and `carrier.invalid`: the loopback address, then a
/// globally routed one or a carrier-grade NAT one, so the host is not all in the
/// local network address space, and an anonymous connection still lands on the
/// loopback server first and reaches no real host.
fn loopback_and_refused(name: &str) -> io::Result<Vec<IpAddr>> {
    let refused = match name {
        "public.invalid" => Ipv4Addr::new(203, 0, 113, 7),
        "carrier.invalid" => Ipv4Addr::new(100, 64, 0, 1),
        _ => {
            return Err(io::Error::other(
                "only public.invalid and carrier.invalid are known",
            ));
        },
    };
    Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V4(refused)])
}

/// With keys set and an `http` endpoint outside the local network address space (a
/// host name with a globally routed address, and separately one with a
/// carrier-grade NAT address), through `AWS_ENDPOINT_URL_S3` and separately
/// `AWS_ENDPOINT_URL`, every operation is a usage error that names that variable,
/// `AWS_ACCESS_KEY_ID`, the host and the refused address and states the rule,
/// holds no key, token or signature, and is made before any connection; with no
/// keys, the same endpoint is used anonymously.
#[test]
fn keys_are_never_sent_to_an_http_endpoint() {
    let store = http_store();
    for variable in ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"] {
        for (host, refused) in [
            ("public.invalid", "203.0.113.7"),
            ("carrier.invalid", "100.64.0.1"),
        ] {
            let server = s3(&store, false);
            let endpoint = server.url_on(host, "");
            let mut pairs = KEYS.to_vec();
            pairs.push((variable, endpoint.as_str()));
            let fetcher = S3Fetcher::with_lookup(&environment(&pairs), loopback_and_refused);
            for outcome in every_operation(&fetcher) {
                let error = outcome.unwrap_err();
                assert!(matches!(error.problem(), FetchProblem::Usage(_)), "{error}");
                let text = error.to_string();
                for part in [
                    format!("`{variable}`"),
                    "`AWS_ACCESS_KEY_ID`".to_owned(),
                    format!("`{host}` resolves to `{refused}`"),
                    RULE.to_owned(),
                ] {
                    assert!(text.contains(&part), "{part}: {text}");
                }
                for secret in [ACCESS, SECRET, TOKEN] {
                    assert!(!text.contains(secret), "{text}");
                    assert!(!format!("{error:?}").contains(secret), "{error:?}");
                }
            }
            assert!(server.requests().is_empty(), "{:?}", server.requests());

            let anonymous = S3Fetcher::with_lookup(
                &environment(&[(variable, endpoint.as_str())]),
                loopback_and_refused,
            );
            for outcome in every_operation(&anonymous) {
                outcome.unwrap();
            }
            let requests = server.requests();
            assert_eq!(requests.len(), 4, "{requests:?}");
            for recorded in requests {
                assert_eq!(recorded.header("authorization"), None, "{recorded:?}");
            }
        }
    }
}

/// An IP literal outside the local network address space, in carrier-grade NAT
/// and one that stands for a globally routed address (a documentation address, so
/// that nothing real could be reached), is refused before any request, without a
/// lookup and without a connection, with the rule stated.
#[test]
fn keys_are_never_sent_to_a_refused_ip_literal() {
    for address in ["100.64.0.1", "203.0.113.7"] {
        let endpoint = format!("http://{address}:9");
        let mut pairs = KEYS.to_vec();
        pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
        let fetcher = S3Fetcher::with_lookup(&environment(&pairs), loopback_and_refused);
        for outcome in every_operation(&fetcher) {
            let error = outcome.unwrap_err();
            assert!(matches!(error.problem(), FetchProblem::Usage(_)), "{error}");
            let text = error.to_string();
            for part in [
                "`AWS_ENDPOINT_URL_S3`".to_owned(),
                "`AWS_ACCESS_KEY_ID`".to_owned(),
                format!("`{address}` is not a loopback, private or link-local address"),
                RULE.to_owned(),
            ] {
                assert!(text.contains(&part), "{part}: {text}");
            }
            for secret in [ACCESS, SECRET, TOKEN] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }
}

/// With keys and an `http` endpoint written as `http://127.0.0.1:<port>`, and
/// separately as `http://localhost:<port>`, file check, get, tree check and list
/// arrive signed, and the fake verifies every signature.
#[test]
fn signed_requests_go_over_http_to_a_loopback_address() {
    let store = http_store();
    for host in ["127.0.0.1", "localhost"] {
        let server = s3(&store, false);
        let endpoint = server.url_on(host, "");
        let mut pairs = KEYS.to_vec();
        pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
        let fetcher = S3Fetcher::new(&environment(&pairs));
        for outcome in every_operation(&fetcher) {
            outcome.unwrap();
        }
        all_signed(&server, 4);
        let expected = format!("{host}:{}", server.port);
        for recorded in server.requests() {
            assert_eq!(recorded.header("host"), Some(expected.as_str()));
        }
    }
}

/// How many times [`checked_loopback`] was asked.
static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// A lookup that knows only `checked.invalid`, at the loopback address, and
/// counts the times it is asked. The C library never resolves a `.invalid` name.
#[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
fn checked_loopback(name: &str) -> io::Result<Vec<IpAddr>> {
    assert_eq!(name, "checked.invalid");
    LOOKUPS.fetch_add(1, Ordering::SeqCst);
    Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

/// A signed request to an `http` host name is sent to the address that its check
/// found: the name is looked up once per request, for the check, and not again
/// for the connection, which reaches the loopback server although no other
/// lookup could resolve the name.
#[test]
fn the_connection_goes_to_the_checked_address() {
    let store = http_store();
    let server = s3(&store, false);
    let endpoint = server.url_on("checked.invalid", "");
    let mut pairs = KEYS.to_vec();
    pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
    let fetcher = S3Fetcher::with_lookup(&environment(&pairs), checked_loopback);
    for outcome in every_operation(&fetcher) {
        outcome.unwrap();
    }
    all_signed(&server, 4);
    assert_eq!(LOOKUPS.load(Ordering::SeqCst), 4);
}

/// How many times [`loopback_and_link_local`] was asked.
static LINKED_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// A lookup that knows only `linked.invalid`: the loopback address first, then an
/// IPv4 and an IPv6 link-local address, so that the check accepts every one and
/// the connection lands on the loopback server; it counts the times it is asked.
#[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
fn loopback_and_link_local(name: &str) -> io::Result<Vec<IpAddr>> {
    assert_eq!(name, "linked.invalid");
    LINKED_LOOKUPS.fetch_add(1, Ordering::SeqCst);
    Ok(vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)),
        IpAddr::V6(Ipv6Addr::new(0xFE80, 0, 0, 0, 0, 0, 0, 1)),
    ])
}

/// A host name whose addresses are all in the local network address space,
/// link-local ones among them, gets signed requests over `http`: file check, get,
/// tree check and list arrive signed at the loopback server, through the checked
/// addresses, with one lookup per request.
#[test]
fn signed_requests_go_over_http_to_a_name_with_link_local_addresses() {
    let store = http_store();
    let server = s3(&store, false);
    let endpoint = server.url_on("linked.invalid", "");
    let mut pairs = KEYS.to_vec();
    pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
    let fetcher = S3Fetcher::with_lookup(&environment(&pairs), loopback_and_link_local);
    for outcome in every_operation(&fetcher) {
        outcome.unwrap();
    }
    all_signed(&server, 4);
    assert_eq!(LINKED_LOOKUPS.load(Ordering::SeqCst), 4);
}

/// With keys and an `http` endpoint on `127.0.0.1`, a proxy in `http_proxy`, and
/// separately in `all_proxy`, makes every operation the usage error that names
/// `no_proxy`, and neither the proxy nor the server receives anything; with the
/// host in `no_proxy` the signed requests reach the server and the proxy receives
/// nothing. A signed request to an `https` endpoint is not affected: beside the
/// same `http_proxy` it is signed and sent, and through an `https_proxy` it goes
/// to that proxy.
#[test]
fn a_proxy_never_carries_a_signed_http_request() {
    let store = http_store();
    let proxy = Server::http(|_: &Recorded| Reply::new(502, "a proxy was used"));
    let proxy_url = proxy.url("");
    let server = s3(&store, false);
    let endpoint = server.url_on("127.0.0.1", "");
    for name in ["http_proxy", "all_proxy"] {
        let mut pairs = KEYS.to_vec();
        pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
        pairs.push((name, proxy_url.as_str()));
        let fetcher = S3Fetcher::new(&environment(&pairs));
        for outcome in every_operation(&fetcher) {
            let error = outcome.unwrap_err();
            assert!(matches!(error.problem(), FetchProblem::Usage(_)), "{error}");
            let text = error.to_string();
            for part in [
                format!("`{name}`"),
                "`no_proxy`".to_owned(),
                "`AWS_ENDPOINT_URL_S3`".to_owned(),
                "`AWS_ACCESS_KEY_ID`".to_owned(),
                RULE.to_owned(),
            ] {
                assert!(text.contains(&part), "{part}: {text}");
            }
        }
    }
    assert!(server.requests().is_empty(), "{:?}", server.requests());
    assert!(proxy.requests().is_empty(), "{:?}", proxy.requests());

    let mut pairs = KEYS.to_vec();
    pairs.push(("AWS_ENDPOINT_URL_S3", endpoint.as_str()));
    pairs.push(("http_proxy", proxy_url.as_str()));
    pairs.push(("no_proxy", "127.0.0.1"));
    let fetcher = S3Fetcher::new(&environment(&pairs));
    for outcome in every_operation(&fetcher) {
        outcome.unwrap();
    }
    all_signed(&server, 4);
    assert!(proxy.requests().is_empty(), "{:?}", proxy.requests());

    // `https`: an `http_proxy` does not carry it, and it is signed and sent.
    let secure = s3(&store, true);
    let mut pairs = KEYS.to_vec();
    pairs.push(("http_proxy", proxy_url.as_str()));
    let fetcher = self::fetcher(&secure, &pairs);
    for outcome in every_operation(&fetcher) {
        outcome.unwrap();
    }
    all_signed(&secure, 4);
    // Through a proxy of `https_proxy` (here one that refuses connections), the
    // signed `https` request is not refused by the rule: it is sent to the proxy,
    // and fails there.
    let refusing = format!("http://127.0.0.1:{}", closed_port());
    let mut pairs = KEYS.to_vec();
    pairs.push(("https_proxy", refusing.as_str()));
    let fetcher = self::fetcher(&secure, &pairs);
    let error = resolve(&fetcher, "s3://bucket/file.txt", None).unwrap_err();
    assert!(
        matches!(error.problem(), FetchProblem::Connection(_)),
        "{error}"
    );
}

/// A redirect to another origin is followed without the signature: the second
/// origin receives no `Authorization`, `x-amz-` or `host` header of the first.
#[test]
fn a_redirect_to_another_origin_carries_no_credentials() {
    let elsewhere = Server::https(|_: &Recorded| Reply::new(200, "moved").header("ETag", "\"m\""));
    let location = elsewhere.url("/moved/file.txt");
    let server = Server::https(move |recorded: &Recorded| {
        check_signature(recorded)
            .unwrap_or_else(|| Reply::new(307, "").header("Location", &location))
    });
    let fetcher = fetcher(&server, &KEYS);
    let url = "s3://bucket/file.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"moved".to_vec()
    );
    for recorded in server.requests() {
        assert!(recorded.header("authorization").is_some());
    }
    let redirected = elsewhere.requests();
    assert_eq!(redirected.len(), 2);
    let host = format!("localhost:{}", elsewhere.port);
    for recorded in redirected {
        assert_eq!(recorded.header("authorization"), None);
        assert_eq!(recorded.header("x-amz-security-token"), None);
        assert_eq!(recorded.header("x-amz-date"), None);
        assert_eq!(recorded.header("host"), Some(host.as_str()));
    }
}

/// Keys that a tree's listing gives are checked by the entry path rules before
/// they leave the fetcher: a `..`, an empty segment or a `.` segment is refused, and
/// so is a key that is both a file and the directory of another.
#[test]
fn tree_entry_paths_are_checked() {
    for (keys, path) in [
        (&["p/a/../b"][..], "a/../b"),
        (&["p/a//b"][..], "a//b"),
        (&["p/./b"][..], "./b"),
        (&["p/x", "p/x/y"][..], "x"),
    ] {
        let objects: Vec<(&str, &str)> = keys.iter().map(|key| (*key, "content")).collect();
        let store = Arc::new(Mutex::new(Store::new(&objects)));
        let server = s3(&store, false);
        let fetcher = fetcher(&server, &[]);
        let error = resolve(&fetcher, "s3://bucket/p/", None).unwrap_err();
        assert!(
            matches!(error.problem(), FetchProblem::Usage(_)),
            "{keys:?}: {error}"
        );
        assert!(
            error.to_string().contains(&format!("{path:?}")),
            "{keys:?}: {error}"
        );
    }
}

/// Setting the cancellation while S3 stalls in the middle of an object ends `get`
/// with "cancelled" in under 2 seconds.
#[test]
fn a_cancelled_transfer_reports_cancelled() {
    let server = Server::http(|_: &Recorded| {
        Reply::new(200, "the first part")
            .header("ETag", "\"e\"")
            .stalling(Stall::MidBody(1_000_000))
    });
    let fetcher = fetcher(&server, &[]);
    let cancellation = Cancellation::new();
    let cancelling = cancellation.clone();
    let started = Instant::now();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        cancelling.cancel();
    });
    let at = Resolved {
        validator: Validator::none(),
        revision: None,
    };
    let outcome = content_with(
        &fetcher,
        "s3://bucket/file.txt",
        &at,
        &Request::new(cancellation),
    );
    let elapsed = started.elapsed();
    trigger.join().unwrap();
    let stopped = outcome.unwrap_err();
    assert_eq!(stopped.problem(), &FetchProblem::Cancelled);
    assert_eq!(stopped.class(), ErrorClass::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

/// Request headers are for `https` and `http` only: an `s3` request with headers
/// is a usage error, made before any request.
#[test]
fn headers_are_not_accepted() {
    let store = Arc::new(Mutex::new(Store::new(&[("file.txt", "hello")])));
    let server = s3(&store, false);
    let fetcher = fetcher(&server, &[]);
    let with_headers = request().with_headers([("X-Extra".to_owned(), "value".to_owned())]);
    let error = fetcher
        .resolve(&source("s3://bucket/file.txt"), None, &with_headers)
        .unwrap_err();
    assert_eq!(
        error.problem(),
        &FetchProblem::HeadersNotAccepted(Scheme::S3)
    );
    assert!(server.requests().is_empty());
}

/// No profile file is read: keys in `~/.aws/credentials`, in the files that
/// `AWS_SHARED_CREDENTIALS_FILE` and `AWS_CONFIG_FILE` name and a profile in
/// `AWS_PROFILE` leave the requests anonymous. No request goes to another host than
/// the endpoint: a proxy that every other host would go through receives none.
#[test]
fn no_profile_is_read_and_no_other_host_is_asked() {
    let home = tempfile::tempdir().unwrap();
    let aws = home.path().join(".aws");
    fs::create_dir(&aws).unwrap();
    let profile = format!(
        "[default]\naws_access_key_id = {ACCESS}\naws_secret_access_key = {SECRET}\n\n[other]\n\
         aws_access_key_id = {ACCESS}\naws_secret_access_key = {SECRET}\nregion = eu-west-1\n"
    );
    fs::write(aws.join("credentials"), &profile).unwrap();
    fs::write(aws.join("config"), &profile).unwrap();
    let credentials = aws.join("credentials").display().to_string();
    let config = aws.join("config").display().to_string();
    let home_text = home.path().display().to_string();

    let store = Arc::new(Mutex::new(Store::new(&[("dir/file.txt", "hello")])));
    let server = s3(&store, false);
    let proxy = Server::http(|_: &Recorded| Reply::new(500, "a proxy was used"));
    let proxy_url = proxy.url("");
    let fetcher = fetcher(&server, &[
        ("HOME", &home_text),
        ("AWS_PROFILE", "other"),
        ("AWS_SHARED_CREDENTIALS_FILE", &credentials),
        ("AWS_CONFIG_FILE", &config),
        ("all_proxy", &proxy_url),
        ("no_proxy", "localhost"),
    ]);
    let url = "s3://bucket/dir/file.txt";
    let resolved = changed(&fetcher, url, None);
    assert_eq!(
        content(&fetcher, url, &resolved).unwrap(),
        b"hello".to_vec()
    );
    let tree = changed(&fetcher, "s3://bucket/dir/", None);
    list(&fetcher, "s3://bucket/dir/", &tree).unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    for recorded in requests {
        assert_eq!(recorded.header("authorization"), None);
    }
    assert!(proxy.requests().is_empty(), "{:?}", proxy.requests());
}
