// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fetch cache of a build, with the fake fetcher of `kizz-fetch` and a store in
//! a temporary cache.
//!
//! Each test opens a store in a temporary cache directory and builds engines, one
//! per build, whose registry serves every scheme with one fake fetcher and whose
//! wall clock the test sets. The fake's call log is the proof that a check was or
//! was not made. No test opens a socket.

#![allow(clippy::disallowed_macros, reason = "test code: the tests assert")]

use std::{
    error::Error,
    io::{self, Read as _},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_core::{
    Decision, Engine, FetchCacheError, FetchOptions, Fetched, UpdateOutcome, WallClock, WorkerPool,
};
use kizz_fetch::{
    Cancellation, ErrorClass, FetchError, FetchProblem, Fetcher, FileInfo, OnFailure, Registry,
    Request, Resolution, Resolved, Scheme, Source, Validator, ValidatorKind,
    fake::{CHUNK_SIZE, Call, FakeEntry, FakeFetcher, Operation},
};
use kizz_store::{
    ContentHashes, RelativePath, Sha256Hash, SourceContent, SourceKey, SourceRecord, Store,
    TreeEntryKind,
};
use kizz_trace::{
    EchoSink, ExtendedAttributes, MachineState, OutputStream, RunRequest, RunResult, TraceError,
    Tracer,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The time of the first build of each test, in seconds since the Unix epoch.
const START: u64 = 1_800_000_000;

/// A tracer that runs nothing: these tests run no command.
struct NoTracer;

impl Tracer for NoTracer {
    fn run(
        &self,
        _request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Err(TraceError::Tracer {
            message: "these tests run no command".to_owned(),
            source: None,
        })
    }

    fn extended_attributes(
        &self,
        _path: &Path,
        _follow: bool,
    ) -> io::Result<ExtendedAttributes> {
        Ok(ExtendedAttributes::new())
    }

    fn machine_state(
        &self,
        _cwd: &Path,
    ) -> MachineState {
        MachineState::default()
    }
}

/// Echoes nothing.
struct NoEcho;

impl EchoSink for NoEcho {
    fn echo(
        &self,
        _stream: OutputStream,
        _bytes: &[u8],
    ) -> io::Result<()> {
        Ok(())
    }
}

/// A wall clock that the test sets, in whole seconds.
#[derive(Debug)]
struct TestClock(AtomicU64);

impl TestClock {
    /// Set the clock to `seconds` after the Unix epoch.
    fn set(
        &self,
        seconds: u64,
    ) {
        self.0.store(seconds, Ordering::SeqCst);
    }
}

impl WallClock for TestClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(self.0.load(Ordering::SeqCst)))
            .unwrap_or(UNIX_EPOCH)
    }
}

/// A store in a temporary cache, the fake fetcher, the clock and a worker pool.
struct Harness {
    /// The cache directory, removed when the test ends.
    _cache: TempDir,
    /// The store in the cache.
    store: Store,
    /// The fake fetcher that serves every scheme.
    fake: Arc<FakeFetcher>,
    /// The wall clock of every engine.
    clock: Arc<TestClock>,
    /// The worker pool of every engine.
    pool: WorkerPool,
}

impl Harness {
    /// A new harness, whose clock reads [`START`].
    fn new() -> TestResult<Self> {
        let cache = tempfile::tempdir()?;
        let store = Store::open(cache.path())?;
        Ok(Self {
            _cache: cache,
            store,
            fake: Arc::new(FakeFetcher::new()),
            clock: Arc::new(TestClock(AtomicU64::new(START))),
            pool: WorkerPool::new()?,
        })
    }

    /// A registry that serves every scheme with the fake.
    fn registry(&self) -> Registry {
        let fetcher: Arc<dyn Fetcher> = self.fake.clone();
        Registry::from_pairs(
            Scheme::ALL
                .into_iter()
                .map(|scheme| (scheme, Arc::clone(&fetcher))),
        )
    }

