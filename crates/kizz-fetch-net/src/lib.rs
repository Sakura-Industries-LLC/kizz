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
//!
//! A fetcher is built from the caller environment, a map that the binary collects
//! once; it never reads the process environment itself. [`VARIABLES`] names what it
//! reads there.
//!
//! Threads: the fetchers start no thread. The HTTP client, `ureq`, runs on the
//! calling thread; this crate gives it its own name resolver, which looks names up
//! on the calling thread (the resolver of `ureq` starts a thread for each lookup
//! that has a time limit), and its own connector, which connects without blocking
//! and waits for input in short slices, so that the request's cancellation ends a
//! transfer within a fraction of a second.

mod http;

pub use http::{
    ALL_PROXY, ALL_PROXY_LOWER, BUFFER_SIZE, CONNECT_TIMEOUT, HTTP_PROXY, HTTP_PROXY_LOWER,
    HTTPS_PROXY, HTTPS_PROXY_LOWER, HttpFetcher, INACTIVITY_TIMEOUT, MAX_REDIRECTS, NO_PROXY,
    NO_PROXY_LOWER, SSL_CERT_DIR, SSL_CERT_FILE, Timeouts, VARIABLES,
};
