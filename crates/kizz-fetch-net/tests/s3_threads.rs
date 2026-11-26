// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The S3 fetcher starts no thread: while it checks, lists and downloads, signed
//! over TLS, anonymous over plain HTTP, and signed over plain HTTP to `localhost`
//! (whose addresses the fetcher looks up and checks before it connects), no thread
//! is started in the process, not even one that ends before the operation does
//! ("Credentials and transport").
//!
//! As in `threads.rs`, this executable defines `pthread_create` itself, which counts
//! every call and forwards it to the C library's, so a thread started during an
//! operation is counted however soon it ends; a negative control proves that the
//! count sees a short-lived thread. This is a test executable of its own, with one
//! test, so no other test starts a thread while it runs. The loopback servers'
//! threads start before the counts are taken.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::unwrap_used,
    reason = "test code: the tests assert, start threads, lock and unwrap"
)]

mod support;

use std::{
    ffi::{c_int, c_void},
    mem,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use kizz_fetch::{Fetcher, Resolution, Source};
use kizz_fetch_net::S3Fetcher;
use support::{Recorded, Reply, Server, request, trusting};

/// The number of calls to `pthread_create` in this process so far.
static STARTED: AtomicUsize = AtomicUsize::new(0);

/// The type of `pthread_create`.
type Create = unsafe extern "C" fn(
    *mut libc::pthread_t,
    *const libc::pthread_attr_t,
    extern "C" fn(*mut c_void) -> *mut c_void,
    *mut c_void,
) -> c_int;

/// Counts a thread start, then starts the thread with the C library's
/// `pthread_create`: the next definition after this executable's. Answers
/// `EAGAIN`, as `pthread_create` does when it cannot start a thread, when that
/// definition cannot be found.
///
/// # Safety
///
/// The arguments are those of `pthread_create`, passed through unchanged.
#[unsafe(no_mangle)]
unsafe extern "C" fn pthread_create(
    thread: *mut libc::pthread_t,
    attributes: *const libc::pthread_attr_t,
    start: extern "C" fn(*mut c_void) -> *mut c_void,
    argument: *mut c_void,
) -> c_int {
    STARTED.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the name is a C string, and `RTLD_NEXT` asks for the definition that
    // follows this executable's in the search order.
    let next = unsafe { libc::dlsym(libc::RTLD_NEXT, c"pthread_create".as_ptr()) };
    if next.is_null() {
        return libc::EAGAIN;
    }
    // SAFETY: the symbol `pthread_create` of the C library is a function of the
    // type `Create`.
    let next = unsafe { mem::transmute::<*mut c_void, Create>(next) };
    // SAFETY: the caller's arguments, which are those of `pthread_create`.
    unsafe { next(thread, attributes, start, argument) }
}

/// The value of `work`, and the number of threads started while it ran.
fn started_during<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = STARTED.load(Ordering::SeqCst);
    let value = work();
    let after = STARTED.load(Ordering::SeqCst);
    (value, after.checked_sub(before).unwrap())
}

/// The answer of a fake S3 that holds the one object `dir/file.txt`: its listing
/// for a `ListObjectsV2` request, and the object for any other.
fn answer(recorded: &Recorded) -> Reply {
    if recorded.target().contains("list-type=2") {
        Reply::new(
            200,
            "<ListBucketResult><Contents><Key>dir/file.txt</Key><ETag>&quot;e&quot;</ETag>\
             <Size>300000</Size></Contents><IsTruncated>false</IsTruncated></ListBucketResult>",
        )
    } else {
        Reply::new(200, vec![7_u8; 300_000]).header("ETag", "\"e\"")
    }
}

/// Checks, listings and downloads, anonymous over plain HTTP, signed over TLS and
/// signed over plain HTTP to `localhost`, start no thread, short-lived ones
/// included. The negative control first shows that a thread started and ended
/// inside the window is counted.
#[test]
fn the_s3_fetcher_starts_no_thread() {
    let plain = Server::http(answer);
    let secure = Server::https(answer);

    let ((), started) = started_during(|| thread::spawn(|| {}).join().unwrap());
    assert_eq!(started, 1, "a short-lived thread is counted");

    let plain_endpoint = plain.url("");
    let secure_endpoint = secure.url("");
    let fetchers = [
        S3Fetcher::new(&trusting(&[("AWS_ENDPOINT_URL_S3", &plain_endpoint)])),
        S3Fetcher::new(&trusting(&[
            ("AWS_ENDPOINT_URL_S3", &secure_endpoint),
            ("AWS_ACCESS_KEY_ID", "threads-access-key"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ])),
        S3Fetcher::new(&trusting(&[
            ("AWS_ENDPOINT_URL_S3", &plain_endpoint),
            ("AWS_ACCESS_KEY_ID", "threads-access-key"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ])),
    ];
    let file = Source::parse("s3://bucket/dir/file.txt").unwrap();
    let tree = Source::parse("s3://bucket/dir/").unwrap();
    for fetcher in &fetchers {
        let (resolution, started) =
            started_during(|| fetcher.resolve(&file, None, &request()).unwrap());
        assert_eq!(started, 0, "{fetcher:?}: resolve started a thread");
        let Resolution::Changed(at) = resolution else {
            panic!("{fetcher:?}: the file answered unchanged");
        };
        let mut sink = Vec::new();
        let (_info, started) =
            started_during(|| fetcher.get(&file, &at, &request(), &mut sink).unwrap());
        assert_eq!(started, 0, "{fetcher:?}: get started a thread");
        assert_eq!(sink.len(), 300_000);

        let (resolution, started) =
            started_during(|| fetcher.resolve(&tree, None, &request()).unwrap());
        assert_eq!(started, 0, "{fetcher:?}: resolving a tree started a thread");
        let Resolution::Changed(at) = resolution else {
            panic!("{fetcher:?}: the tree answered unchanged");
        };
        let (entries, started) = started_during(|| fetcher.list(&tree, &at, &request()).unwrap());
        assert_eq!(started, 0, "{fetcher:?}: list started a thread");
        let entry = entries.first().unwrap();
        let mut sink = Vec::new();
        let ((), started) = started_during(|| {
            fetcher
                .get_entry(&tree, &at, entry, &request(), &mut sink)
                .unwrap();
        });
        assert_eq!(started, 0, "{fetcher:?}: get_entry started a thread");
        assert_eq!(sink.len(), 300_000);
    }
    let plain_requests = plain.requests();
    assert_eq!(plain_requests.len(), 10);
    for (index, recorded) in plain_requests.iter().enumerate() {
        assert_eq!(
            recorded.header("authorization").is_some(),
            index >= 5,
            "{recorded:?}"
        );
    }
    assert_eq!(secure.requests().len(), 5);
    for recorded in secure.requests() {
        assert!(recorded.header("authorization").is_some());
    }
}
