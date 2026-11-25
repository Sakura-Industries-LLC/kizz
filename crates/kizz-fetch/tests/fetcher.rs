// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fetcher contract, the scheme registry and the fake fetcher, used as another
//! crate's tests use them: through the public API of `kizz-fetch` only.

#![allow(clippy::disallowed_macros, reason = "test code: the tests assert")]

use std::{io, sync::Arc};

use kizz_fetch::{
    BatchSink, Cancellation, Entry, EntryKind, ErrorClass, FetchError, FetchProblem, Fetcher,
    FileInfo, Registry, Request, Resolution, Resolved, Scheme, Source, Validator, ValidatorKind,
    fake::{CHUNK_SIZE, Call, FakeEntry, FakeError, FakeFetcher, Operation},
};

/// A request that is not cancelled and has no header.
fn request() -> Request {
    Request::new(Cancellation::new())
}

/// The answer of a check of `source` against `previous`.
fn resolve(
    fetcher: &dyn Fetcher,
    source: &Source,
    previous: Option<&Validator>,
) -> Result<Resolution, FetchError> {
    fetcher.resolve(source, previous, &request())
}

/// The resolved revision of a check of `source` with no previous validator, or
/// `None` when the check fails or answers "unchanged".
fn resolved(
    fetcher: &dyn Fetcher,
    source: &Source,
) -> Option<Resolved> {
    match resolve(fetcher, source, None) {
        Ok(Resolution::Changed(resolved)) => Some(resolved),
        Ok(Resolution::Unchanged(_)) | Err(_) => None,
    }
}

/// The content of the file `source` at `at`.
fn content(
    fetcher: &dyn Fetcher,
    source: &Source,
    at: &Resolved,
) -> Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    fetcher.get(source, at, &request(), &mut bytes)?;
    Ok(bytes)
}

/// A sink that counts the writes it receives.
#[derive(Default)]
struct CountingSink {
    /// The bytes received.
    bytes: Vec<u8>,
    /// The size of each write.
    writes: Vec<usize>,
}