    /// An engine for a new build with the fake for every scheme, the test's clock,
    /// and `cancel`.
    fn engine_with(
        &self,
        registry: Registry,
        cancel: Cancellation,
    ) -> Engine<'_> {
        let clock: Arc<dyn WallClock> = self.clock.clone();
        Engine::new(&NoTracer, &self.store, &NoEcho, cancel, None, &self.pool)
            .with_fetchers(registry)
            .with_wall_clock(clock)
    }

    /// An engine for a new build with the fake for every scheme and the test's
    /// clock.
    fn engine(&self) -> Engine<'_> {
        self.engine_with(self.registry(), Cancellation::new())
    }

    /// The calls that the fake received since the last time, emptying its log.
    fn calls(&self) -> TestResult<Vec<Call>> {
        Ok(self.fake.take_calls()?)
    }

    /// The operations that the fake received since the last time.
    fn operations(&self) -> TestResult<Vec<Operation>> {
        Ok(self
            .calls()?
            .into_iter()
            .map(|call| call.operation)
            .collect())
    }

    /// The source record of `url`, if the store holds one.
    fn record(
        &self,
        url: &str,
    ) -> TestResult<Option<SourceRecord>> {
        let key = SourceKey(Source::parse(url)?.canonical().to_owned());
        Ok(self.store.read()?.get::<SourceRecord>(&key)?)
    }

    /// The stored content of `hashes`.
    fn content(
        &self,
        hashes: &ContentHashes,
    ) -> TestResult<Vec<u8>> {
        let mut bytes = Vec::new();
        self.store
            .fetch_files()
            .open(&hashes.blake3)?
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Whether the fetch store holds no content file and no temporary file.
    fn no_content_files(&self) -> TestResult<bool> {
        let files = self.store.fetch_files();
        let temporary = match std::fs::read_dir(files.temporary_dir()) {
            Ok(entries) => entries.count(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        Ok(files.stored()?.is_empty() && temporary == 0)
    }
}

/// Use `url` in `engine`'s build with `options`.
fn use_source(
    engine: &Engine<'_>,
    url: &str,
    options: &FetchOptions,
) -> TestResult<Result<UpdateOutcome, FetchCacheError>> {
    Ok(engine.fetch_cache().update(&Source::parse(url)?, options))
}

/// What a use that the store serves returned.
fn current(outcome: Result<UpdateOutcome, FetchCacheError>) -> TestResult<Fetched> {
    match outcome? {
        UpdateOutcome::Current(fetched) => Ok(*fetched),
        UpdateOutcome::NotStoredOffline => Err("the store holds no copy".into()),
    }
}

/// Use `url` in `engine`'s build with `options`, and return what the store serves.
fn fetch(
    engine: &Engine<'_>,
    url: &str,
    options: &FetchOptions,
) -> TestResult<Fetched> {
    current(use_source(engine, url, options)?)
}

/// The options of a use with `ttl` seconds.
fn ttl(seconds: u64) -> FetchOptions {
    FetchOptions {
        ttl: seconds,
        ..FetchOptions::default()
    }
}

/// The options of a use with the failure policy `on_failure`.
fn policy(on_failure: OnFailure) -> FetchOptions {
    FetchOptions {
        on_failure,
        ..FetchOptions::default()
    }
}

/// The content of the file source that `fetched` holds.
fn file_hashes(fetched: &Fetched) -> TestResult<ContentHashes> {
    match &fetched.record.content {
        SourceContent::File { file } => Ok(file.hashes),
        SourceContent::Tree { .. } => Err("a tree, not a file".into()),
    }
}

/// The commit of a record's validator.
fn commit(record: &SourceRecord) -> Option<&str> {
    record.validator.get(ValidatorKind::Commit)
}

/// The nanoseconds of `seconds` after the Unix epoch.
fn nanos(seconds: u64) -> u64 {
    seconds.saturating_mul(1_000_000_000)
}

/// D5.1: the first use of a mutable source in a build checks upstream once; later
/// uses in the build make no call, even after upstream changed; a new build checks
/// again and sees the change.
#[test]
fn a_source_is_checked_once_per_build() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/a.txt";
    harness.fake.set_file(url, "one")?;

    let build = harness.engine();
    let first = fetch(&build, url, &FetchOptions::default())?;
    assert_eq!(first.decision, Decision::CheckedChanged);
    assert!(first.decision.checked());
    assert_eq!(first.previous_revision, None);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    assert_eq!(harness.content(&file_hashes(&first)?)?, b"one");

    harness.fake.set_file(url, "two")?;
    for _ in 0..2 {
        let again = fetch(&build, url, &FetchOptions::default())?;
        assert_eq!(again.decision, Decision::ReusedFromBuild);
        assert!(again.decision.checked());
        assert_eq!(again.record, first.record);
        assert_eq!(harness.operations()?, []);
    }

    let next = fetch(&harness.engine(), url, &FetchOptions::default())?;
    assert_eq!(next.decision, Decision::CheckedChanged);
    assert_eq!(next.previous_revision, first.record.revision);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    assert_eq!(harness.content(&file_hashes(&next)?)?, b"two");
    Ok(())
}

/// D2.6 and D4.3: after a successful check the source record holds the validator,
/// the revision, the check time and the content hashes, and the next build passes
/// that validator to `resolve`.
#[test]
fn the_record_keeps_the_validator_for_the_next_build() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/b.bin";
    let revision = harness.fake.set_file(url, "content of b")?;

    let fetched = fetch(&harness.engine(), url, &FetchOptions::default())?;
    let record = harness.record(url)?.ok_or("no record")?;
    assert_eq!(record, fetched.record);
    assert_eq!(record.revision.as_deref(), Some(revision.as_str()));
    assert_eq!(
        record.validator,
        Validator::new([(ValidatorKind::ETag, revision.as_str().to_owned())])
    );
    assert_eq!(record.checked_at_nanos, nanos(START));
    let SourceContent::File { file } = &record.content else {
        panic!("a file source holds a file: {record:?}");
    };
    assert_eq!(file.size, 12);
    assert!(!file.executable);
    assert_eq!(harness.content(&file.hashes)?, b"content of b");
    harness.calls()?;

    harness.clock.set(START.saturating_add(5));
    let next = fetch(&harness.engine(), url, &FetchOptions::default())?;
    assert_eq!(next.decision, Decision::CheckedUnchanged);
    let calls = harness.calls()?;
    assert_eq!(calls.len(), 1, "{calls:?}");
    let check = calls.first().ok_or("no call")?;
    assert_eq!(check.operation, Operation::Resolve);
    assert_eq!(check.previous.as_ref(), Some(&record.validator));
    assert_eq!(next.record.checked_at_nanos, nanos(START.saturating_add(5)));
    Ok(())
}

