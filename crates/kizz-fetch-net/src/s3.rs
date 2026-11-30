// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `s3` fetcher: one object (`s3://bucket/key`), or every object under a prefix
//! (`s3://bucket/prefix/`), a tree.
//!
//! * Requests are anonymous when the caller environment sets no [`AWS_ACCESS_KEY_ID`];
//!   otherwise they are signed with AWS Signature Version 4, with [`AWS_ACCESS_KEY_ID`],
//!   [`AWS_SECRET_ACCESS_KEY`] and the optional [`AWS_SESSION_TOKEN`], which is sent as
//!   `x-amz-security-token`. An access key without its secret is a usage error that names
//!   [`AWS_SECRET_ACCESS_KEY`]. Signed requests go over `https`, and over `http` only
//!   straight to a loopback, private or link-local address (the local network address
//!   space; carrier-grade NAT and every other range are refused): see [`S3Fetcher`].
//! * The region is [`AWS_REGION`], then [`AWS_DEFAULT_REGION`], else [`DEFAULT_REGION`].
//!   The endpoint is [`AWS_ENDPOINT_URL_S3`], then [`AWS_ENDPOINT_URL`], else the AWS
//!   endpoint of the region, `https://<bucket>.s3.<region>.amazonaws.com` (with
//!   `amazonaws.com.cn` for a `cn-` region), or `https://s3.<region>.amazonaws.com/<bucket>`
//!   for a bucket name that is not a DNS label, such as one with a `.`. A custom endpoint
//!   uses path-style addressing: `<endpoint>/<bucket>/<key>`.
//! * A file: the cheap check, [`Fetcher::resolve`], is a `GET` of the object with
//!   `If-None-Match` naming the previous `ETag`, whose body is not read; 304 is
//!   "unchanged", and the validator is the object's `ETag` ([`ValidatorKind::S3ETag`]),
//!   which is also the revision. An answer with no `ETag` is read and hashed, and its
//!   validator is the content's BLAKE3 hash, as the HTTP fetcher's. [`Fetcher::get`]
//!   streams the object to the sink; an object is never executable.
//! * A tree: [`Fetcher::resolve`] and [`Fetcher::list`] list the prefix with
//!   `ListObjectsV2` (`encoding-type=url`), following continuation tokens. The entries
//!   are the keys below the prefix, with their path relative to it, their `ETag` as the
//!   upstream ID and their size from the listing; none is executable. Keys that end in
//!   `/` (directory markers) are skipped. Entry paths are checked by the entry path
//!   rules, with no `.` segment, must be unique, and no entry path may be the directory
//!   of another, before they are returned. The validator is a BLAKE3 digest of the
//!   entries' paths, `ETags` and sizes ([`ValidatorKind::Listing`]), which is also the
//!   revision. Listing downloads no object. [`Fetcher::get_entry`] streams one object of
//!   the tree.
//! * An object asked for as a tree, and a key that exists only as a prefix, are the
//!   errors that say to remove or add the trailing `/`; they are found with a listing,
//!   never by reading an object.
//! * 404 (`NoSuchKey`, `NoSuchBucket`) and 401 or 403 (`AccessDenied`) are "definite";
//!   5xx (`SlowDown` included), 429, a connection that fails or times out are "no
//!   answer".
//! * The transport is the HTTP fetcher's: the same proxies, trust store, time limits,
//!   redirect rules and cancellation. A signed request's headers go to the endpoint's
//!   origin only, never to another origin that a redirect names.
//! * No profile, SSO, instance role or assumed role is used: no file under `~/.aws` is
//!   read and no metadata endpoint is contacted.
//! * No key, session token, signature or header value is in an error, a validator, a
//!   revision or a `Debug` form; an error names an S3 error code only, never the text of
//!   the server's message, which can repeat the signed request.

mod sign;
mod xml;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::SystemTime,
};

use kizz_fetch::{
    Entry, EntryKind, FetchError, FetchProblem, Fetcher, FileInfo, Location, Request, Resolution,
    Resolved, Revision, Source, SourceKind, Validator, ValidatorKind, validate_entry_path,
};
use sign::{Credentials, Unsigned, encode, hex, sign};
use ureq::{Body, http::Response};

use crate::http::{
    HttpFetcher, Pinned, addresses_of, header_text, retry_after,
    target::{HttpScheme, Target},
};

/// `AWS_ACCESS_KEY_ID`: the access key that signs S3 requests; without it they are
/// anonymous.
pub const AWS_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";

/// `AWS_SECRET_ACCESS_KEY`: the secret of [`AWS_ACCESS_KEY_ID`], required with it.
pub const AWS_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";

/// `AWS_SESSION_TOKEN`: the optional session token of temporary keys, sent as
/// `x-amz-security-token` with signed requests.
pub const AWS_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";

/// `AWS_REGION`: the region of S3 requests; it wins over [`AWS_DEFAULT_REGION`].
pub const AWS_REGION: &str = "AWS_REGION";

/// `AWS_DEFAULT_REGION`: the region of S3 requests when [`AWS_REGION`] is not set.
pub const AWS_DEFAULT_REGION: &str = "AWS_DEFAULT_REGION";

/// `AWS_ENDPOINT_URL_S3`: the URL of the S3 endpoint, in place of the AWS endpoint
/// of the region; it wins over [`AWS_ENDPOINT_URL`]. A custom endpoint uses
/// path-style addressing.
pub const AWS_ENDPOINT_URL_S3: &str = "AWS_ENDPOINT_URL_S3";

/// `AWS_ENDPOINT_URL`: the URL of the S3 endpoint when [`AWS_ENDPOINT_URL_S3`] is not
/// set.
pub const AWS_ENDPOINT_URL: &str = "AWS_ENDPOINT_URL";

/// The region when neither [`AWS_REGION`] nor [`AWS_DEFAULT_REGION`] is set.
pub const DEFAULT_REGION: &str = "us-east-1";

/// The names of the region, in the order they are tried.
const REGION_ORDER: [&str; 2] = [AWS_REGION, AWS_DEFAULT_REGION];

/// The names of the endpoint, in the order they are tried.
const ENDPOINT_ORDER: [&str; 2] = [AWS_ENDPOINT_URL_S3, AWS_ENDPOINT_URL];

/// The most bytes of one listing page that are read: 32 MiB. A page holds at most
/// 1,000 keys.
const LISTING_LIMIT: usize = 32 * 1024 * 1024;

/// The most bytes of an error answer that are read.
const ERROR_LIMIT: usize = 64 * 1024;

/// The start of the value of a digest: a listing's, or the content's of an object
/// that came with no `ETag`.
const DIGEST_PREFIX: &str = "blake3:";

/// What the user can do when an anonymous request is refused.
const KEYS_HINT: &str = "the request was anonymous: set `AWS_ACCESS_KEY_ID` and \
                         `AWS_SECRET_ACCESS_KEY` to keys that can read it";

/// The rule for signed requests over `http`, as an error states it.
const HTTP_RULE: &str = "kizz sends signed S3 requests over `http` only to a loopback, \
                         private or link-local address (`127.0.0.0/8`, `::1`, `10.0.0.0/8`, \
                         `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`, `169.254.0.0/16` or \
                         `fe80::/10`)";

/// What an error calls an address that [`is_local_network_address`] refuses.
const NOT_LOCAL: &str = "is not a loopback, private or link-local address";

/// Whether `address` belongs to the local network address space, so that a signed
/// request may go to it over `http`. That space is exactly eight ranges: loopback
/// `127.0.0.0/8` and `::1`; private IPv4 `10.0.0.0/8`, `172.16.0.0/12` and
/// `192.168.0.0/16`; IPv6 unique local `fc00::/7`; link-local `169.254.0.0/16` and
/// `fe80::/10`. An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is judged by its IPv4
/// address, before any IPv6 range, since the connection goes to that IPv4 address.
/// Every other address is refused: carrier-grade NAT `100.64.0.0/10`, the
/// unspecified addresses `0.0.0.0` and `::`, the documentation, benchmarking,
/// reserved and multicast ranges, and every globally routed address.
fn is_local_network_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_local_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_local_ipv4(mapped);
            }
            let [first, second, ..] = v6.octets();
            v6 == Ipv6Addr::LOCALHOST
                || first & 0xFE == 0xFC
                || (first == 0xFE && second & 0xC0 == 0x80)
        },
    }
}