impl io::Write for CountingSink {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        self.writes.push(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A sink that cancels its request at its first write.
struct CancellingSink {
    /// The request's cancellation.
    cancellation: Cancellation,
    /// How many bytes it received.
    received: usize,
}

impl io::Write for CancellingSink {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.received = self
            .received
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("too many bytes"))?;
        self.cancellation.cancel();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A batch sink that records what it receives.
#[derive(Default)]
struct RecordingBatch {
    /// Each event, in order.
    events: Vec<String>,
}

impl BatchSink for RecordingBatch {
    fn start(
        &mut self,
        entry: &Entry,
    ) -> io::Result<()> {
        self.events.push(format!("start {}", entry.path));
        Ok(())
    }

    fn write(
        &mut self,
        entry: &Entry,
        bytes: &[u8],
    ) -> io::Result<()> {
        self.events.push(format!(
            "write {} {}",
            entry.path,
            String::from_utf8_lossy(bytes)
        ));
        Ok(())
    }

    fn finish(
        &mut self,
        entry: &Entry,
    ) -> io::Result<()> {
        self.events.push(format!("finish {}", entry.path));
        Ok(())
    }
}

/// A fetcher that implements only the two required operations.
struct FileOnly;

impl Fetcher for FileOnly {
    fn resolve(
        &self,
        _source: &Source,
        _previous: Option<&Validator>,
        _request: &Request,
    ) -> Result<Resolution, FetchError> {
        Ok(Resolution::Changed(Resolved {
            validator: Validator::none(),
            revision: None,
        }))
    }

    fn get(
        &self,
        source: &Source,
        _at: &Resolved,
        _request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        sink.write_all(b"file-only")
            .map_err(|error| kizz_fetch::sink_error(source, &error))?;
        Ok(FileInfo::default())
    }
}

/// `get` streams a file larger than the fake's buffer to its sink in more than one
/// write, none larger than the buffer, and the sink receives every byte.
#[test]
fn get_streams_a_large_file_in_parts() {
    let fake = FakeFetcher::new();
    let url = "https://example.com/big.bin";
    let source = Source::parse(url).unwrap();
    let size = CHUNK_SIZE
        .checked_mul(3)
        .and_then(|size| size.checked_add(17))
        .unwrap();
    let data: Vec<u8> = (0..=u8::MAX).cycle().take(size).collect();
    fake.set_file(url, data.clone()).unwrap();
    let at = resolved(&fake, &source).unwrap();
    let mut sink = CountingSink::default();
    fake.get(&source, &at, &request(), &mut sink).unwrap();
    assert_eq!(sink.bytes, data);
    assert_eq!(sink.writes.len(), 4, "{:?}", sink.writes);
    assert!(sink.writes.iter().all(|size| *size <= CHUNK_SIZE));
}

/// A check with the current validator answers "unchanged"; with an older one or
/// none it answers the new validator and revision.
#[test]
fn resolve_compares_the_previous_validator() {
    let fake = FakeFetcher::new();
    let url = "https://example.com/a.txt";
    let source = Source::parse(url).unwrap();
    let first = fake.set_file(url, "one").unwrap();
    let old = resolved(&fake, &source).unwrap();
    assert_eq!(old.revision.as_ref(), Some(&first));
    assert_eq!(old.validator.get(ValidatorKind::ETag), Some(first.as_str()));
    assert_eq!(
        resolve(&fake, &source, Some(&old.validator)).unwrap(),
        Resolution::Unchanged(None)
    );

    let second = fake.set_file(url, "two").unwrap();
    let Resolution::Changed(new) = resolve(&fake, &source, Some(&old.validator)).unwrap() else {
        panic!("a changed file answered unchanged");
    };
    assert_eq!(new.revision, Some(second));
    assert_ne!(new.validator, old.validator);
    assert_eq!(content(&fake, &source, &new).unwrap(), b"two");
    // The content stays readable at the revision that a check resolved.
    assert_eq!(content(&fake, &source, &old).unwrap(), b"one");
    assert_eq!(
        resolve(&fake, &source, Some(&new.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    assert_eq!(resolved(&fake, &source), Some(new));
}

/// The files of one repository and ref share its commits; a moved ref whose object
/// at the path is unchanged answers "unchanged" with the new commit; a full commit
/// ID reads that commit.
#[test]
fn repositories_share_commits_and_moved_refs_keep_objects() {
    let fake = FakeFetcher::new();
    let a_url = "git+https://host/org/repo.git//a.txt?ref=main";
    let b_url = "git://host/org/repo.git//b.txt?ref=main";
    let a = Source::parse(a_url).unwrap();
    let b = Source::parse(b_url).unwrap();
    fake.set_file(a_url, "a1").unwrap();
    let commit = fake.set_file(b_url, "b1").unwrap();
    let at_a = resolved(&fake, &a).unwrap();
    let at_b = resolved(&fake, &b).unwrap();
    assert_eq!(at_a.revision.as_ref(), Some(&commit));
    assert_eq!(at_b.revision.as_ref(), Some(&commit));
    assert_eq!(
        at_a.validator.get(ValidatorKind::Commit),
        Some(commit.as_str())
    );
    assert!(at_a.validator.get(ValidatorKind::Object).is_some());

    let moved = fake.move_ref(a_url).unwrap();
    let Resolution::Unchanged(Some(refreshed)) = resolve(&fake, &a, Some(&at_a.validator)).unwrap()
    else {
        panic!("a moved ref with the same blob did not answer unchanged with the new commit");
    };
    assert_eq!(refreshed.revision, Some(moved));

    let changed = fake.set_file(a_url, "a2").unwrap();
    let Resolution::Changed(new) = resolve(&fake, &a, Some(&refreshed.validator)).unwrap() else {
        panic!("a changed blob answered unchanged");
    };
    assert_eq!(new.revision, Some(changed));
    assert_eq!(content(&fake, &a, &new).unwrap(), b"a2");

    let pinned = Source::parse(&format!(
        "git+https://host/org/repo.git//a.txt?ref={}",
        commit.as_str()
    ))
    .unwrap();
    assert!(pinned.is_immutable());
    let at_pinned = resolved(&fake, &pinned).unwrap();
    assert_eq!(at_pinned.revision, Some(commit));
    assert_eq!(content(&fake, &pinned, &at_pinned).unwrap(), b"a1");
}

/// The content and the executable bit of the file `source` at `at`.
fn file_at(
    fetcher: &dyn Fetcher,
    source: &Source,
    at: &Resolved,
) -> Result<(Vec<u8>, bool), FetchError> {
    let mut bytes = Vec::new();
    let info = fetcher.get(source, at, &request(), &mut bytes)?;
    Ok((bytes, info.executable))
}

/// `get` reports a repository file's executable bit at the resolved revision, and
/// a change of the bit alone changes the file's validator.
#[test]
fn get_reports_a_repository_files_executable_bit() {
    let fake = FakeFetcher::new();
    let run_url = "git+https://host/org/repo.git//run.sh?ref=main";
    let plain_url = "git+https://host/org/repo.git//notes.txt?ref=main";
    let run = Source::parse(run_url).unwrap();
    let plain = Source::parse(plain_url).unwrap();
    fake.set_executable_file(run_url, "#!/bin/sh\n").unwrap();
    fake.set_file(plain_url, "notes").unwrap();

    let at_run = resolved(&fake, &run).unwrap();
    let at_plain = resolved(&fake, &plain).unwrap();
    assert_eq!(
        file_at(&fake, &run, &at_run).unwrap(),
        (b"#!/bin/sh\n".to_vec(), true)
    );
    assert_eq!(
        file_at(&fake, &plain, &at_plain).unwrap(),
        (b"notes".to_vec(), false)
    );

    // Only the bit changes, in both directions: the check answers "changed", and
    // each revision keeps its own bit.
    let cleared = fake.set_file(run_url, "#!/bin/sh\n").unwrap();
    let answer = resolve(&fake, &run, Some(&at_run.validator)).unwrap();
    let Resolution::Changed(at_cleared) = answer else {
        panic!("clearing only the executable bit answered {answer:?}");
    };
    assert_eq!(at_cleared.revision, Some(cleared));
    assert_ne!(
        at_cleared.validator.get(ValidatorKind::Object),
        at_run.validator.get(ValidatorKind::Object)
    );
    assert_eq!(
        file_at(&fake, &run, &at_cleared).unwrap(),
        (b"#!/bin/sh\n".to_vec(), false)
    );
    assert_eq!(
        file_at(&fake, &run, &at_run).unwrap(),
        (b"#!/bin/sh\n".to_vec(), true)
    );

    fake.set_executable_file(plain_url, "notes").unwrap();
    let answer = resolve(&fake, &plain, Some(&at_plain.validator)).unwrap();
    let Resolution::Changed(at_set) = answer else {
        panic!("setting only the executable bit answered {answer:?}");
    };
    assert_eq!(
        file_at(&fake, &plain, &at_set).unwrap(),
        (b"notes".to_vec(), true)
    );
}

/// `https`, `http` and `s3` files have no executable bit: `get` reports `false`,
/// and scripting an executable one is a script error that changes nothing.
#[test]
fn http_and_s3_files_have_no_executable_bit() {
    let fake = FakeFetcher::new();
    for url in [
        "https://example.com/tool",
        "http://example.com/tool",
        "s3://bucket/tool",
    ] {
        let source = Source::parse(url).unwrap();
        fake.set_file(url, "tool").unwrap();
        let at = resolved(&fake, &source).unwrap();
        assert_eq!(
            file_at(&fake, &source, &at).unwrap(),
            (b"tool".to_vec(), false)
        );

        let error = fake.set_executable_file(url, "tool").unwrap_err();
        let FakeError::Script(message) = &error else {
            panic!("an executable `{url}` file failed with {error:?}");
        };
        assert!(message.contains("no executable bit"), "{message}");
        assert_eq!(
            resolve(&fake, &source, Some(&at.validator)).unwrap(),
            Resolution::Unchanged(None)
        );
    }
}

/// A tree lists its entries, sorted, with their kinds, executable bits and sizes,
/// known or, for an entry scripted with an unknown size, `None`, and each file is
/// read by its entry, one by one through the default batch.
#[test]
fn trees_list_entries_with_kinds() {
    for url in [
        "git+file:///srv/repo.git//docs/?ref=v1",
        "s3://bucket/docs/",
    ] {
        let fake = FakeFetcher::new();
        fake.set_tree(url, [
            FakeEntry::file("guide/intro.md", "intro"),
            FakeEntry::executable("run.sh", "#!/bin/sh\n").with_unknown_size(),
            FakeEntry::symbolic_link("latest", "guide/intro.md"),
            FakeEntry::submodule("vendor/lib", "0123"),
        ])
        .unwrap();
        let tree = Source::parse(url).unwrap();
        let at = resolved(&fake, &tree).unwrap();
        let entries = fake.list(&tree, &at, &request()).unwrap();
        let summary: Vec<(&str, EntryKind, bool, Option<u64>)> = entries
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.kind,
                    entry.executable,
                    entry.size,
                )
            })
            .collect();
        assert_eq!(summary, [
            ("guide/intro.md", EntryKind::File, false, Some(5)),
            ("latest", EntryKind::SymbolicLink, false, Some(14)),
            ("run.sh", EntryKind::File, true, None),
            ("vendor/lib", EntryKind::Submodule, false, Some(4)),
        ]);
        assert!(entries.iter().all(|entry| !entry.id.is_empty()));

        let files: Vec<Entry> = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .cloned()
            .collect();
        fake.take_calls().unwrap();
        let mut sink = RecordingBatch::default();
        fake.get_batch(&tree, &at, &files, &request(), &mut sink)
            .unwrap();
        assert_eq!(sink.events, [
            "start guide/intro.md",
            "write guide/intro.md intro",
            "finish guide/intro.md",
            "start run.sh",
            "write run.sh #!/bin/sh\n",
            "finish run.sh",
        ]);
        let operations: Vec<(Operation, Option<String>)> = fake
            .calls()
            .unwrap()
            .into_iter()
            .map(|call| (call.operation, call.entry))
            .collect();
        assert_eq!(operations, [
            (Operation::GetEntry, Some("guide/intro.md".to_owned())),
            (Operation::GetEntry, Some("run.sh".to_owned())),
        ]);

        let link = entries
            .iter()
            .find(|entry| entry.kind == EntryKind::SymbolicLink)
            .unwrap();
        let error = fake
            .get_entry(&tree, &at, link, &request(), &mut Vec::new())
            .unwrap_err();
        assert_eq!(
            error.problem(),
            &FetchProblem::NotAFile("latest".to_owned())
        );
    }
}

/// Scripted failures come back with their problem and in their class, and a
/// failure scripted once is used up.
#[test]
fn scripted_failures_keep_their_class() {
    let fake = FakeFetcher::new();
    let url = "github://owner/repo//lib.star?ref=v3";
    let source = Source::parse(url).unwrap();
    fake.set_file(url, "x = 1\n").unwrap();
    let table = [
        (
            FetchProblem::from_http_status(503).unwrap(),
            ErrorClass::NoAnswer,
        ),
        (
            FetchProblem::from_http_status(429).unwrap(),
            ErrorClass::NoAnswer,
        ),
        (
            FetchProblem::RateLimited { resets_at: Some(0) },
            ErrorClass::NoAnswer,
        ),
        (
            FetchProblem::Connection("refused".to_owned()),
            ErrorClass::NoAnswer,
        ),
        (
            FetchProblem::GitTransport("hung up".to_owned()),
            ErrorClass::NoAnswer,
        ),
        (
            FetchProblem::from_http_status(404).unwrap(),
            ErrorClass::Definite,
        ),
        (
            FetchProblem::from_http_status(410).unwrap(),
            ErrorClass::Definite,
        ),
        (
            FetchProblem::from_http_status(403).unwrap(),
            ErrorClass::Definite,
        ),
        (
            FetchProblem::RefNotFound("v3".to_owned()),
            ErrorClass::Definite,
        ),
    ];
    for (problem, class) in table {
        fake.fail_once(url, problem.clone()).unwrap();
        let error = resolve(&fake, &source, None).unwrap_err();
        assert_eq!(error.problem(), &problem);
        assert_eq!(error.class(), class, "{problem:?}");
        assert!(
            resolve(&fake, &source, None).is_ok(),
            "{problem:?} was not used up"
        );
    }

    fake.fail_on(url, Operation::Get, FetchProblem::ServerError(502))
        .unwrap();
    let at = resolved(&fake, &source).unwrap();
    assert_eq!(
        content(&fake, &source, &at).unwrap_err().class(),
        ErrorClass::NoAnswer
    );
    assert_eq!(
        content(&fake, &source, &at).unwrap_err().class(),
        ErrorClass::NoAnswer
    );
    fake.clear_failures(url).unwrap();
    assert_eq!(content(&fake, &source, &at).unwrap(), b"x = 1\n");
}

/// Upstream's definite answers: a removed file, a deleted ref, a path that is not
/// in the tree, and a file where a tree was asked for and the reverse.
#[test]
fn missing_content_is_a_definite_answer() {
    let fake = FakeFetcher::new();
    let file = "git+ssh://git@host/org/repo.git//src/main.rs?ref=main";
    fake.set_file(file, "fn main() {}\n").unwrap();
    let error = |url: &str| resolve(&fake, &Source::parse(url).unwrap(), None).unwrap_err();
    let problem = |url: &str| error(url).problem().clone();

    assert_eq!(
        problem("git+ssh://git@host/org/repo.git//src/lib.rs?ref=main"),
        FetchProblem::PathNotInTree("src/lib.rs".to_owned())
    );
    assert_eq!(
        problem("git+ssh://git@host/org/repo.git//src?ref=main"),
        FetchProblem::TreeNotFile
    );
    assert_eq!(
        problem("git+ssh://git@host/org/repo.git//src/main.rs/?ref=main"),
        FetchProblem::FileNotTree
    );
    assert_eq!(
        problem("git+ssh://git@host/org/repo.git//src/main.rs?ref=v9"),
        FetchProblem::RefNotFound("v9".to_owned())
    );
    assert_eq!(
        problem("git+ssh://git@host/org/other.git//src/main.rs?ref=main"),
        FetchProblem::NotFound
    );

    fake.remove(file).unwrap();
    assert_eq!(
        problem(file),
        FetchProblem::PathNotInTree("src/main.rs".to_owned())
    );
    fake.delete_ref(file).unwrap();
    assert_eq!(problem(file), FetchProblem::RefNotFound("main".to_owned()));

    fake.set_file("s3://bucket/data", "d").unwrap();
    assert_eq!(problem("s3://bucket/data/"), FetchProblem::FileNotTree);
    fake.set_tree("s3://bucket/tree/", [FakeEntry::file("a", "a")])
        .unwrap();
    assert_eq!(problem("s3://bucket/tree"), FetchProblem::TreeNotFile);
    fake.remove("s3://bucket/data").unwrap();
    assert_eq!(problem("s3://bucket/data"), FetchProblem::NotFound);
    assert_eq!(problem("https://example.com/none"), FetchProblem::NotFound);
    for url in [
        "s3://bucket/data",
        "git+ssh://git@host/org/repo.git//src?ref=main",
    ] {
        assert_eq!(error(url).class(), ErrorClass::Definite);
    }
}

/// The call log records every call in order: the operation, the canonical URL, the
/// previous validator of a check, the revision of a content operation and the
/// entry, failed calls included.
#[test]
fn the_call_log_records_every_call_in_order() {
    let fake = FakeFetcher::new();
    let url = "HTTPS://Example.COM/a.txt#ttl=5";
    let canonical = "https://example.com/a.txt";
    let source = Source::parse(url).unwrap();
    fake.set_file(url, "a").unwrap();
    let at = resolved(&fake, &source).unwrap();
    resolve(&fake, &source, Some(&at.validator)).unwrap();
    content(&fake, &source, &at).unwrap();
    fake.fail_once(canonical, FetchProblem::NotFound).unwrap();
    resolve(&fake, &source, Some(&at.validator)).unwrap_err();
    let call = |operation, previous: Option<&Validator>, at: Option<&Resolved>| {
        Call {
            operation,
            url: canonical.to_owned(),
            previous: previous.cloned(),
            at: at.cloned(),
            entry: None,
        }
    };
    assert_eq!(fake.take_calls().unwrap(), [
        call(Operation::Resolve, None, None),
        call(Operation::Resolve, Some(&at.validator), None),
        call(Operation::Get, None, Some(&at)),
        call(Operation::Resolve, Some(&at.validator), None),
    ]);
    assert_eq!(fake.calls().unwrap(), Vec::new());
}

/// A cancelled request fails in the class "cancelled", before the operation and
/// between the parts of a file.
#[test]
fn cancellation_stops_an_operation() {
    let fake = FakeFetcher::new();
    let url = "https://example.com/big.bin";
    let source = Source::parse(url).unwrap();
    fake.set_file(url, vec![7_u8; CHUNK_SIZE.checked_mul(4).unwrap()])
        .unwrap();
    let at = resolved(&fake, &source).unwrap();

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = fake
        .resolve(&source, None, &Request::new(cancellation))
        .unwrap_err();
    assert_eq!(error.class(), ErrorClass::Cancelled);

    let cancellation = Cancellation::new();
    let mut sink = CancellingSink {
        cancellation: cancellation.clone(),
        received: 0,
    };
    let error = fake
        .get(&source, &at, &Request::new(cancellation), &mut sink)
        .unwrap_err();
    assert_eq!(error.problem(), &FetchProblem::Cancelled);
    assert_eq!(sink.received, CHUNK_SIZE);
}

/// Headers are taken on `https` and `http` URLs only; elsewhere they are a usage
/// error, and no text shows a header's value.
#[test]
fn headers_are_for_http_only_and_never_shown() {
    let fake = FakeFetcher::new();
    let headers = [("Authorization".to_owned(), "Bearer s3cr3t".to_owned())];
    let with_headers = request().with_headers(headers);
    assert!(!format!("{with_headers:?}").contains("s3cr3t"));
    assert!(format!("{with_headers:?}").contains("Authorization"));

    let https = "https://example.com/f";
    fake.set_file(https, "f").unwrap();
    fake.resolve(&Source::parse(https).unwrap(), None, &with_headers)
        .unwrap();

    let s3 = "s3://bucket/f";
    fake.set_file(s3, "f").unwrap();
    let error = fake
        .resolve(&Source::parse(s3).unwrap(), None, &with_headers)
        .unwrap_err();
    assert_eq!(
        error.problem(),
        &FetchProblem::HeadersNotAccepted(Scheme::S3)
    );
    assert_eq!(error.class(), ErrorClass::Usage);
    assert!(!error.to_string().contains("s3cr3t"));
    assert!(!format!("{error:?}").contains("s3cr3t"));
}

/// A fetcher needs only the cheap check and `get`; a tree operation on a fetcher
/// that keeps the defaults is a usage error.
#[test]
fn tree_operations_default_to_a_usage_error() {
    let fetcher = FileOnly;
    let tree = Source::parse("s3://bucket/prefix/").unwrap();
    let at = resolved(&fetcher, &tree).unwrap();
    let error = fetcher.list(&tree, &at, &request()).unwrap_err();
    assert_eq!(error.class(), ErrorClass::Usage);
    let error = fetcher
        .get_entry(
            &tree,
            &at,
            &Entry {
                path: "a".to_owned(),
                id: "1".to_owned(),
                size: None,
                executable: false,
                kind: EntryKind::File,
            },
            &request(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert_eq!(error.class(), ErrorClass::Usage);
    let file = Source::parse("https://example.com/").unwrap();
    assert_eq!(content(&fetcher, &file, &at).unwrap(), b"file-only");
}

/// The registry finds the fetcher of a registered scheme, finds the `git+https`
/// fetcher for the alias `git`, and fails for any other scheme with a message that
/// lists every registered scheme, sorted.
#[test]
fn the_registry_maps_schemes_to_fetchers() {
    let git = Arc::new(FakeFetcher::new());
    let web = Arc::new(FakeFetcher::new());
    let git_fetcher: Arc<dyn Fetcher> = git.clone();
    let web_fetcher: Arc<dyn Fetcher> = web.clone();
    let registry = Registry::from_pairs([
        (Scheme::S3, Arc::clone(&web_fetcher)),
        (Scheme::GitHttps, git_fetcher),
        (Scheme::Https, web_fetcher),
    ]);
    assert_eq!(registry.schemes(), [
        Scheme::GitHttps,
        Scheme::Https,
        Scheme::S3
    ]);

    let alias = Source::parse("git://host/repo.git//f?ref=main").unwrap();
    git.set_file("git+https://host/repo.git//f?ref=main", "f")
        .unwrap();
    registry
        .fetcher(&alias)
        .unwrap()
        .resolve(&alias, None, &request())
        .unwrap();
    assert_eq!(git.calls().unwrap().len(), 1);
    assert_eq!(web.calls().unwrap(), Vec::new());

    let https = Source::parse("https://example.com/f").unwrap();
    web.set_file("https://example.com/f", "f").unwrap();
    registry
        .fetcher(&https)
        .unwrap()
        .resolve(&https, None, &request())
        .unwrap();
    assert_eq!(web.calls().unwrap().len(), 1);
    assert_eq!(git.calls().unwrap().len(), 1);

    let unknown = registry
        .fetcher(&Source::parse("github://o/r//f?ref=main").unwrap())
        .err()
        .unwrap();
    assert_eq!(unknown.scheme, Scheme::Github);
    assert_eq!(
        unknown.to_string(),
        "this kizz cannot fetch `github` URLs; the supported schemes are `git+https`, `https`, \
         `s3`"
    );
    assert_eq!(
        Registry::new().fetcher(&https).err().unwrap().to_string(),
        "this kizz cannot fetch `https` URLs; it supports no scheme"
    );
}