/// D5.2: with `ttl=60`, a check 59 or 60 seconds old is not repeated and one 61
/// seconds old is; a check that answers "unchanged" renews the time; a check time
/// in the future counts as expired; `ttl=0` checks once per build.
#[test]
fn a_ttl_keeps_a_recent_check_fresh() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/c.txt";
    harness.fake.set_file(url, "c")?;
    fetch(&harness.engine(), url, &FetchOptions::default())?;
    harness.calls()?;

    for age in [59, 60] {
        harness.clock.set(START.saturating_add(age));
        let fresh = fetch(&harness.engine(), url, &ttl(60))?;
        assert_eq!(fresh.decision, Decision::FreshByTtl {
            age: Duration::from_secs(age)
        });
        assert!(!fresh.decision.checked());
        assert_eq!(harness.operations()?, []);
    }

    let renewed_at = START.saturating_add(61);
    harness.clock.set(renewed_at);
    let checked = fetch(&harness.engine(), url, &ttl(60))?;
    assert_eq!(checked.decision, Decision::CheckedUnchanged);
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    assert_eq!(checked.record.checked_at_nanos, nanos(renewed_at));

    harness.clock.set(renewed_at.saturating_add(60));
    let fresh = fetch(&harness.engine(), url, &ttl(60))?;
    assert_eq!(fresh.decision, Decision::FreshByTtl {
        age: Duration::from_secs(60)
    });
    assert_eq!(harness.operations()?, []);

    harness.clock.set(START);
    let future = fetch(&harness.engine(), url, &ttl(3600))?;
    assert_eq!(future.decision, Decision::CheckedUnchanged);
    assert_eq!(harness.operations()?, [Operation::Resolve]);

    let build = harness.engine();
    for _ in 0..3 {
        fetch(&build, url, &ttl(0))?;
    }
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    Ok(())
}

/// D5.3: in one build, a use with a long `ttl` that is fresh, then a use with
/// `ttl=0`, make one check, and a third use with the long `ttl` reuses its result.
#[test]
fn the_stricter_ttl_checks_and_its_result_holds_for_the_build() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/d.txt";
    harness.fake.set_file(url, "d1")?;
    fetch(&harness.engine(), url, &FetchOptions::default())?;
    harness.calls()?;
    harness.fake.set_file(url, "d2")?;

    harness.clock.set(START.saturating_add(10));
    let build = harness.engine();
    let fresh = fetch(&build, url, &ttl(3600))?;
    assert_eq!(fresh.decision, Decision::FreshByTtl {
        age: Duration::from_secs(10)
    });
    assert_eq!(harness.content(&file_hashes(&fresh)?)?, b"d1");
    assert_eq!(harness.operations()?, []);

    let strict = fetch(&build, url, &ttl(0))?;
    assert_eq!(strict.decision, Decision::CheckedChanged);
    assert_eq!(harness.content(&file_hashes(&strict)?)?, b"d2");
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);

    let third = fetch(&build, url, &ttl(3600))?;
    assert_eq!(third.decision, Decision::ReusedFromBuild);
    assert_eq!(third.record, strict.record);
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D5.4 and D3.3: a source whose `ref` is a full commit ID, and a source given
/// `sha256`, are never checked once stored, in this build and in later ones; a
/// `sha256` that the content does not have fails and stores nothing under the URL.
#[test]
fn immutable_sources_are_never_checked_once_stored() -> TestResult {
    let harness = Harness::new()?;
    let commit = harness.fake.set_file(
        "git+https://example.com/org/repo.git//tool.sh?ref=main",
        "v1",
    )?;
    let pinned = format!(
        "git+https://example.com/org/repo.git//tool.sh?ref={}",
        commit.as_str()
    );
    let build = harness.engine();
    let first = fetch(&build, &pinned, &FetchOptions::default())?;
    assert_eq!(first.decision, Decision::CheckedChanged);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    harness.fake.set_file(
        "git+https://example.com/org/repo.git//tool.sh?ref=main",
        "v2",
    )?;
    assert_eq!(
        fetch(&build, &pinned, &FetchOptions::default())?.decision,
        Decision::Immutable
    );
    assert_eq!(
        fetch(&harness.engine(), &pinned, &FetchOptions::default())?.decision,
        Decision::Immutable
    );
    assert_eq!(harness.operations()?, []);

    let plain = "https://example.com/files/e.bin";
    harness.fake.set_file(plain, "e")?;
    let sha256 = file_hashes(&fetch(&build, plain, &FetchOptions::default())?)?.sha256;
    let hashed = "https://example.com/files/e-copy.bin";
    harness.fake.set_file(hashed, "e")?;
    harness.calls()?;
    let with_hash = FetchOptions {
        sha256: Some(sha256),
        ..FetchOptions::default()
    };
    let first = fetch(&build, hashed, &with_hash)?;
    assert_eq!(first.decision, Decision::CheckedChanged);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    harness.fake.set_file(hashed, "changed upstream")?;
    for engine in [&build, &harness.engine()] {
        let again = fetch(engine, hashed, &with_hash)?;
        assert_eq!(again.decision, Decision::Immutable);
        assert_eq!(harness.content(&file_hashes(&again)?)?, b"e");
    }
    assert_eq!(harness.operations()?, []);

    let wrong = "https://example.com/files/f.bin";
    harness.fake.set_file(wrong, "f")?;
    let mismatch = use_source(&harness.engine(), wrong, &FetchOptions {
        sha256: Some(Sha256Hash([0; 32])),
        ..FetchOptions::default()
    })?;
    assert!(
        matches!(
            &mismatch,
            Err(FetchCacheError::Sha256Mismatch { expected, actual, .. })
                if *expected == Sha256Hash([0; 32]) && *actual != *expected
        ),
        "{mismatch:?}"
    );
    assert_eq!(harness.record(wrong)?, None);
    Ok(())
}