/// Whether the IPv4 address `v4` is in one of the IPv4 ranges of
/// [`is_local_network_address`]: `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`,
/// `192.168.0.0/16` or `169.254.0.0/16`.
fn is_local_ipv4(v4: Ipv4Addr) -> bool {
    let [first, second, _, _] = v4.octets();
    first == 127
        || first == 10
        || (first == 172 && (16..=31).contains(&second))
        || (first == 192 && second == 168)
        || (first == 169 && second == 254)
}

/// The first of `addresses` that is not in the local network address space, if any.
fn first_outside(addresses: &[SocketAddr]) -> Option<IpAddr> {
    addresses
        .iter()
        .map(SocketAddr::ip)
        .find(|&address| !is_local_network_address(address))
}

/// How a request is signed and where it goes: the keys, and, for an `http`
/// endpoint, the checked addresses that the connection is made to.
struct Signing<'keys> {
    /// The keys that sign the request.
    credentials: &'keys Credentials,
    /// The addresses of an `http` endpoint, every one in the local network address
    /// space; `None` for an `https` endpoint, which TLS authenticates.
    pinned: Option<Pinned>,
}

/// The keys of the requests.
enum Keys {
    /// No [`AWS_ACCESS_KEY_ID`]: the requests are anonymous.
    Anonymous,
    /// An access key and its secret: the requests are signed.
    Signed(Credentials),
    /// An access key without its secret: every operation is a usage error.
    MissingSecret,
}

/// The region of the requests.
struct Region {
    /// The region, as written.
    name: String,
    /// The name it came from, or `None` for [`DEFAULT_REGION`].
    from: Option<&'static str>,
}

/// The endpoint of the requests.
enum Endpoint {
    /// The AWS endpoint of the region.
    Aws,
    /// A custom endpoint, addressed path-style.
    Custom {
        /// The scheme, the host and the port when it is not the scheme's default,
        /// such as `https://minio.internal:9000`.
        origin: String,
        /// The value of the `host` header: the host, with the port when it is not
        /// the scheme's default.
        host: String,
        /// The path of the endpoint, without a trailing `/`; usually empty.
        path: String,
        /// Whether it is an `https` URL.
        secure: bool,
        /// The name it came from.
        from: &'static str,
    },
    /// A value that is not an `https` or `http` URL without userinfo, query or
    /// fragment.
    Invalid {
        /// The name it came from.
        from: &'static str,
    },
}

/// Where one request goes.
struct Address {
    /// The URL to request.
    url: String,
    /// The value of the `host` header.
    host: String,
    /// The path, encoded as sent.
    path: String,
    /// Whether the URL is an `https` URL.
    secure: bool,
}

/// One object of a listing.
struct Listed {
    /// The key, decoded.
    key: String,
    /// The `ETag`, as sent.
    etag: String,
    /// The size in bytes.
    size: u64,
}

/// One page of a listing.
struct Page {
    /// The objects of the page.
    objects: Vec<Listed>,
    /// The continuation token of the next page, when the listing goes on.
    next: Option<String>,
}

/// An answer that is not a success: its status, the S3 error code of its body when
/// it names one that can be shown, and when to ask again.
struct Failure {
    /// The HTTP status.
    status: u16,
    /// The S3 error code, such as `NoSuchKey`.
    code: Option<String>,
    /// When to ask again, in seconds since the Unix epoch, from a `Retry-After`.
    resets_at: Option<u64>,
}

/// The fetcher of `s3` URLs.
///
/// It is built from the caller environment and keeps nothing between operations
/// but what its HTTP transport keeps. Its `Debug` form shows the region, the
/// endpoint, whether the requests are signed and whether a session token is set,
/// and the transport's `Debug` form; it shows no key and no token.
///
/// Signing and the endpoint's scheme: an `http` endpoint with no keys set is used
/// anonymously, and an `https` endpoint gets signed requests. An `http` endpoint
/// gets signed requests only when its address is a loopback, private or link-local
/// address (`127.0.0.0/8`, `::1`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
/// `fc00::/7`, `169.254.0.0/16` or `fe80::/10`, an IPv4-mapped IPv6 address judged by
/// its IPv4 address; carrier-grade NAT `100.64.0.0/10` and every other range are
/// refused), and for a host name, `localhost` included, only when every address it
/// resolves to is; the connection is then made only to one of those checked
/// addresses, without a second lookup. Otherwise, and whenever
/// a proxy would carry the signed request to the `http` endpoint, every operation
/// is a usage error, made before any request, that names the endpoint's variable
/// and [`AWS_ACCESS_KEY_ID`] (and `no_proxy`, for a proxy) and holds no key, token
/// or signature.
pub struct S3Fetcher {
    /// The transport.
    http: HttpFetcher,
    /// The keys.
    keys: Keys,
    /// The region.
    region: Region,
    /// The endpoint.
    endpoint: Endpoint,
}

/// The value of `name` in `environment`, trimmed, when it is set and not empty.
fn value<'environment>(
    environment: &'environment BTreeMap<String, String>,
    name: &str,
) -> Option<&'environment str> {
    environment
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

impl Keys {
    /// The keys of `environment`.
    fn new(environment: &BTreeMap<String, String>) -> Self {
        let Some(access_key) = value(environment, AWS_ACCESS_KEY_ID) else {
            return Self::Anonymous;
        };
        let Some(secret) = value(environment, AWS_SECRET_ACCESS_KEY) else {
            return Self::MissingSecret;
        };
        Self::Signed(Credentials {
            access_key: access_key.to_owned(),
            secret: secret.to_owned(),
            token: value(environment, AWS_SESSION_TOKEN).map(str::to_owned),
        })
    }
}

impl Region {
    /// The region of `environment`.
    fn new(environment: &BTreeMap<String, String>) -> Self {
        REGION_ORDER
            .iter()
            .find_map(|&name| {
                value(environment, name).map(|region| {
                    Self {
                        name: region.to_owned(),
                        from: Some(name),
                    }
                })
            })
            .unwrap_or_else(|| {
                Self {
                    name: DEFAULT_REGION.to_owned(),
                    from: None,
                }
            })
    }

    /// Whether the region can be part of a host name and a signature: ASCII
    /// letters, digits and `-`, at most 64.
    fn is_valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 64
            && self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }
}

impl Endpoint {
    /// The endpoint of `environment`.
    fn new(environment: &BTreeMap<String, String>) -> Self {
        let Some((written, from)) = ENDPOINT_ORDER
            .iter()
            .find_map(|&name| value(environment, name).map(|written| (written, name)))
        else {
            return Self::Aws;
        };
        let base = written.trim_end_matches('/');
        let Some(target) = Target::parse(base) else {
            return Self::Invalid { from };
        };
        let Some((_, after)) = base.split_once("://") else {
            return Self::Invalid { from };
        };
        let end = after.find('/').unwrap_or(after.len());
        let (Some(authority), Some(path)) = (after.get(..end), after.get(end..)) else {
            return Self::Invalid { from };
        };
        if base.contains(['?', '#']) || authority.contains('@') {
            return Self::Invalid { from };
        }
        let secure = target.scheme() == HttpScheme::Https;
        let default_port = if secure { 443 } else { 80 };
        let host = if target.port() == default_port {
            target.host().to_owned()
        } else {
            format!("{}:{}", target.host(), target.port())
        };
        Self::Custom {
            origin: format!("{}://{host}", target.scheme().name()),
            host,
            path: path.to_owned(),
            secure,
            from,
        }
    }
}

