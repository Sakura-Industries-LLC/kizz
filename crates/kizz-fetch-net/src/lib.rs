// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Network-backed implementations of [`kizz_fetch::Fetcher`].
//!
//! Only the `kizz` binary depends on this crate to assemble the scheme
//! [`kizz_fetch::Registry`] passed to the engine (see "Credentials and
//! transport" in `architecture.md`).
//!
//! * [`HttpFetcher`] — serves `https://` and `http://` URLs with conditional requests,
//!   streaming downloads, redirect limits ([`MAX_REDIRECTS`], never downgrading `https`
//!   to `http`), caller-environment proxies and CA bundles, and [`CONNECT_TIMEOUT`] /
//!   [`INACTIVITY_TIMEOUT`] bounds.
//! * [`GithubFetcher`] — serves `github://` URLs via the GitHub REST API, authenticating
//!   with [`GITHUB_TOKEN`] or [`GH_TOKEN`] against [`GITHUB_API`] or [`KIZZ_GITHUB_API`].
//! * [`GitFetcher`] — serves `git+https://` (and `git://`), `git+ssh://`, and `git+file://`
//!   URLs via the `git` binary on [`PATH`], running without a controlling terminal
//!   (`GIT_TERMINAL_PROMPT=0`) while preserving the caller's SSH configuration. Maintains
//!   one bare, partial repository per remote under `<cache>/fetch/git`, downloading only
//!   requested blobs.
//! * [`S3Fetcher`] — serves `s3://` objects and prefixes (`ListObjectsV2`) with
//!   anonymous requests or AWS Signature Version 4 static credentials
//!   ([`AWS_ACCESS_KEY_ID`], [`AWS_SECRET_ACCESS_KEY`], [`AWS_SESSION_TOKEN`]).
//!   Signed `http://` requests are permitted only to loopback, RFC 1918 private,
//!   ULA, or link-local addresses (rejecting CGNAT `100.64.0.0/10` and proxies).
//!
//! Fetchers read only from the caller-environment map collected once by the
//! binary (listed in [`VARIABLES`]) and do not spawn background threads:
//! HTTP transfers use a custom synchronous resolver and non-blocking connector
//! on the calling thread so cancellations take effect promptly.

mod git;
mod github;
mod http;
mod s3;

pub use git::{GitFetcher, PATH};
pub use github::{
    GH_TOKEN, GITHUB_API, GITHUB_TOKEN, GithubFetcher, KIZZ_GITHUB_API, RAW_MEDIA_TYPE,
    SHA_MEDIA_TYPE,
};
pub use http::{
    ALL_PROXY, ALL_PROXY_LOWER, BUFFER_SIZE, CONNECT_TIMEOUT, HTTP_PROXY, HTTP_PROXY_LOWER,
    HTTPS_PROXY, HTTPS_PROXY_LOWER, HttpFetcher, INACTIVITY_TIMEOUT, MAX_REDIRECTS, NO_PROXY,
    NO_PROXY_LOWER, SSL_CERT_DIR, SSL_CERT_FILE, Timeouts,
};
pub use s3::{
    AWS_ACCESS_KEY_ID, AWS_DEFAULT_REGION, AWS_ENDPOINT_URL, AWS_ENDPOINT_URL_S3, AWS_REGION,
    AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, DEFAULT_REGION, S3Fetcher,
};

/// The names that the fetchers read in the caller environment that they are
/// built from: the proxies and the trusted certificates of the HTTP transport,
/// the GitHub fetcher's token and API, where the git fetcher finds `git`, and the
/// S3 fetcher's keys, region and endpoint. The git helper gets the whole caller
/// environment besides.
pub const VARIABLES: [&str; 21] = [
    HTTPS_PROXY_LOWER,
    HTTPS_PROXY,
    HTTP_PROXY_LOWER,
    HTTP_PROXY,
    ALL_PROXY_LOWER,
    ALL_PROXY,
    NO_PROXY_LOWER,
    NO_PROXY,
    SSL_CERT_FILE,
    SSL_CERT_DIR,
    GITHUB_TOKEN,
    GH_TOKEN,
    KIZZ_GITHUB_API,
    PATH,
    AWS_ACCESS_KEY_ID,
    AWS_SECRET_ACCESS_KEY,
    AWS_SESSION_TOKEN,
    AWS_REGION,
    AWS_DEFAULT_REGION,
    AWS_ENDPOINT_URL_S3,
    AWS_ENDPOINT_URL,
];