/// P4: two file sources of one repository and `ref` resolve to one commit in a
/// build, also when the ref moves between their uses, and also when the first was
/// fresh by TTL and the second made the check: the first is brought to that commit
/// at its next use.
#[test]
fn sources_of_one_repository_and_ref_resolve_to_one_commit() -> TestResult {
    let harness = Harness::new()?;
    let a = "git+https://example.com/org/repo.git//a.txt?ref=main";
    let b = "git+https://example.com/org/repo.git//docs/b.txt?ref=main";
    harness.fake.set_file(a, "a1")?;
    let both = harness.fake.set_file(b, "b1")?;

    let build = harness.engine();
    let first = fetch(&build, a, &FetchOptions::default())?;
    assert_eq!(commit(&first.record), Some(both.as_str()));
    let moved = harness.fake.set_file(b, "b2")?;
    assert_ne!(moved, both);
    harness.calls()?;
    let second = fetch(&build, b, &FetchOptions::default())?;
    assert_eq!(second.decision, Decision::CheckedChanged);
    assert_eq!(commit(&second.record), Some(both.as_str()));
    assert_eq!(harness.content(&file_hashes(&second)?)?, b"b1");
    let calls = harness.calls()?;
    let check = calls.first().ok_or("no call")?;
    assert_eq!(check.operation, Operation::Resolve);
    assert!(
        check.url.ends_with(&format!("?ref={}", both.as_str())),
        "{check:?}"
    );

    harness.clock.set(START.saturating_add(30));
    let next = harness.engine();
    let stale = fetch(&next, a, &ttl(3600))?;
    assert!(matches!(stale.decision, Decision::FreshByTtl { .. }));
    assert_eq!(commit(&stale.record), Some(both.as_str()));
    let latest = harness.fake.set_file(a, "a2")?;
    let checked = fetch(&next, b, &FetchOptions::default())?;
    assert_eq!(checked.decision, Decision::CheckedChanged);
    assert_eq!(commit(&checked.record), Some(latest.as_str()));
    assert_eq!(harness.content(&file_hashes(&checked)?)?, b"b2");
    harness.calls()?;

    let brought = fetch(&next, a, &ttl(3600))?;
    assert_eq!(brought.decision, Decision::CheckedChanged);
    assert_eq!(commit(&brought.record), Some(latest.as_str()));
    assert_eq!(harness.content(&file_hashes(&brought)?)?, b"a2");
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    let reused = fetch(&next, a, &ttl(3600))?;
    assert_eq!(reused.decision, Decision::ReusedFromBuild);
    assert_eq!(harness.operations()?, []);
    Ok(())
}