/// Whether `bucket` can be the first label of a host name: 3 to 63 lower-case
/// letters, digits and `-`, starting and ending with a letter or a digit. A bucket
/// whose name has a `.` is addressed path-style, so that its name is not part of the
/// host that the certificate names.
fn is_dns_label(bucket: &str) -> bool {
    let bytes = bucket.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
}

/// The query of `parameters`, canonical as Signature Version 4 asks: sorted by name,
/// names and values encoded with `/` escaped.
fn canonical_query(parameters: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(String, String)> = parameters
        .iter()
        .map(|(name, value)| (encode(name, false), encode(value, false)))
        .collect();
    sorted.sort();
    sorted
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// The bucket and the key (or the prefix) of the `s3` source `source`.
fn location_of(source: &Source) -> Result<(&str, &str), FetchError> {
    match source.location() {
        Location::S3 { bucket, key } => Ok((bucket, key)),
        Location::Http { .. } | Location::Github { .. } | Location::Git { .. } => {
            Err(usage(source, "the S3 fetcher serves `s3` URLs only"))
        },
    }
}

/// The usage error `text` about `source`.
fn usage(
    source: &Source,
    text: &str,
) -> FetchError {
    FetchError::new(source, FetchProblem::Usage(text.to_owned()))
}

/// The error of an answer of S3 that kizz cannot read, which is `what`.
fn unreadable(
    source: &Source,
    what: &str,
) -> FetchError {
    FetchError::new(
        source,
        FetchProblem::Connection(format!("S3 answered {what} that kizz cannot read")),
    )
}

impl S3Fetcher {
    /// The fetcher of the caller environment `environment`. It reads
    /// [`AWS_ACCESS_KEY_ID`], [`AWS_SECRET_ACCESS_KEY`], [`AWS_SESSION_TOKEN`],
    /// [`AWS_REGION`], [`AWS_DEFAULT_REGION`], [`AWS_ENDPOINT_URL_S3`] and
    /// [`AWS_ENDPOINT_URL`] there, and what the HTTP fetcher reads, and never the
    /// process environment or a file.
    #[must_use]
    pub fn new(environment: &BTreeMap<String, String>) -> Self {
        Self {
            http: HttpFetcher::new(environment),
            keys: Keys::new(environment),
            region: Region::new(environment),
            endpoint: Endpoint::new(environment),
        }
    }

    /// The fetcher of `environment` whose host names are looked up with `lookup`,
    /// in place of the C library, for the endpoint's check and for the connections
    /// alike: for the crate's tests, which give the addresses of a name. Only the
    /// feature `testing` offers it.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_lookup(
        environment: &BTreeMap<String, String>,
        lookup: fn(&str) -> io::Result<Vec<IpAddr>>,
    ) -> Self {
        let mut fetcher = Self::new(environment);
        fetcher.http.set_lookup(lookup);
        fetcher
    }

    /// Where the request for `key` of `bucket`, with the canonical query `query`,
    /// goes; the key is empty for a listing.
    fn address(
        &self,
        source: &Source,
        bucket: &str,
        key: &str,
        query: &str,
    ) -> Result<Address, FetchError> {
        let encoded_key = encode(key, true);
        let (origin, host, path, secure) = match &self.endpoint {
            Endpoint::Invalid { from } => {
                return Err(usage(
                    source,
                    &format!(
                        "`{from}` is not an `https` or `http` URL without userinfo, query or \
                         fragment that kizz can send S3 requests to"
                    ),
                ));
            },
            Endpoint::Custom {
                origin,
                host,
                path,
                secure,
                ..
            } => {
                let path = if key.is_empty() {
                    format!("{path}/{}", encode(bucket, false))
                } else {
                    format!("{path}/{}/{encoded_key}", encode(bucket, false))
                };
                (origin.clone(), host.clone(), path, *secure)
            },
            Endpoint::Aws => {
                if !self.region.is_valid() {
                    return Err(usage(
                        source,
                        &format!(
                            "the region `{}`{} is not a name that kizz can use: ASCII letters, \
                             digits and `-`",
                            self.region.name,
                            self.region
                                .from
                                .map_or_else(String::new, |name| format!(" of `{name}`"))
                        ),
                    ));
                }
                let domain = if self.region.name.starts_with("cn-") {
                    "amazonaws.com.cn"
                } else {
                    "amazonaws.com"
                };
                let regional = format!("s3.{}.{domain}", self.region.name);
                let (host, path) = if is_dns_label(bucket) {
                    (format!("{bucket}.{regional}"), format!("/{encoded_key}"))
                } else if key.is_empty() {
                    (regional, format!("/{}", encode(bucket, false)))
                } else {
                    (
                        regional,
                        format!("/{}/{encoded_key}", encode(bucket, false)),
                    )
                };
                (format!("https://{host}"), host, path, true)
            },
        };
        let url = if query.is_empty() {
            format!("{origin}{path}")
        } else {
            format!("{origin}{path}?{query}")
        };
        Ok(Address {
            url,
            host,
            path,
            secure,
        })
    }

    /// How a request to `address` is signed and where it goes, or `None` for an
    /// anonymous request; the usage error of an access key without its secret, or
    /// of keys with an `http` endpoint that the rule below refuses.
    ///
    /// Signing and the endpoint's scheme, as "Credentials and transport" in
    /// `architecture.md` states it:
    ///
    /// * With no keys set, every endpoint, `http` included, is used anonymously.
    /// * With keys and an `https` endpoint, requests are signed; TLS authenticates the
    ///   host, through a proxy or not.
    /// * With keys and an `http` endpoint, requests are signed and sent only when the
    ///   endpoint's address belongs to the local network address space
    ///   ([`is_local_network_address`]): loopback `127.0.0.0/8` and `::1`, private
    ///   `10.0.0.0/8`, `172.16.0.0/12` and `192.168.0.0/16`, unique local `fc00::/7`, and
    ///   link-local `169.254.0.0/16` and `fe80::/10`, with an IPv4-mapped IPv6 address
    ///   judged by its IPv4 address. Carrier-grade NAT `100.64.0.0/10`, the unspecified
    ///   addresses and every other range are refused. A host that is an IP address is
    ///   checked as written. A host name, `localhost` included, is looked up here, once,
    ///   and every address it resolves to must pass; those addresses are returned as
    ///   [`Signing::pinned`], and the connection is made only to one of them, without a
    ///   second lookup. `localhost` passes because of what it resolves to, not because of
    ///   its name.
    /// * Otherwise every operation is a usage error before any request is sent and before
    ///   any connection: it names the endpoint's variable ([`AWS_ENDPOINT_URL_S3`] or
    ///   [`AWS_ENDPOINT_URL`]) and [`AWS_ACCESS_KEY_ID`], says that signed requests go
    ///   over `http` only to a loopback, private or link-local address, and holds no key,
    ///   token or signature.
    /// * When a proxy (the HTTP fetcher's proxy rules) would carry the request to the
    ///   `http` endpoint, whatever its address, the signed request is refused the same
    ///   way, since it would cross the proxy in clear text, and the error says to add the
    ///   endpoint's host to `no_proxy`.
    fn signing(
        &self,
        source: &Source,
        address: &Address,
    ) -> Result<Option<Signing<'_>>, FetchError> {
        let credentials = match &self.keys {
            Keys::Anonymous => return Ok(None),
            Keys::MissingSecret => {
                return Err(usage(
                    source,
                    "`AWS_ACCESS_KEY_ID` is set and `AWS_SECRET_ACCESS_KEY` is not: kizz signs S3 \
                     requests with both",
                )
                .with_hint(
                    "set `AWS_SECRET_ACCESS_KEY`, or unset `AWS_ACCESS_KEY_ID` to read the bucket \
                     anonymously",
                ));
            },
            Keys::Signed(credentials) => credentials,
        };
        if address.secure {
            return Ok(Some(Signing {
                credentials,
                pinned: None,
            }));
        }
        let from = match &self.endpoint {
            Endpoint::Custom { from, .. } | Endpoint::Invalid { from } => *from,
            Endpoint::Aws => AWS_ENDPOINT_URL_S3,
        };
        let refused = |why: &str| {
            usage(
                source,
                &format!(
                    "`{from}` is an `http` URL and `AWS_ACCESS_KEY_ID` is set, and {why}: \
                     {HTTP_RULE}"
                ),
            )
        };
        let otherwise = format!(
            "make `{from}` an `https` URL, or unset `AWS_ACCESS_KEY_ID` to read the bucket \
             anonymously"
        );
        if let Some(proxy) = self.http.proxy_name(&address.url) {
            return Err(refused(&format!(
                "the signed request would cross the proxy of `{proxy}` in clear text"
            ))
            .with_hint(format!(
                "add the endpoint's host to `no_proxy` so that the request goes straight to it, \
                 or {otherwise}"
            )));
        }
        let target = Target::parse(&address.url).ok_or_else(|| {
            usage(
                source,
                "the request's URL is not an `https` or `http` URL that kizz can send",
            )
        })?;
        let host = target
            .host()
            .strip_prefix('[')
            .and_then(|inside| inside.strip_suffix(']'))
            .unwrap_or(target.host());
        let addresses = addresses_of(self.http.lookup(), host, target.port())
            .map_err(|failed| FetchError::new(source, FetchProblem::Dns(failed.to_string())))?;
        if let Some(outside) = first_outside(&addresses) {
            let why = if host.parse::<IpAddr>().is_ok() {
                format!("its host `{host}` {NOT_LOCAL}")
            } else {
                format!("its host `{host}` resolves to `{outside}`, which {NOT_LOCAL}")
            };
            return Err(refused(&why).with_hint(otherwise));
        }
        Ok(Some(Signing {
            credentials,
            pinned: Some(Pinned {
                host: host.to_ascii_lowercase(),
                port: target.port(),
                addresses,
            }),
        }))
    }

    /// The answer to a `GET` of `key` of `bucket` with the query `parameters` and the
    /// conditional headers `conditional`, signed when keys are set, after the
    /// redirects.
    fn send(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        key: &str,
        parameters: &[(&str, &str)],
        conditional: &[(&'static str, String)],
    ) -> Result<Response<Body>, FetchError> {
        request.check_cancelled(source)?;
        let query = canonical_query(parameters);
        let address = self.address(source, bucket, key, &query)?;
        let mut origin_headers: Vec<(String, String)> = Vec::new();
        let mut pinned = None;
        if let Some(signing) = self.signing(source, &address)? {
            let credentials = signing.credentials;
            pinned = signing.pinned;
            let seconds = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|_| {
                    FetchError::new(
                        source,
                        FetchProblem::Local("the clock is before 1970".to_owned()),
                    )
                })?
                .as_secs();
            let signed = sign(
                &Unsigned {
                    method: "GET",
                    host: &address.host,
                    path: &address.path,
                    query: &query,
                    headers: &[],
                },
                credentials,
                &self.region.name,
                seconds,
            )
            .ok_or_else(|| {
                FetchError::new(
                    source,
                    FetchProblem::Local("the S3 request could not be signed".to_owned()),
                )
            })?;
            origin_headers.push(("Host".to_owned(), address.host.clone()));
            origin_headers.extend(signed);
        }
        self.http
            .open_pinned(
                source,
                &address.url,
                &origin_headers,
                conditional,
                request,
                pinned.as_ref(),
            )
            .map_err(|error| {
                if matches!(
                    error.problem(),
                    FetchProblem::Refused(301 | 302 | 307 | 308)
                ) {
                    error.with_hint(format!(
                        "S3 answered a redirect that kizz cannot follow: the bucket may be in \
                         another region than `{}`; set `AWS_REGION` to the bucket's region",
                        self.region.name
                    ))
                } else {
                    error
                }
            })
    }

    /// Read the failed answer `response`.
    fn failure(
        &self,
        source: &Source,
        response: Response<Body>,
        request: &Request,
    ) -> Result<Failure, FetchError> {
        let status = response.status().as_u16();
        let resets_at = retry_after(response.headers());
        let mut kept = Kept::new(ERROR_LIMIT);
        if let Err(error) = self.http.copy(source, response, request, &mut kept)
            && error.problem() == &FetchProblem::Cancelled
        {
            return Err(error);
        }
        let code = String::from_utf8(kept.bytes)
            .ok()
            .and_then(|text| xml::parse(&text))
            .filter(|root| root.name == "Error")
            .and_then(|root| root.child_text("Code").map(str::to_owned))
            .filter(|code| {
                (1..=64).contains(&code.len())
                    && code
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
            });
        Ok(Failure {
            status,
            code,
            resets_at,
        })
    }

    /// The error of `failure`, an answer about `bucket`, beside the cases that the
    /// caller reads itself.
    fn refusal(
        &self,
        source: &Source,
        bucket: &str,
        failure: &Failure,
    ) -> FetchError {
        let code = failure.code.as_deref();
        let named = |text: &str| {
            code.map_or_else(
                || text.to_owned(),
                |code| format!("S3 answered `{code}`: {text}"),
            )
        };
        match failure.status {
            404 if code == Some("NoSuchBucket") => {
                FetchError::new(source, FetchProblem::NotFound)
                    .with_hint(format!("the bucket `{bucket}` does not exist"))
            },
            401 | 403 => {
                let error = FetchError::new(source, FetchProblem::AccessDenied);
                match &self.keys {
                    Keys::Signed(_) => {
                        error.with_hint(named(
                            "S3 refused the keys of `AWS_ACCESS_KEY_ID`, or they cannot read it",
                        ))
                    },
                    Keys::Anonymous | Keys::MissingSecret => error.with_hint(named(KEYS_HINT)),
                }
            },
            429 => {
                FetchError::new(source, FetchProblem::TooManyRequests {
                    resets_at: failure.resets_at,
                })
            },
            400 if code == Some("AuthorizationHeaderMalformed") => {
                FetchError::new(source, FetchProblem::Refused(400)).with_hint(named(&format!(
                    "the bucket may be in another region than `{}`; set `AWS_REGION` to the \
                     bucket's region",
                    self.region.name
                )))
            },
            status => {
                let error = FetchError::new(
                    source,
                    FetchProblem::from_http_status(status).unwrap_or(FetchProblem::Refused(status)),
                );
                if let Some(code) = code {
                    error.with_hint(format!("S3 answered `{code}`"))
                } else {
                    error
                }
            },
        }
    }

    /// The error of `failure`, an answer about the object `key` of `bucket`: a key
    /// that does not exist and is a prefix of other keys is a tree, which a trailing
    /// `/` fetches.
    fn object_refusal(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        key: &str,
        failure: &Failure,
    ) -> FetchError {
        if failure.status == 404 && failure.code.as_deref() != Some("NoSuchBucket") {
            let below = format!("{key}/");
            return match self.first_key(source, request, bucket, &below) {
                Ok(Some(_)) => FetchError::new(source, FetchProblem::TreeNotFile),
                Err(error) if error.problem() == &FetchProblem::Cancelled => error,
                Ok(None) | Err(_) => {
                    FetchError::new(source, FetchProblem::NotFound)
                        .with_hint(format!("the bucket `{bucket}` has no object `{key}`"))
                },
            };
        }
        self.refusal(source, bucket, failure)
    }

    /// One page of the listing of `prefix` in `bucket`, from the continuation token
    /// `token`, with at most `most` keys when given.
    fn page(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        prefix: &str,
        token: Option<&str>,
        most: Option<&str>,
    ) -> Result<Page, FetchError> {
        let mut parameters = vec![
            ("list-type", "2"),
            ("prefix", prefix),
            ("encoding-type", "url"),
        ];
        if let Some(token) = token {
            parameters.push(("continuation-token", token));
        }
        if let Some(most) = most {
            parameters.push(("max-keys", most));
        }
        let response = self.send(source, request, bucket, "", &parameters, &[])?;
        if !response.status().is_success() {
            let failure = self.failure(source, response, request)?;
            return Err(self.refusal(source, bucket, &failure));
        }
        let mut kept = Kept::new(LISTING_LIMIT);
        self.http.copy(source, response, request, &mut kept)?;
        if kept.overflow {
            return Err(unreadable(source, "a listing page that is too large"));
        }
        let text = String::from_utf8(kept.bytes)
            .map_err(|_| unreadable(source, "a listing that is not UTF-8"))?;
        read_page(&text, prefix).ok_or_else(|| unreadable(source, "a listing"))
    }

    /// The first key of `bucket` that starts with `prefix`, if any.
    fn first_key(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        prefix: &str,
    ) -> Result<Option<String>, FetchError> {
        let page = self.page(source, request, bucket, prefix, None, Some("1"))?;
        Ok(page.objects.into_iter().next().map(|listed| listed.key))
    }

    /// Every object of `bucket` under `prefix`, across the pages of the listing.
    fn list_objects(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<Listed>, FetchError> {
        let mut objects = Vec::new();
        let mut token: Option<String> = None;
        let mut tokens = BTreeSet::new();
        loop {
            let page = self.page(source, request, bucket, prefix, token.as_deref(), None)?;
            objects.extend(page.objects);
            let Some(next) = page.next else {
                return Ok(objects);
            };
            if !tokens.insert(next.clone()) {
                return Err(unreadable(
                    source,
                    "a listing whose continuation token repeats",
                ));
            }
            token = Some(next);
        }
    }

    /// The entries of the tree `prefix` of `bucket`, sorted by path; an empty
    /// listing under a prefix that is an object's key without its `/` is the error
    /// that says to remove it.
    fn entries(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<Entry>, FetchError> {
        let objects = self.list_objects(source, request, bucket, prefix)?;
        if objects.is_empty()
            && let Some(object) = prefix.strip_suffix('/')
        {
            if self.first_key(source, request, bucket, object)?.as_deref() == Some(object) {
                return Err(FetchError::new(source, FetchProblem::FileNotTree));
            }
            return Err(
                FetchError::new(source, FetchProblem::NotFound).with_hint(format!(
                    "the bucket `{bucket}` has no object under `{prefix}`"
                )),
            );
        }
        entries_of(source, prefix, objects)
    }

    /// Stream the object `key` of `bucket` to `sink`.
    fn stream(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        key: &str,
        sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        let response = self.send(source, request, bucket, key, &[], &[])?;
        if !response.status().is_success() {
            let failure = self.failure(source, response, request)?;
            return Err(self.object_refusal(source, request, bucket, key, &failure));
        }
        self.http.copy(source, response, request, sink)
    }

    /// The cheap check of the object `key` of `bucket` against `previous`.
    fn resolve_object(
        &self,
        source: &Source,
        request: &Request,
        bucket: &str,
        key: &str,
        previous: Option<&Validator>,
    ) -> Result<Resolution, FetchError> {
        let conditional: Vec<(&'static str, String)> = previous
            .and_then(|validator| validator.get(ValidatorKind::S3ETag))
            .map_or_else(Vec::new, |etag| vec![("If-None-Match", etag.to_owned())]);
        let response = self.send(source, request, bucket, key, &[], &conditional)?;
        let status = response.status().as_u16();
        if status == 304 && !conditional.is_empty() {
            return Ok(Resolution::Unchanged(None));
        }
        if !response.status().is_success() {
            let failure = self.failure(source, response, request)?;
            return Err(self.object_refusal(source, request, bucket, key, &failure));
        }
        let resolved = if let Some(etag) = header_text(response.headers(), "etag") {
            Resolved {
                revision: Some(Revision::new(etag.clone())),
                validator: Validator::new([(ValidatorKind::S3ETag, etag)]),
            }
        } else {
            let mut hasher = blake3::Hasher::new();
            self.http.copy(source, response, request, &mut hasher)?;
            Resolved {
                validator: Validator::new([(
                    ValidatorKind::Object,
                    format!("{DIGEST_PREFIX}{}", hasher.finalize().to_hex()),
                )]),
                revision: None,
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
}

impl fmt::Debug for S3Fetcher {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let endpoint = match &self.endpoint {
            Endpoint::Aws => "(the AWS endpoint of the region)".to_owned(),
            Endpoint::Custom { origin, path, .. } => format!("{origin}{path}"),
            Endpoint::Invalid { .. } => "(not a URL that kizz can use)".to_owned(),
        };
        let (signed, session_token) = match &self.keys {
            Keys::Signed(credentials) => (true, credentials.token.is_some()),
            Keys::Anonymous | Keys::MissingSecret => (false, false),
        };
        f.debug_struct("S3Fetcher")
            .field("region", &self.region.name)
            .field("endpoint", &endpoint)
            .field("signed", &signed)
            .field("session_token", &session_token)
            .field("http", &self.http)
            .finish()
    }
}

impl Fetcher for S3Fetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        request.refuse_headers(source)?;
        let (bucket, key) = location_of(source)?;
        if source.kind() == SourceKind::File {
            return self.resolve_object(source, request, bucket, key, previous);
        }
        let entries = self.entries(source, request, bucket, key)?;
        let digest = listing_digest(&entries);
        let resolved = Resolved {
            revision: Some(Revision::new(digest.clone())),
            validator: Validator::new([(ValidatorKind::Listing, digest)]),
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
        request.refuse_headers(source)?;
        let (bucket, key) = location_of(source)?;
        if source.kind() != SourceKind::File {
            return Err(usage(
                source,
                "an `s3` tree is read entry by entry, not as one file",
            ));
        }
        self.stream(source, request, bucket, key, sink)?;
        Ok(FileInfo::default())
    }

    fn list(
        &self,
        source: &Source,
        _at: &Resolved,
        request: &Request,
    ) -> Result<Vec<Entry>, FetchError> {
        request.refuse_headers(source)?;
        let (bucket, prefix) = location_of(source)?;
        if source.kind() != SourceKind::Tree {
            return Err(usage(source, "an `s3` file has no entries"));
        }
        self.entries(source, request, bucket, prefix)
    }

    fn get_entry(
        &self,
        source: &Source,
        _at: &Resolved,
        entry: &Entry,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        request.refuse_headers(source)?;
        let (bucket, prefix) = location_of(source)?;
        if source.kind() != SourceKind::Tree {
            return Err(usage(source, "an `s3` file has no entries"));
        }
        validate_entry_path(&entry.path).map_err(|error| usage(source, &error.to_string()))?;
        if entry.kind != EntryKind::File {
            return Err(FetchError::new(
                source,
                FetchProblem::NotAFile(entry.path.clone()),
            ));
        }
        let key = format!("{prefix}{}", entry.path);
        self.stream(source, request, bucket, &key, sink)
    }
}

/// The page of a listing of `prefix` that `text` holds, or `None` when it is not
/// a `ListObjectsV2` answer whose keys all start with `prefix`.
fn read_page(
    text: &str,
    prefix: &str,
) -> Option<Page> {
    let root = xml::parse(text)?;
    if root.name != "ListBucketResult" {
        return None;
    }
    let encoded = root.child_text("EncodingType") == Some("url");
    let mut objects = Vec::new();
    for contents in root.children_named("Contents") {
        let written = contents.child_text("Key")?;
        let key = if encoded {
            form_decode(written)?
        } else {
            written.to_owned()
        };
        if !key.starts_with(prefix) {
            return None;
        }
        objects.push(Listed {
            key,
            etag: contents.child_text("ETag")?.trim().to_owned(),
            size: contents.child_text("Size")?.trim().parse().ok()?,
        });
    }
    let next = match root.child_text("IsTruncated").map(str::trim) {
        Some("true") => {
            Some(
                root.child_text("NextContinuationToken")
                    .map(str::trim)
                    .filter(|token| !token.is_empty())?
                    .to_owned(),
            )
        },
        Some("false") | None => None,
        Some(_) => return None,
    };
    Some(Page { objects, next })
}

/// `text` decoded as a URL-encoded form value, which `encoding-type=url` gives: `+`
/// is a space, and `%XX` a byte; `None` when an escape is malformed or the bytes are
/// not UTF-8.
fn form_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let high = char::from(rest.next()?);
                let low = char::from(rest.next()?);
                let mut digits = String::with_capacity(2);
                digits.push(high);
                digits.push(low);
                bytes.push(u8::from_str_radix(&digits, 16).ok()?);
            },
            other => bytes.push(other),
        }
    }
    String::from_utf8(bytes).ok()
}

