// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz fetchers that reach the network.
//!
//! `kizz-fetch` holds the fetcher contract; this crate holds the fetchers that
//! implement it over the network ("Credentials and transport" in
//! `architecture.md`). Only the `kizz` binary depends on it: it builds the scheme
//! registry from these fetchers and gives it to the engine.
//!
//! * [`HttpFetcher`] serves `https` and `http` URLs: a conditional request is the cheap
//!   check, a body is streamed to the sink, redirects are followed (at most
//!   [`MAX_REDIRECTS`], never from `https` to `http`), proxies and the trust store come
//!   from the caller environment, and [`CONNECT_TIMEOUT`] and [`INACTIVITY_TIMEOUT`]
//!   bound a transfer.
//! * [`GithubFetcher`] serves `github` URLs through the GitHub REST API: the commits
//!   endpoint resolves the `ref` to a commit, a conditional request is the cheap check,
//!   and the contents endpoint gives the file at that commit. It sends its requests
//!   through the transport of the HTTP fetcher, with the token of [`GITHUB_TOKEN`] or
//!   [`GH_TOKEN`], to [`GITHUB_API`] or the URL that [`KIZZ_GITHUB_API`] names.
//! * [`GitFetcher`] serves `git+https` URLs (and their alias `git`), `git+ssh` URLs and
//!   `git+file` URLs through the `git` binary on the caller's [`PATH`], an untraced
//!   helper that runs in a new session with no controlling terminal, with
//!   `GIT_TERMINAL_PROMPT=0` and standard input from `/dev/null`, so that neither git nor
//!   ssh can prompt; kizz sets neither `GIT_SSH_COMMAND` nor `GIT_SSH`, and the caller's
//!   own ssh settings pass through. Each remote has one bare, partial repository in the
//!   directory that the fetcher is given, `<cache>/fetch/git`: `git ls-remote` is the
//!   cheap check, listing a tree transfers no blob, and only the blobs of the file or
//!   entries asked for that the repository lacks are fetched.
//! * [`S3Fetcher`] serves `s3` URLs: one object, or every object under a prefix, listed
//!   with `ListObjectsV2`. Requests are anonymous without [`AWS_ACCESS_KEY_ID`], and
//!   otherwise signed with AWS Signature Version 4 with [`AWS_ACCESS_KEY_ID`],
//!   [`AWS_SECRET_ACCESS_KEY`] and [`AWS_SESSION_TOKEN`], over `https`, or over `http`
//!   only straight to an address of the local network address space: loopback
//!   (`127.0.0.0/8`, `::1`), private IPv4 (`10.0.0.0/8`, `172.16.0.0/12`,
//!   `192.168.0.0/16`), IPv6 unique local (`fc00::/7`) or link-local (`169.254.0.0/16`,
//!   `fe80::/10`), with an IPv4-mapped IPv6 address judged by its IPv4 address; every
//!   other address, carrier-grade NAT `100.64.0.0/10` included, is refused. The region is
//!   [`AWS_REGION`], then [`AWS_DEFAULT_REGION`], else [`DEFAULT_REGION`], and the
//!   endpoint [`AWS_ENDPOINT_URL_S3`], then [`AWS_ENDPOINT_URL`], else the AWS endpoint
//!   of the region. It sends its requests through the transport of the HTTP fetcher.
//!
//! A fetcher is built from the caller environment, a map that the binary collects
//! once; it never reads the process environment itself. [`VARIABLES`] names what the
//! fetchers read there.
//!
//! Threads: the fetchers start no thread. The HTTP client, `ureq`, runs on the
//! calling thread; this crate gives it its own name resolver, which looks names up
//! on the calling thread (the resolver of `ureq` starts a thread for each lookup
//! that has a time limit), and its own connector, which connects without blocking
//! and waits for input in short slices, so that the request's cancellation ends a
//! transfer within a fraction of a second. The git fetcher reads the output of its
//! helper on the calling thread too, waiting for it in short slices.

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