/// D6.1 and D6.2: with a stored copy and a "no answer" failure, `"fail"` fails,
/// `"warn"` returns the stored copy and one warning that names the URL and the
/// error, and `"reuse"` returns it with no warning; both record the decision with
/// the error, and the failed check is not retried in the build.
#[test]
fn the_failure_policy_decides_what_no_answer_does() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/g.txt";
    harness.fake.set_file(url, "g")?;
    let stored = fetch(&harness.engine(), url, &FetchOptions::default())?;
    harness.fake.fail(url, FetchProblem::ServerError(503))?;
    harness.calls()?;

    let failing = harness.engine();
    for _ in 0..2 {
        let failed = use_source(&failing, url, &policy(OnFailure::Fail))?;
        assert!(
            matches!(&failed, Err(FetchCacheError::Fetch(error)) if error.class() == ErrorClass::NoAnswer),
            "{failed:?}"
        );
    }
    assert_eq!(harness.operations()?, [Operation::Resolve]);

    let warning = harness.engine();
    for _ in 0..2 {
        let warned = fetch(&warning, url, &policy(OnFailure::Warn))?;
        let Decision::ReusedAfterFailure { error } = &warned.decision else {
            panic!("the stored copy is reused: {warned:?}");
        };
        assert_eq!(error.problem(), &FetchProblem::ServerError(503));
        assert!(warned.decision.stale());
        assert_eq!(warned.record, stored.record);
    }
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    let warnings = warning.fetch_warnings()?;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let text = warnings.first().ok_or("no warning")?.to_string();
    assert!(text.contains(url), "{text}");
    assert!(text.contains("HTTP status 503"), "{text}");

    let reusing = harness.engine();
    for _ in 0..2 {
        let reused = fetch(&reusing, url, &policy(OnFailure::Reuse))?;
        let Decision::ReusedAfterFailure { error } = &reused.decision else {
            panic!("the stored copy is reused: {reused:?}");
        };
        assert_eq!(error.problem(), &FetchProblem::ServerError(503));
        assert_eq!(reused.record, stored.record);
    }
    assert_eq!(harness.operations()?, [Operation::Resolve]);
    assert_eq!(reusing.fetch_warnings()?, []);
    Ok(())
}

/// D6.3: a definite answer fails under every policy, with a stored copy present.
#[test]
fn a_definite_answer_fails_under_every_policy() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/h.txt";
    harness.fake.set_file(url, "h")?;
    fetch(&harness.engine(), url, &FetchOptions::default())?;
    let definite = [
        FetchProblem::NotFound,
        FetchProblem::Gone,
        FetchProblem::AccessDenied,
        FetchProblem::RefNotFound("main".to_owned()),
        FetchProblem::PathNotInTree("h.txt".to_owned()),
    ];
    for problem in definite {
        for on_failure in [OnFailure::Fail, OnFailure::Warn, OnFailure::Reuse] {
            harness.fake.clear_failures(url)?;
            harness.fake.fail(url, problem.clone())?;
            let build = harness.engine();
            let failed = use_source(&build, url, &policy(on_failure))?;
            assert!(
                matches!(&failed, Err(FetchCacheError::Fetch(error))
                    if error.class() == ErrorClass::Definite && *error.problem() == problem),
                "{problem:?} under {on_failure}: {failed:?}"
            );
            assert_eq!(build.fetch_warnings()?, []);
        }
    }
    Ok(())
}

/// D6.4: with no stored copy, every failure class fails under every policy.
#[test]
fn every_failure_fails_without_a_stored_copy() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/never.txt";
    harness.fake.set_file(url, "never stored")?;
    let problems = [
        FetchProblem::ServerError(503),
        FetchProblem::Connection("refused".to_owned()),
        FetchProblem::TooManyRequests { resets_at: None },
        FetchProblem::NotFound,
        FetchProblem::AccessDenied,
    ];
    for problem in problems {
        for on_failure in [OnFailure::Fail, OnFailure::Warn, OnFailure::Reuse] {
            harness.fake.clear_failures(url)?;
            harness.fake.fail(url, problem.clone())?;
            let failed = use_source(&harness.engine(), url, &policy(on_failure))?;
            assert!(
                matches!(&failed, Err(FetchCacheError::Fetch(error)) if *error.problem() == problem),
                "{problem:?} under {on_failure}: {failed:?}"
            );
            assert_eq!(harness.record(url)?, None);
        }
    }
    Ok(())
}

/// D11.2 and D5.5: offline, no fetcher call is made for a mutable source with
/// `ttl=0`, the stored content is used and the decision is "offline"; with no
/// stored copy the outcome says so and nothing is recorded.
#[test]
fn offline_uses_the_store_and_never_checks() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/i.txt";
    harness.fake.set_file(url, "i1")?;
    let stored = fetch(&harness.engine(), url, &FetchOptions::default())?;
    harness.fake.set_file(url, "i2")?;
    harness.calls()?;

    let offline = harness.engine().with_offline(true);
    assert!(offline.fetch_cache().is_offline());
    let used = fetch(&offline, url, &ttl(0))?;
    assert_eq!(used.decision, Decision::Offline);
    assert!(used.decision.stale());
    assert_eq!(used.record, stored.record);
    assert_eq!(harness.content(&file_hashes(&used)?)?, b"i1");
    assert_eq!(harness.operations()?, []);

    let missing = "https://example.com/files/missing.txt";
    harness.fake.set_file(missing, "upstream only")?;
    assert_eq!(
        use_source(&offline, missing, &ttl(0))??,
        UpdateOutcome::NotStoredOffline
    );
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.record(missing)?, None);
    Ok(())
}

