// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The HTTP fetcher starts no thread: while it resolves `localhost`, connects,
//! shakes hands over TLS and transfers, no thread is started in the process, not
//! even one that ends before the operation does, so neither the HTTP client nor its
//! name resolver starts one ("Kizz never panics", "Credentials and transport").
//!
//! Two witnesses watch each operation:
//!
//! * This executable defines `pthread_create` itself, which counts every call and
//!   forwards it to the C library's (found with `dlsym(RTLD_NEXT, ...)`). The linker
//!   binds the standard library's calls, and so every `std::thread::spawn` and
//!   `std::thread::Builder::spawn` in the process, to this definition, so a thread
//!   started during an operation is counted however soon it ends. A negative control in
//!   the same test proves that the count sees a short-lived thread, and the very thread
//!   that the rule is about: `ureq`'s own resolver, which looks a name up on a thread of
//!   its own when the lookup has a time limit.
//! * The number of threads of the process, from `/proc/self/task`, when each request
//!   reaches its server (after the lookup and the connection), at each write of the body,
//!   and after.
//!
//! This is a test executable of its own, with one test, so no other test starts a
//! thread while it runs. The loopback servers' threads start before the counts are
//! taken.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::unwrap_used,
    reason = "test code: the tests assert, start threads, lock and unwrap"
)]

mod support;

use std::{
    ffi::{c_int, c_void},
    fs, io, mem,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use kizz_fetch::{Fetcher, Resolution, Resolved, Source};
use kizz_fetch_net::HttpFetcher;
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

/// The number of threads of this process, from `/proc/self/task`.
fn threads() -> usize {
    fs::read_dir("/proc/self/task").unwrap().count()
}

/// A sink that counts the threads of the process at each write.
struct Counting {
    /// The count at each write.
    counts: Vec<usize>,
}

impl io::Write for Counting {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.counts.push(threads());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Checks and downloads over plain HTTP and TLS, by the host name `localhost`,
/// start no thread, short-lived ones included, and leave the number of threads as
/// it was: when each request reaches its server (after the lookup and the
/// connection), at each write of the body, and after. The negative controls first
/// show that a thread started and ended inside the window, and the lookup thread of
/// `ureq`'s own resolver, are counted.
#[test]
fn the_fetcher_starts_no_thread() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let plain_seen = Arc::clone(&seen);
    let plain = Server::http(move |_: &Recorded| {
        plain_seen.lock().unwrap().push(threads());
        Reply::new(200, vec![7_u8; 300_000]).header("ETag", "\"plain\"")
    });
    let secure_seen = Arc::clone(&seen);
    let secure = Server::https(move |_: &Recorded| {
        secure_seen.lock().unwrap().push(threads());
        Reply::new(200, vec![9_u8; 300_000])
    });
    let baseline = threads();

    // Negative control 1: a thread that starts and ends inside the window.
    let ((), started) = started_during(|| thread::spawn(|| {}).join().unwrap());
    assert_eq!(started, 1, "a short-lived thread is counted");

    // Negative control 2: `ureq`'s own resolver, with a time limit on the lookup,
    // looks `localhost` up on a thread of its own, which ends with the lookup.
    let agent = ureq::Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(10)))
        .build()
        .new_agent();
    let (body, started) = started_during(|| {
        agent
            .get(plain.url("/control"))
            .call()
            .unwrap()
            .into_body()
            .read_to_vec()
            .unwrap()
    });
    assert_eq!(body.len(), 300_000);
    assert!(
        started >= 1,
        "the lookup thread of ureq's resolver is counted"
    );
    drop(agent);
    let controls = seen.lock().unwrap().len();

    // The controls' threads end soon after their work; wait until they are gone.
    let deadline = Instant::now().checked_add(Duration::from_secs(10)).unwrap();
    while threads() != baseline && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let fetcher = HttpFetcher::new(&trusting(&[]));
    let before = threads();
    assert_eq!(before, baseline, "the controls' threads ended");
    for url in [plain.url("/file"), secure.url("/file")] {
        let source = Source::parse(&url).unwrap();
        let (resolution, started) =
            started_during(|| fetcher.resolve(&source, None, &request()).unwrap());
        assert_eq!(started, 0, "{url}: resolve started a thread");
        let Resolution::Changed(resolved) = resolution else {
            panic!("{url} answered unchanged");
        };
        let at: Resolved = resolved;
        let mut sink = Counting { counts: Vec::new() };
        let (_info, started) =
            started_during(|| fetcher.get(&source, &at, &request(), &mut sink).unwrap());
        assert_eq!(started, 0, "{url}: get started a thread");
        assert!(sink.counts.len() > 1, "{url}: the body came in parts");
        assert!(
            sink.counts.iter().all(|&count| count == before),
            "{url}: {:?}",
            sink.counts
        );
    }
    let at_servers: Vec<usize> = seen
        .lock()
        .unwrap()
        .iter()
        .skip(controls)
        .copied()
        .collect();
    assert_eq!(at_servers.len(), 4);
    assert!(
        at_servers.iter().all(|&count| count == before),
        "{at_servers:?}"
    );
    assert_eq!(threads(), before);
}
