// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The git fetcher starts no thread to run its helper or to read the helper's
//! output: while it checks, lists and reads a tree and a file of a local
//! repository through a `git+file` URL, no thread is started in the process, not
//! even one that ends before the operation does.
//!
//! This executable defines `pthread_create` itself, which counts every call and
//! forwards it to the C library's (found with `dlsym(RTLD_NEXT, ...)`), so every
//! thread that the process starts, through the standard library or otherwise, is
//! counted. A negative control proves that the count sees a short-lived thread.
//!
//! This is a test executable of its own, with one test, so no other test starts a
//! thread while it runs.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: the tests assert, start a thread and unwrap"
)]

use std::{
    collections::BTreeMap,
    ffi::{c_int, c_void},
    fs, mem,
    path::Path,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use kizz_fetch::{BatchSink, Cancellation, Entry, Fetcher, Request, Resolution, Source};
use kizz_fetch_net::GitFetcher;
use tempfile::TempDir;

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

/// The environment of every child process: the test's `PATH`, a home of its own,
/// and no system configuration.
fn environment(home: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
        ("HOME".to_owned(), home.display().to_string()),
        ("XDG_CONFIG_HOME".to_owned(), home.display().to_string()),
        ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
        ("GIT_AUTHOR_NAME".to_owned(), "Kizz Test".to_owned()),
        (
            "GIT_AUTHOR_EMAIL".to_owned(),
            "test@kizz.invalid".to_owned(),
        ),
        ("GIT_COMMITTER_NAME".to_owned(), "Kizz Test".to_owned()),
        (
            "GIT_COMMITTER_EMAIL".to_owned(),
            "test@kizz.invalid".to_owned(),
        ),
    ])
}

/// Run `git` with `arguments` in `directory`, with an explicit environment.
fn git(
    directory: &Path,
    home: &Path,
    arguments: &[&str],
) {
    let status = Command::new("git")
        .args(arguments)
        .env_clear()
        .envs(environment(home))
        .current_dir(directory)
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

/// A batch sink that drops what it is given.
struct Discard;

impl BatchSink for Discard {
    fn start(
        &mut self,
        _entry: &Entry,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn write(
        &mut self,
        _entry: &Entry,
        _bytes: &[u8],
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn finish(
        &mut self,
        _entry: &Entry,
    ) -> std::io::Result<()> {
        Ok(())
    }
}

/// Checking, listing and reading a tree and a file start no thread, short-lived
/// ones included; the negative control shows that a short-lived thread is
/// counted.
#[test]
fn the_git_fetcher_starts_no_thread() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let upstream = temp.path().join("upstream");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(upstream.join("docs")).unwrap();
    git(&upstream, &home, &[
        "init",
        "--quiet",
        "--initial-branch=main",
    ]);
    git(&upstream, &home, &[
        "config",
        "uploadpack.allowFilter",
        "true",
    ]);
    fs::write(upstream.join("docs/a.md"), "a\n").unwrap();
    fs::write(upstream.join("docs/b.md"), "b\n").unwrap();
    git(&upstream, &home, &["add", "--all"]);
    git(&upstream, &home, &["commit", "--quiet", "-m", "first"]);

    let ((), started) = started_during(|| thread::spawn(|| {}).join().unwrap());
    assert_eq!(started, 1, "a short-lived thread is counted");

    let fetcher = GitFetcher::new(&environment(&home), temp.path().join("cache/fetch/git"));
    let request = Request::new(Cancellation::new());
    let tree = Source::parse(&format!(
        "git+file://{}//docs/?ref=main",
        upstream.display()
    ))
    .unwrap();
    let file = Source::parse(&format!(
        "git+file://{}//docs/a.md?ref=main",
        upstream.display()
    ))
    .unwrap();
    let (resolution, started) = started_during(|| fetcher.resolve(&tree, None, &request).unwrap());
    assert_eq!(started, 0, "resolve started a thread");
    let Resolution::Changed(at) = resolution else {
        panic!("the tree answered unchanged");
    };
    let (entries, started) = started_during(|| fetcher.list(&tree, &at, &request).unwrap());
    assert_eq!(started, 0, "list started a thread");
    assert_eq!(entries.len(), 2);
    let ((), started) = started_during(|| {
        fetcher
            .get_batch(&tree, &at, &entries, &request, &mut Discard)
            .unwrap();
    });
    assert_eq!(started, 0, "get_batch started a thread");
    let (resolution, started) = started_during(|| fetcher.resolve(&file, None, &request).unwrap());
    assert_eq!(started, 0, "resolve of a file started a thread");
    let Resolution::Changed(at_file) = resolution else {
        panic!("the file answered unchanged");
    };
    let mut content = Vec::new();
    let (_info, started) = started_during(|| {
        fetcher
            .get(&file, &at_file, &request, &mut content)
            .unwrap()
    });
    assert_eq!(started, 0, "get started a thread");
    assert_eq!(content, b"a\n");
}