/// D9.9: a tree's entry list is stored by the check; asking for the content of two
/// entries downloads those two only; after one upstream file changes, a check and a
/// content request download that file only.
#[test]
fn a_tree_downloads_only_the_entries_it_does_not_hold() -> TestResult {
    let harness = Harness::new()?;
    let url = "s3://bucket/docs/";
    harness.fake.set_tree(url, [
        FakeEntry::file("a.md", "alpha"),
        FakeEntry::file("guide/b.md", "beta"),
        FakeEntry::file("c.md", "gamma"),
    ])?;
    let build = harness.engine();
    let listed = fetch(&build, url, &FetchOptions::default())?;
    assert_eq!(listed.decision, Decision::CheckedChanged);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::List]);
    let SourceContent::Tree { entries } = &listed.record.content else {
        panic!("a tree source holds a tree: {listed:?}");
    };
    assert_eq!(entries.keys().cloned().collect::<Vec<_>>(), [
        RelativePath::new("a.md"),
        RelativePath::new("c.md"),
        RelativePath::new("guide/b.md")
    ]);
    assert!(entries.values().all(|entry| entry.stored.is_none()));
    assert!(
        entries
            .values()
            .all(|entry| entry.kind == TreeEntryKind::File)
    );

    let source = Source::parse(url)?;
    let wanted = [RelativePath::new("a.md"), RelativePath::new("guide/b.md")];
    let record = build.fetch_cache().fetch_entries(&source, &wanted)?;
    let fetched: Vec<Option<String>> = harness
        .calls()?
        .into_iter()
        .map(|call| call.entry)
        .collect();
    assert_eq!(fetched, [
        Some("a.md".to_owned()),
        Some("guide/b.md".to_owned())
    ]);
    assert_eq!(harness.record(url)?.as_ref(), Some(&record));
    let SourceContent::Tree { entries } = &record.content else {
        panic!("a tree source holds a tree: {record:?}");
    };
    let stored = |path: &str| {
        entries
            .get(&RelativePath::new(path))
            .and_then(|entry| entry.stored)
    };
    assert_eq!(
        harness.content(&stored("guide/b.md").ok_or("b.md is stored")?)?,
        b"beta"
    );
    assert_eq!(stored("c.md"), None);
    build.fetch_cache().fetch_entries(&source, &wanted)?;
    assert_eq!(harness.operations()?, []);

    harness.fake.set_tree(url, [
        FakeEntry::file("a.md", "alpha"),
        FakeEntry::file("guide/b.md", "beta, changed"),
        FakeEntry::file("c.md", "gamma"),
    ])?;
    let next = harness.engine();
    fetch(&next, url, &FetchOptions::default())?;
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::List]);
    let record = next.fetch_cache().fetch_entries(&source, &wanted)?;
    let fetched: Vec<Option<String>> = harness
        .calls()?
        .into_iter()
        .map(|call| call.entry)
        .collect();
    assert_eq!(fetched, [Some("guide/b.md".to_owned())]);
    let SourceContent::Tree { entries } = &record.content else {
        panic!("a tree source holds a tree: {record:?}");
    };
    let changed = entries
        .get(&RelativePath::new("guide/b.md"))
        .and_then(|entry| entry.stored)
        .ok_or("b.md is stored")?;
    assert_eq!(harness.content(&changed)?, b"beta, changed");
    Ok(())
}

/// A tree keeps the kind of each entry, and the content of an entry that is not a
/// file cannot be asked for; an entry that is not in the tree is an error.
#[test]
fn a_tree_keeps_the_kinds_of_its_entries() -> TestResult {
    let harness = Harness::new()?;
    let url = "git+https://example.com/org/repo.git//site/?ref=main";
    harness.fake.set_tree(url, [
        FakeEntry::executable("run.sh", "#!/bin/sh"),
        FakeEntry::symbolic_link("latest", "run.sh"),
        FakeEntry::submodule("vendor/lib", "0123"),
    ])?;
    let build = harness.engine();
    let listed = fetch(&build, url, &FetchOptions::default())?;
    let SourceContent::Tree { entries } = &listed.record.content else {
        panic!("a tree source holds a tree: {listed:?}");
    };
    let kind = |path: &str| {
        entries
            .get(&RelativePath::new(path))
            .map(|entry| (entry.kind, entry.executable))
    };
    assert_eq!(kind("run.sh"), Some((TreeEntryKind::File, true)));
    assert_eq!(kind("latest"), Some((TreeEntryKind::SymbolicLink, false)));
    assert_eq!(kind("vendor/lib"), Some((TreeEntryKind::Submodule, false)));

    let source = Source::parse(url)?;
    let link = build
        .fetch_cache()
        .fetch_entries(&source, &[RelativePath::new("latest")]);
    assert!(
        matches!(
            &link,
            Err(FetchCacheError::NotAFile {
                kind: "symbolic link",
                ..
            })
        ),
        "{link:?}"
    );
    let absent = build
        .fetch_cache()
        .fetch_entries(&source, &[RelativePath::new("nothing")]);
    assert!(
        matches!(&absent, Err(FetchCacheError::NoSuchEntry { .. })),
        "{absent:?}"
    );
    Ok(())
}