/// The entries of the tree of `source` under `prefix` that `objects` give, sorted
/// by path: directory markers skipped, every path checked by the entry path rules,
/// with no `.` segment, unique, and the directory of no other entry.
fn entries_of(
    source: &Source,
    prefix: &str,
    objects: Vec<Listed>,
) -> Result<Vec<Entry>, FetchError> {
    let rejected = |text: String| FetchError::new(source, FetchProblem::Usage(text));
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    for listed in objects {
        let Some(path) = listed.key.strip_prefix(prefix) else {
            return Err(unreadable(source, "a key outside the prefix"));
        };
        if path.is_empty() || path.ends_with('/') {
            continue;
        }
        validate_entry_path(path).map_err(|error| rejected(error.to_string()))?;
        if path.split('/').any(|segment| segment == ".") {
            return Err(rejected(format!(
                "the tree entry path {path:?} is rejected because it has a `.` component"
            )));
        }
        if entries.contains_key(path) {
            return Err(rejected(format!(
                "the tree lists the entry path {path:?} twice"
            )));
        }
        entries.insert(path.to_owned(), Entry {
            path: path.to_owned(),
            id: listed.etag,
            size: Some(listed.size),
            executable: false,
            kind: EntryKind::File,
        });
    }
    for path in entries.keys() {
        let mut directory = path.as_str();
        while let Some((parent, _)) = directory.rsplit_once('/') {
            if entries.contains_key(parent) {
                return Err(rejected(format!(
                    "the tree entry path {parent:?} is rejected because it is both a file and \
                     the directory of {path:?}"
                )));
            }
            directory = parent;
        }
    }
    Ok(entries.into_values().collect())
}

