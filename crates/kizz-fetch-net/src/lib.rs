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
//! transfer within a fraction of a second.

mod github;
mod http;

pub use github::{
    GH_TOKEN, GITHUB_API, GITHUB_TOKEN, GithubFetcher, KIZZ_GITHUB_API, RAW_MEDIA_TYPE,
    SHA_MEDIA_TYPE,
};
pub use http::{
    ALL_PROXY, ALL_PROXY_LOWER, BUFFER_SIZE, CONNECT_TIMEOUT, HTTP_PROXY, HTTP_PROXY_LOWER,
    HTTPS_PROXY, HTTPS_PROXY_LOWER, HttpFetcher, INACTIVITY_TIMEOUT, MAX_REDIRECTS, NO_PROXY,
    NO_PROXY_LOWER, SSL_CERT_DIR, SSL_CERT_FILE, Timeouts,
};

/// The names that the fetchers read in the caller environment that they are
/// built from: the proxies and the trusted certificates of the HTTP transport,
/// and the GitHub fetcher's token and API.
pub const VARIABLES: [&str; 13] = [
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
];