/// Decision 13: the size of a tree entry is optional. A tree listed with unknown
/// sizes is recorded with `size: None`; after `fetch_entries` each fetched entry
/// has the size of its stored content and the others still `None`; a relisting
/// with an unchanged upstream ID keeps the known size; an entry listed with a size
/// keeps the listed one.
#[test]
fn the_size_of_a_tree_entry_is_known_once_listed_or_stored() -> TestResult {
    let harness = Harness::new()?;
    let url = "git+https://example.com/org/repo.git//docs/?ref=main";
    harness.fake.set_tree(url, [
        FakeEntry::file("a.md", "alpha").with_unknown_size(),
        FakeEntry::file("b.md", "beta").with_unknown_size(),
        FakeEntry::file("c.md", "gamma").with_unknown_size(),
        FakeEntry::file("d.md", "delta!"),
    ])?;
    let sizes = |record: &SourceRecord| -> Vec<(String, Option<u64>)> {
        match &record.content {
            SourceContent::Tree { entries } => {
                entries
                    .iter()
                    .map(|(path, entry)| {
                        (path.as_path().to_string_lossy().into_owned(), entry.size)
                    })
                    .collect()
            },
            SourceContent::File { .. } => Vec::new(),
        }
    };
    let named = |pairs: &[(&str, Option<u64>)]| -> Vec<(String, Option<u64>)> {
        pairs
            .iter()
            .map(|(path, size)| ((*path).to_owned(), *size))
            .collect()
    };
    let build = harness.engine();
    let listed = fetch(&build, url, &FetchOptions::default())?;
    assert_eq!(
        sizes(&listed.record),
        named(&[
            ("a.md", None),
            ("b.md", None),
            ("c.md", None),
            ("d.md", Some(6))
        ])
    );

    let source = Source::parse(url)?;
    let record = build
        .fetch_cache()
        .fetch_entries(&source, &[RelativePath::new("a.md")])?;
    assert_eq!(
        sizes(&record),
        named(&[
            ("a.md", Some(5)),
            ("b.md", None),
            ("c.md", None),
            ("d.md", Some(6))
        ])
    );
    assert_eq!(harness.record(url)?.as_ref(), Some(&record));

    harness.fake.set_tree(url, [
        FakeEntry::file("a.md", "alpha").with_unknown_size(),
        FakeEntry::file("b.md", "beta").with_unknown_size(),
        FakeEntry::file("c.md", "gamma, changed").with_unknown_size(),
        FakeEntry::file("d.md", "delta!"),
    ])?;
    let next = harness.engine();
    let relisted = fetch(&next, url, &FetchOptions::default())?;
    assert_eq!(relisted.decision, Decision::CheckedChanged);
    assert_eq!(
        sizes(&relisted.record),
        named(&[
            ("a.md", Some(5)),
            ("b.md", None),
            ("c.md", None),
            ("d.md", Some(6))
        ])
    );
    Ok(())
}

/// Step 6's advisory: an entry path with a `.` segment, a trailing `/` or an empty
/// segment compares equal to another path but encodes differently, so it is
/// rejected before it reaches a record.
#[test]
fn entry_paths_that_are_not_normalized_are_rejected() -> TestResult {
    let harness = Harness::new()?;
    for (index, path) in ["a/./b.md", "./a.md", "a/", "a//b.md", "../a.md"]
        .into_iter()
        .enumerate()
    {
        let url = format!("s3://bucket/tree{index}/");
        harness.fake.set_tree(&url, [
            FakeEntry::file("fine.md", "ok"),
            FakeEntry::file(path, "x"),
        ])?;
        let rejected = use_source(&harness.engine(), &url, &FetchOptions::default())?;
        assert!(
            matches!(&rejected, Err(FetchCacheError::EntryPath { path: named, .. }) if named == path),
            "{path}: {rejected:?}"
        );
        assert_eq!(harness.record(&url)?, None);
    }
    Ok(())
}

/// A fetcher that serves through the fake, and whose `get`, while `interrupt` is
/// set, writes the first part of the file and then reports that it was cancelled,
/// as a fetcher does when Ctrl-C comes during a transfer.
struct Interrupting {
    /// The fake that serves the content.
    fake: Arc<FakeFetcher>,
    /// Whether `get` is interrupted.
    interrupt: AtomicBool,
}