/// The digest of a listing: the BLAKE3 hash of each entry's path, `ETag` and size,
/// in path order, each length-prefixed, written `blake3:<hex>`.
fn listing_digest(entries: &[Entry]) -> String {
    let mut hasher = blake3::Hasher::new();
    for entry in entries {
        for part in [entry.path.as_bytes(), entry.id.as_bytes()] {
            hasher.update(&u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
            hasher.update(part);
        }
        hasher.update(&entry.size.unwrap_or(u64::MAX).to_le_bytes());
    }
    format!("{DIGEST_PREFIX}{}", hex(hasher.finalize().as_bytes()))
}

/// A sink that keeps the first bytes it is given, up to a limit, and notes
/// whether there were more.
struct Kept {
    /// The bytes kept.
    bytes: Vec<u8>,
    /// The most bytes kept.
    limit: usize,
    /// Whether more bytes than the limit were given.
    overflow: bool,
}

impl Kept {
    /// A sink that keeps at most `limit` bytes.
    const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            overflow: false,
        }
    }
}

impl io::Write for Kept {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        let room = self.limit.saturating_sub(self.bytes.len());
        let taken = bytes.get(..room.min(bytes.len())).unwrap_or_default();
        self.bytes.extend_from_slice(taken);
        if taken.len() < bytes.len() {
            self.overflow = true;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Unit tests for the parts of the S3 fetcher that need no server.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{
        collections::BTreeMap,
        io,
        net::{IpAddr, SocketAddr},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use kizz_fetch::{Entry, EntryKind, FetchProblem, Location, Source};

    use super::{
        Endpoint, Region, S3Fetcher, canonical_query, form_decode, is_dns_label,
        is_local_network_address, listing_digest, read_page,
    };

    /// What every refusal of a signed request over `http` says about the rule.
    const RULE: &str = "signed S3 requests over `http` only to a loopback, private or \
                        link-local address";

    /// A caller environment of `pairs`.
    fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The URL and `host` header of a request for `url` from the fetcher of
    /// `pairs`.
    fn address(
        pairs: &[(&str, &str)],
        url: &str,
    ) -> (String, String) {
        let fetcher = S3Fetcher::new(&environment(pairs));
        let source = Source::parse(url).unwrap();
        let Location::S3 { bucket, key } = source.location() else {
            panic!("not an s3 URL");
        };
        let address = fetcher.address(&source, bucket, key, "").unwrap();
        (address.url, address.host)
    }

    /// The addresses `texts`, parsed.
    fn ips(texts: &[&str]) -> Vec<IpAddr> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    /// A lookup that finds only private addresses, of both families.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn private_only(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&[
            "127.0.0.1",
            "::1",
            "10.0.0.5",
            "172.20.1.2",
            "192.168.1.2",
            "fd00::5",
        ]))
    }

    /// A lookup that finds a public address first, then private ones.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn public_first(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["203.0.113.7", "10.0.0.5", "192.168.1.2"]))
    }

    /// A lookup that finds a public address between private ones.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn public_between(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["10.0.0.5", "203.0.113.7", "192.168.1.2"]))
    }

    /// A lookup that finds private addresses, then a public one.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn public_last(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["10.0.0.5", "192.168.1.2", "203.0.113.7"]))
    }

    /// A lookup that finds a public address only, whatever the name, `localhost`
    /// included.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn public_only(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["203.0.113.7"]))
    }

    /// A lookup that fails.
    fn failing(_name: &str) -> io::Result<Vec<IpAddr>> {
        Err(io::Error::other("no such host"))
    }

    /// A function that looks a host name up, as the fetcher's transport takes it.
    type Lookup = fn(&str) -> io::Result<Vec<IpAddr>>;

    /// What signing a request for `s3://bucket/key` from a fetcher with keys,
    /// the endpoint `endpoint` (in `AWS_ENDPOINT_URL_S3`) and the lookup `lookup`
    /// gives: the host, port and addresses that the connection is pinned to, or
    /// the error's problem and text.
    fn signing(
        endpoint: &str,
        lookup: Lookup,
    ) -> Result<(String, u16, Vec<SocketAddr>), (FetchProblem, String)> {
        let mut fetcher = S3Fetcher::new(&environment(&[
            ("AWS_ACCESS_KEY_ID", "unit-access-key"),
            ("AWS_SECRET_ACCESS_KEY", "unit-secret-key"),
            ("AWS_ENDPOINT_URL_S3", endpoint),
        ]));
        fetcher.http.set_lookup(lookup);
        let source = Source::parse("s3://bucket/key").unwrap();
        let address = fetcher.address(&source, "bucket", "key", "").unwrap();
        match fetcher.signing(&source, &address) {
            Ok(Some(signing)) => {
                let pinned = signing.pinned.unwrap();
                Ok((pinned.host, pinned.port, pinned.addresses))
            },
            Ok(None) => panic!("{endpoint}: the request is not signed"),
            Err(error) => Err((error.problem().clone(), error.to_string())),
        }
    }

    /// The addresses `ips` at `port`.
    fn at_port(
        ips: &[IpAddr],
        port: u16,
    ) -> Vec<SocketAddr> {
        ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect()
    }

    /// Both edges of every range of the local network address space pass, and the
    /// addresses just outside them do not.
    #[test]
    fn the_range_check_takes_both_edges_of_every_range() {
        for accepted in ips(&[
            "127.0.0.0",
            "127.255.255.255",
            "10.0.0.0",
            "10.255.255.255",
            "172.16.0.0",
            "172.31.255.255",
            "192.168.0.0",
            "192.168.255.255",
            "::1",
            "fc00::1",
            "fdff::1",
            "169.254.0.0",
            "169.254.0.1",
            "169.254.255.255",
            "fe80::",
            "fe80::1",
            "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ]) {
            assert!(is_local_network_address(accepted), "{accepted}");
        }
        for refused in ips(&[
            "126.255.255.255",
            "128.0.0.0",
            "9.255.255.255",
            "11.0.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "192.169.0.0",
            "::2",
            "fbff::1",
            "fe00::1",
            "169.253.255.255",
            "169.255.0.0",
            "fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fec0::",
        ]) {
            assert!(!is_local_network_address(refused), "{refused}");
        }
    }

    /// Carrier-grade NAT, the unspecified addresses, the documentation,
    /// benchmarking and reserved ranges, globally routed addresses and multicast
    /// of each family are all refused.
    #[test]
    fn the_range_check_refuses_everything_else() {
        for refused in ips(&[
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "::",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            "8.8.8.8",
            "2001:4860:4860::8888",
            "224.0.0.1",
            "ff02::1",
        ]) {
            assert!(!is_local_network_address(refused), "{refused}");
        }
    }

    /// An IPv4-mapped IPv6 address is judged by its IPv4 address.
    #[test]
    fn a_mapped_address_is_judged_by_its_ipv4_address() {
        for accepted in ips(&["::ffff:10.0.0.1", "::ffff:169.254.1.1", "::ffff:127.0.0.1"]) {
            assert!(is_local_network_address(accepted), "{accepted}");
        }
        for refused in ips(&["::ffff:8.8.8.8", "::ffff:100.64.0.1"]) {
            assert!(!is_local_network_address(refused), "{refused}");
        }
    }

    /// Checks that `text`, the message of a refused signed request, states the
    /// rule, names the endpoint's variable and `AWS_ACCESS_KEY_ID` and every one of
    /// `parts`, and holds no key.
    fn states_the_refusal(
        text: &str,
        parts: &[&str],
    ) {
        for part in [RULE, "`AWS_ENDPOINT_URL_S3`", "`AWS_ACCESS_KEY_ID`"]
            .iter()
            .chain(parts)
        {
            assert!(text.contains(part), "{part}: {text}");
        }
        for secret in ["unit-access-key", "unit-secret-key"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    /// A host name passes when every address it resolves to is in the local
    /// network address space, and the connection is pinned to exactly those
    /// addresses; one public address among them, wherever it stands, refuses the
    /// request with the usage error, and so does `localhost` when it resolves to a
    /// public address. An IP address is checked as written, without a lookup.
    #[test]
    fn a_host_name_passes_only_when_every_address_does() {
        let (host, port, addresses) = signing("http://Store.Invalid:9000", private_only).unwrap();
        assert_eq!(host, "store.invalid");
        assert_eq!(port, 9000);
        assert_eq!(addresses, at_port(&private_only("").unwrap(), 9000));
        for lookup in [public_first, public_between, public_last] {
            let (problem, text) = signing("http://store.invalid:9000", lookup).unwrap_err();
            assert!(matches!(problem, FetchProblem::Usage(_)), "{text}");
            states_the_refusal(&text, &["`store.invalid` resolves to `203.0.113.7`"]);
        }
        let (_, text) = signing("http://localhost:9000", public_only).unwrap_err();
        assert!(
            text.contains("`localhost` resolves to `203.0.113.7`"),
            "{text}"
        );
        let (problem, _) = signing("http://store.invalid:9000", failing).unwrap_err();
        assert!(matches!(problem, FetchProblem::Dns(_)), "{problem:?}");

        // An IP address is never looked up: the failing lookup is not asked.
        let (host, _, addresses) = signing("http://[::1]:9000", failing).unwrap();
        assert_eq!(host, "::1");
        assert_eq!(addresses, at_port(&ips(&["::1"]), 9000));
        let (_, _, addresses) = signing("http://10.1.2.3:9000", failing).unwrap();
        assert_eq!(addresses, at_port(&ips(&["10.1.2.3"]), 9000));
        let (problem, text) = signing("http://203.0.113.7:9000", failing).unwrap_err();
        assert!(matches!(problem, FetchProblem::Usage(_)), "{text}");
        states_the_refusal(&text, &[
            "`203.0.113.7` is not a loopback, private or link-local address",
        ]);
    }

    /// An endpoint written as a link-local address, of either family, passes the
    /// check without a lookup: the request is signed and pinned to that address.
    /// No connection is made, since signing only checks and pins.
    #[test]
    fn a_link_local_address_is_signed_and_pinned() {
        for (endpoint, address) in [
            ("http://169.254.10.20:9000", "169.254.10.20"),
            ("http://[fe80::1]:9000", "fe80::1"),
        ] {
            let (host, port, addresses) = signing(endpoint, failing).unwrap();
            assert_eq!(host, address);
            assert_eq!(port, 9000);
            assert_eq!(addresses, at_port(&ips(&[address]), 9000));
        }
    }

    /// How many times [`local_with_link_local`] was asked.
    static LOCAL_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

    /// A lookup that finds loopback, private and link-local addresses of both
    /// families, and counts the times it is asked; only
    /// [`a_host_name_with_link_local_addresses_passes`] uses it.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn local_with_link_local(_name: &str) -> io::Result<Vec<IpAddr>> {
        LOCAL_LOOKUPS.fetch_add(1, Ordering::SeqCst);
        Ok(ips(&["127.0.0.1", "169.254.1.1", "fe80::1", "10.0.0.5"]))
    }

    /// A host name whose addresses are all accepted, link-local ones among them,
    /// passes after one lookup, and the connection is pinned to exactly the checked
    /// addresses.
    #[test]
    fn a_host_name_with_link_local_addresses_passes() {
        let (host, port, addresses) =
            signing("http://store.invalid:9000", local_with_link_local).unwrap();
        assert_eq!(LOCAL_LOOKUPS.load(Ordering::SeqCst), 1);
        assert_eq!(host, "store.invalid");
        assert_eq!(port, 9000);
        assert_eq!(
            addresses,
            at_port(
                &ips(&["127.0.0.1", "169.254.1.1", "fe80::1", "10.0.0.5"]),
                9000
            )
        );
    }

    /// A lookup that finds a carrier-grade NAT address among accepted ones.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn carrier_grade_nat_between(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["10.0.0.5", "100.64.0.1", "169.254.1.1"]))
    }

    /// A lookup that finds a globally routed address among accepted ones.
    #[allow(clippy::unnecessary_wraps, reason = "a lookup's signature")]
    fn global_between(_name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(ips(&["fe80::1", "2001:4860:4860::8888", "10.0.0.5"]))
    }

    /// One refused address among accepted ones, carrier-grade NAT or globally
    /// routed, refuses a host name with the usage error that names the host and
    /// that address; an IP literal in carrier-grade NAT or globally routed is
    /// refused as written, without a lookup.
    #[test]
    fn carrier_grade_nat_and_global_addresses_are_refused() {
        let lookups: [(Lookup, &str); 2] = [
            (carrier_grade_nat_between, "100.64.0.1"),
            (global_between, "2001:4860:4860::8888"),
        ];
        for (lookup, address) in lookups {
            let (problem, text) = signing("http://store.invalid:9000", lookup).unwrap_err();
            assert!(matches!(problem, FetchProblem::Usage(_)), "{text}");
            states_the_refusal(&text, &[&format!(
                "`store.invalid` resolves to `{address}`, which is not a loopback, private or \
                 link-local address"
            )]);
        }
        for (endpoint, address) in [
            ("http://100.64.0.1:9000", "100.64.0.1"),
            ("http://8.8.8.8:9000", "8.8.8.8"),
        ] {
            let (problem, text) = signing(endpoint, failing).unwrap_err();
            assert!(matches!(problem, FetchProblem::Usage(_)), "{text}");
            states_the_refusal(&text, &[&format!(
                "`{address}` is not a loopback, private or link-local address"
            )]);
        }
    }

    /// A proxy that would carry the request to an `http` endpoint refuses the
    /// signed request, whatever the endpoint's address, with the error that names
    /// `no_proxy`; with the host in `no_proxy`, it is signed.
    #[test]
    fn a_proxy_refuses_a_signed_http_request() {
        let base = [
            ("AWS_ACCESS_KEY_ID", "access"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("AWS_ENDPOINT_URL_S3", "http://127.0.0.1:9000"),
        ];
        let source = Source::parse("s3://bucket/key").unwrap();
        let outcome = |extra: &[(&str, &str)]| {
            let mut pairs = base.to_vec();
            pairs.extend_from_slice(extra);
            let fetcher = S3Fetcher::new(&environment(&pairs));
            let address = fetcher.address(&source, "bucket", "key", "").unwrap();
            fetcher
                .signing(&source, &address)
                .map(|signing| signing.is_some())
                .map_err(|error| error.to_string())
        };
        for name in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
            let text = outcome(&[(name, "http://proxy.invalid:3128")]).unwrap_err();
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
        assert_eq!(
            outcome(&[
                ("http_proxy", "http://proxy.invalid:3128"),
                ("no_proxy", "127.0.0.1")
            ]),
            Ok(true)
        );
        // A proxy for `https` only does not carry an `http` request.
        assert_eq!(
            outcome(&[("https_proxy", "http://proxy.invalid:3128")]),
            Ok(true)
        );
    }

    /// The region is `AWS_REGION`, then `AWS_DEFAULT_REGION`, else `us-east-1`.
    #[test]
    fn the_region_follows_its_order() {
        let region = |pairs: &[(&str, &str)]| Region::new(&environment(pairs)).name;
        assert_eq!(region(&[]), "us-east-1");
        assert_eq!(region(&[("AWS_DEFAULT_REGION", "eu-west-1")]), "eu-west-1");
        assert_eq!(
            region(&[
                ("AWS_REGION", "ap-south-1"),
                ("AWS_DEFAULT_REGION", "eu-west-1")
            ]),
            "ap-south-1"
        );
        assert_eq!(
            region(&[("AWS_REGION", " "), ("AWS_DEFAULT_REGION", "eu-west-1")]),
            "eu-west-1"
        );
    }

    /// Without an endpoint, a bucket that is a DNS label is addressed in the host
    /// of the region's AWS endpoint, any other bucket in its path, and a `cn-`
    /// region has its own domain.
    #[test]
    fn the_aws_endpoint_follows_the_region() {
        assert_eq!(
            address(&[], "s3://my-bucket/dir/a%20b.txt"),
            (
                "https://my-bucket.s3.us-east-1.amazonaws.com/dir/a%20b.txt".to_owned(),
                "my-bucket.s3.us-east-1.amazonaws.com".to_owned()
            )
        );
        assert_eq!(
            address(&[("AWS_REGION", "eu-west-1")], "s3://my.bucket/key"),
            (
                "https://s3.eu-west-1.amazonaws.com/my.bucket/key".to_owned(),
                "s3.eu-west-1.amazonaws.com".to_owned()
            )
        );
        assert_eq!(
            address(&[("AWS_REGION", "cn-north-1")], "s3://bucket/key").0,
            "https://bucket.s3.cn-north-1.amazonaws.com.cn/key"
        );
    }

    /// A custom endpoint is `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`, and is
    /// addressed path-style, after the endpoint's own path; the port is in the
    /// `host` header when it is not the scheme's default.
    #[test]
    fn a_custom_endpoint_is_path_style() {
        assert_eq!(
            address(
                &[
                    ("AWS_ENDPOINT_URL_S3", "http://first:9000/"),
                    ("AWS_ENDPOINT_URL", "http://second:9000")
                ],
                "s3://bucket/key"
            ),
            (
                "http://first:9000/bucket/key".to_owned(),
                "first:9000".to_owned()
            )
        );
        assert_eq!(
            address(
                &[("AWS_ENDPOINT_URL", "https://Store.Example:443/s3")],
                "s3://bucket/dir/"
            ),
            (
                "https://store.example/s3/bucket/dir/".to_owned(),
                "store.example".to_owned()
            )
        );
        for written in [
            "ftp://host",
            "https://user:secret@host",
            "https://host/?a=1",
            "https://host/#x",
        ] {
            assert!(
                matches!(
                    Endpoint::new(&environment(&[("AWS_ENDPOINT_URL_S3", written)])),
                    Endpoint::Invalid {
                        from: "AWS_ENDPOINT_URL_S3"
                    }
                ),
                "{written}"
            );
        }
    }

    /// Bucket names with a `.`, an `_`, or of the wrong length are not DNS labels.
    #[test]
    fn dns_labels() {
        assert!(is_dns_label("my-bucket"));
        assert!(is_dns_label("abc"));
        assert!(!is_dns_label("ab"));
        assert!(!is_dns_label("my.bucket"));
        assert!(!is_dns_label("my_bucket"));
        assert!(!is_dns_label("-bucket"));
    }

    /// The query is sorted by name, with every value encoded and `/` escaped.
    #[test]
    fn queries_are_canonical() {
        assert_eq!(
            canonical_query(&[
                ("prefix", "a b/c"),
                ("list-type", "2"),
                ("continuation-token", "x+y=")
            ]),
            "continuation-token=x%2By%3D&list-type=2&prefix=a%20b%2Fc"
        );
    }

    /// `encoding-type=url` keys decode `+` as a space and `%XX` as a byte.
    #[test]
    fn listed_keys_are_decoded() {
        assert_eq!(form_decode("a+b%2Bc%2F%C3%A9").as_deref(), Some("a b+c/é"));
        assert_eq!(form_decode("bad%2"), None);
        assert_eq!(form_decode("bad%zz"), None);
        let page = read_page(
            "<ListBucketResult><EncodingType>url</EncodingType><Contents><Key>p/a+b</Key>\
             <ETag>\"e\"</ETag><Size>4</Size></Contents><IsTruncated>true</IsTruncated>\
             <NextContinuationToken>t</NextContinuationToken></ListBucketResult>",
            "p/",
        )
        .unwrap();
        assert_eq!(page.objects.len(), 1);
        assert_eq!(page.objects[0].key, "p/a b");
        assert_eq!(page.next.as_deref(), Some("t"));
        assert!(
            read_page(
                "<ListBucketResult><Contents><Key>q/a</Key><ETag>e</ETag><Size>1</Size>\
                 </Contents></ListBucketResult>",
                "p/"
            )
            .is_none()
        );
        assert!(
            read_page(
                "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
                "p/"
            )
            .is_none()
        );
    }

    /// The listing digest changes with a path, an `ETag` or a size, and only then.
    #[test]
    fn the_digest_follows_paths_etags_and_sizes() {
        let entry = |path: &str, id: &str, size: u64| {
            Entry {
                path: path.to_owned(),
                id: id.to_owned(),
                size: Some(size),
                executable: false,
                kind: EntryKind::File,
            }
        };
        let base = listing_digest(&[entry("a", "\"1\"", 1), entry("b", "\"2\"", 2)]);
        assert!(base.starts_with("blake3:"));
        assert_eq!(
            base,
            listing_digest(&[entry("a", "\"1\"", 1), entry("b", "\"2\"", 2)])
        );
        for changed in [
            [entry("a", "\"1\"", 1), entry("c", "\"2\"", 2)],
            [entry("a", "\"1\"", 1), entry("b", "\"3\"", 2)],
            [entry("a", "\"1\"", 1), entry("b", "\"2\"", 3)],
        ] {
            assert_ne!(base, listing_digest(&changed));
        }
    }
}