impl Fetcher for Interrupting {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        self.fake.resolve(source, previous, request)
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        if !self.interrupt.load(Ordering::SeqCst) {
            return self.fake.get(source, at, request, sink);
        }
        let mut whole = Vec::new();
        self.fake.get(source, at, request, &mut whole)?;
        let part = whole.get(..CHUNK_SIZE).ok_or_else(|| {
            FetchError::new(
                source,
                FetchProblem::Local("the file is one part".to_owned()),
            )
        })?;
        sink.write_all(part)
            .map_err(|error| FetchError::new(source, FetchProblem::Sink(error.to_string())))?;
        Err(FetchError::new(source, FetchProblem::Cancelled))
    }
}

/// A cancelled fetch returns the "cancelled" outcome, stores nothing partial, and
/// is not remembered as a failed check: the next use in the build checks again. A
/// build that is cancelled before a use makes no call.
#[test]
fn a_cancelled_fetch_stores_nothing_and_is_not_remembered() -> TestResult {
    let harness = Harness::new()?;
    let url = "https://example.com/files/large.bin";
    let large = vec![7_u8; CHUNK_SIZE.saturating_mul(3)];
    harness.fake.set_file(url, large.clone())?;
    let interrupting = Arc::new(Interrupting {
        fake: Arc::clone(&harness.fake),
        interrupt: AtomicBool::new(true),
    });
    let fetcher: Arc<dyn Fetcher> = interrupting.clone();
    let build = harness.engine_with(
        Registry::from_pairs([(Scheme::Https, fetcher)]),
        Cancellation::new(),
    );

    let cancelled = use_source(&build, url, &FetchOptions::default())?;
    assert!(
        matches!(&cancelled, Err(error) if error.is_cancelled()),
        "{cancelled:?}"
    );
    assert_eq!(harness.record(url)?, None);
    assert!(harness.no_content_files()?);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);

    interrupting.interrupt.store(false, Ordering::SeqCst);
    let resumed = fetch(&build, url, &FetchOptions::default())?;
    assert_eq!(resumed.decision, Decision::CheckedChanged);
    assert_eq!(harness.operations()?, [Operation::Resolve, Operation::Get]);
    assert_eq!(harness.content(&file_hashes(&resumed)?)?, large);

    let cancel = Cancellation::new();
    cancel.cancel();
    let stopped = harness.engine_with(harness.registry(), cancel);
    let other = "https://example.com/files/other.bin";
    harness.fake.set_file(other, "other")?;
    let outcome = use_source(&stopped, other, &FetchOptions::default())?;
    assert!(
        matches!(&outcome, Err(error) if error.is_cancelled()),
        "{outcome:?}"
    );
    assert_eq!(harness.operations()?, []);
    assert_eq!(harness.record(other)?, None);
    Ok(())
}

/// An unknown scheme fails with the registry's message, which lists the supported
/// schemes.
#[test]
fn an_unknown_scheme_fails_with_the_message_of_the_registry() -> TestResult {
    let harness = Harness::new()?;
    let fetcher: Arc<dyn Fetcher> = harness.fake.clone();
    let registry = Registry::from_pairs([
        (Scheme::Https, Arc::clone(&fetcher)),
        (Scheme::Github, fetcher),
    ]);
    let source = Source::parse("s3://bucket/key.txt")?;
    let expected = registry
        .fetcher(&source)
        .err()
        .ok_or("s3 is not registered")?
        .to_string();
    let build = harness.engine_with(registry, Cancellation::new());
    let failed = build
        .fetch_cache()
        .update(&source, &FetchOptions::default());
    let Err(FetchCacheError::UnknownScheme(error)) = &failed else {
        panic!("an unknown scheme fails: {failed:?}");
    };
    assert_eq!(error.to_string(), expected);
    assert_eq!(
        expected,
        "this kizz cannot fetch `s3` URLs; the supported schemes are `github`, `https`"
    );
    assert_eq!(harness.operations()?, []);

    let empty = Engine::new(
        &NoTracer,
        &harness.store,
        &NoEcho,
        Cancellation::new(),
        None,
        &harness.pool,
    );
    let none = empty
        .fetch_cache()
        .update(&source, &FetchOptions::default());
    assert!(
        matches!(&none, Err(error) if error.to_string().ends_with("it supports no scheme")),
        "{none:?}"
    );
    Ok(())
}

/// PR9 and D2.4: the core depends on the fetch interface and never on the real
/// fetchers.
#[test]
fn the_core_depends_on_the_interface_and_not_on_the_fetchers() {
    let manifest = include_str!("../Cargo.toml");
    assert!(manifest.contains("\nkizz-fetch = "), "{manifest}");
    assert!(!manifest.contains("kizz-fetch-net"), "{manifest}");
}
