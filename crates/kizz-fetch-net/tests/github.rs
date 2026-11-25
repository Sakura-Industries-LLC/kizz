// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The GitHub fetcher against a loopback server that plays the GitHub REST API,
//! reached through `KIZZ_GITHUB_API` in the fetcher's environment map: the
//! resolution of a `ref` to a commit, the content at that commit, the media types
//! and the token, conditional checks, git's order of tags and branches, the classes
//! of refusals, directories, secrecy of the token, redirects to another origin, the
//! encoding of refs and paths, and cancellation. The fake API speaks TLS, with the
//! test authority trusted, because a token is sent over `https` only; one test shows
//! that nothing reaches an `http` API while a token is set. No test reaches the
//! network beyond `127.0.0.1`.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: the tests assert, compute, start threads, lock and unwrap"
)]

mod support;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use kizz_fetch::{
    Cancellation, ErrorClass, FetchError, FetchProblem, Fetcher, FileInfo, Request, Resolution,
    Resolved, Revision, Scheme, Source, Validator, ValidatorKind,
};
use kizz_fetch_net::{GithubFetcher, RAW_MEDIA_TYPE, SHA_MEDIA_TYPE};
use support::{Recorded, Reply, Server, Stall, request, trusting};

/// The token of the tests that set one.
const SECRET: &str = "ghp_secret_token_0123456789";

/// A reset time of a rate limit: 2027-01-01T00:00:00Z.
const RESET: u64 = 1_798_761_600;

/// A commit ID made of `digit`.
fn commit(digit: char) -> String {
    digit.to_string().repeat(40)
}

/// The repository that the fake API serves.
#[derive(Default)]
struct Repository {
    /// The commit of each full ref name, such as `refs/heads/main`.
    refs: BTreeMap<String, String>,
    /// The content of each (commit, path).
    files: BTreeMap<(String, String), Vec<u8>>,
    /// The paths that are directories, at every commit.
    directories: Vec<String>,
    /// The status of an answer for a missing ref: 404 or 422.
    missing_ref: u16,
    /// An answer that replaces every answer, when set.
    forced: Option<Reply>,
}

impl Repository {
    /// A repository whose branch `main` is at `head` and holds `dir/file.txt`.
    fn new(head: &str) -> Self {
        let mut repository = Self {
            missing_ref: 404,
            ..Self::default()
        };
        repository
            .refs
            .insert("refs/heads/main".to_owned(), head.to_owned());
        repository.files.insert(
            (head.to_owned(), "dir/file.txt".to_owned()),
            format!("content at {head}").into_bytes(),
        );
        repository.directories.push("dir".to_owned());
        repository
    }
}

/// The answer of the fake API to `recorded`, from `repository`.
fn answer(
    repository: &Repository,
    recorded: &Recorded,
) -> Reply {
    if let Some(forced) = &repository.forced {
        return forced.clone();
    }
    let target = recorded.target();
    if let Some(name) = target.strip_prefix("/repos/owner/repo/commits/") {
        let found = repository.refs.get(name).cloned().or_else(|| {
            repository
                .refs
                .values()
                .find(|&known| known == name)
                .cloned()
        });
        return match found {
            None => {
                Reply::new(
                    repository.missing_ref,
                    "{\"message\":\"No commit found for SHA\"}",
                )
                .header("Content-Type", "application/json; charset=utf-8")
            },
            Some(sha) => {
                let tag = format!("\"{sha}\"");
                let matched = recorded
                    .header("if-none-match")
                    .is_some_and(|value| value.split(", ").any(|known| known == tag));
                if matched {
                    Reply::new(304, "").header("ETag", &tag)
                } else {
                    Reply::new(200, sha.clone())
                        .header("Content-Type", "application/vnd.github.sha; charset=utf-8")
                        .header("ETag", &tag)
                }
            },
        };
    }
    if let Some(rest) = target.strip_prefix("/repos/owner/repo/contents/")
        && let Some((path, at)) = rest.split_once("?ref=")
    {
        if let Some(content) = repository.files.get(&(at.to_owned(), path.to_owned())) {
            return Reply::new(200, content.clone())
                .header("Content-Type", "application/vnd.github.raw; charset=utf-8");
        }
        if repository.directories.iter().any(|known| known == path) {
            return Reply::new(200, "[{\"name\":\"file.txt\",\"type\":\"file\"}]")
                .header("Content-Type", "application/json; charset=utf-8");
        }
    }
    Reply::new(404, "{\"message\":\"Not Found\"}")
        .header("Content-Type", "application/json; charset=utf-8")
}

/// A fake API over TLS that serves `repository`.
fn api(repository: &Arc<Mutex<Repository>>) -> Server {
    let shared = Arc::clone(repository);
    Server::https(move |recorded: &Recorded| answer(&shared.lock().unwrap(), recorded))
}

/// A fake API over plain `http` that serves `repository`.
fn plain_api(repository: &Arc<Mutex<Repository>>) -> Server {
    let shared = Arc::clone(repository);
    Server::http(move |recorded: &Recorded| answer(&shared.lock().unwrap(), recorded))
}

/// A fetcher of the API of `server`, with the further `pairs` in its environment,
/// which trusts the test authority.
fn fetcher(
    server: &Server,
    pairs: &[(&str, &str)],
) -> GithubFetcher {
    let base = server.url("");
    let mut all = vec![("KIZZ_GITHUB_API", base.as_str())];
    all.extend_from_slice(pairs);
    GithubFetcher::new(&trusting(&all))
}

/// The source of `url`.
fn source(url: &str) -> Source {
    Source::parse(url).unwrap()
}

/// The answer of a check of `url` against `previous`.
fn resolve(
    fetcher: &GithubFetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Result<Resolution, FetchError> {
    fetcher.resolve(&source(url), previous, &request())
}

/// The validator and revision of a check of `url` that must answer "changed".
fn changed(
    fetcher: &GithubFetcher,
    url: &str,
    previous: Option<&Validator>,
) -> Resolved {
    match resolve(fetcher, url, previous).unwrap() {
        Resolution::Changed(resolved) => resolved,
        Resolution::Unchanged(newer) => panic!("{url} answered unchanged: {newer:?}"),
    }
}

/// The content of `url` at `at`, with `request`.
fn content_with(
    fetcher: &GithubFetcher,
    url: &str,
    at: &Resolved,
    request: &Request,
) -> Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    let info = fetcher.get(&source(url), at, request, &mut bytes)?;
    assert_eq!(info, FileInfo::default(), "the API gives no executable bit");
    Ok(bytes)
}

/// The content of `url` at `at`.
fn content(
    fetcher: &GithubFetcher,
    url: &str,
    at: &Resolved,
) -> Result<Vec<u8>, FetchError> {
    content_with(fetcher, url, at, &request())
}

/// The resolution of a source at `sha`, as a check gives it.
fn at(sha: &str) -> Resolved {
    Resolved {
        validator: Validator::new([(ValidatorKind::Commit, sha.to_owned())]),
        revision: Some(Revision::new(sha)),
    }
}

/// The URL of the test file at `git_ref`.
fn file_url(git_ref: &str) -> String {
    format!("github://owner/repo//dir/file.txt?ref={git_ref}")
}

/// The targets of the requests that `server` received.
fn targets(server: &Server) -> Vec<String> {
    server
        .requests()
        .iter()
        .map(|recorded| recorded.target().to_owned())
        .collect()
}

/// A file at a branch resolves to the commit that the API gives, with the
/// commit as the validator's commit part and as the revision, and its content is
/// read at that commit, never at the branch name. The requests carry the media
/// types of the two endpoints.
#[test]
fn a_branch_resolves_to_its_commit_and_the_file_is_read_there() {
    let head = commit('a');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    repository.lock().unwrap().files.insert(
        ("main".to_owned(), "dir/file.txt".to_owned()),
        b"content at the branch name".to_vec(),
    );
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let resolved = changed(&github, &file_url("main"), None);
    assert_eq!(
        resolved.validator.get(ValidatorKind::Commit),
        Some(head.as_str())
    );
    assert_eq!(resolved.revision, Some(Revision::new(head.clone())));
    let bytes = content(&github, &file_url("main"), &resolved).unwrap();
    assert_eq!(bytes, format!("content at {head}").into_bytes());
    assert_eq!(targets(&server), [
        "/repos/owner/repo/commits/refs/tags/main".to_owned(),
        "/repos/owner/repo/commits/refs/heads/main".to_owned(),
        format!("/repos/owner/repo/contents/dir/file.txt?ref={head}"),
    ]);
    let requests = server.requests();
    assert_eq!(requests[0].header("accept"), Some(SHA_MEDIA_TYPE));
    assert_eq!(requests[1].header("accept"), Some(SHA_MEDIA_TYPE));
    assert_eq!(requests[2].header("accept"), Some(RAW_MEDIA_TYPE));
    assert_eq!(SHA_MEDIA_TYPE, "application/vnd.github.sha");
    assert!(
        RAW_MEDIA_TYPE.starts_with("application/vnd.github.raw"),
        "{RAW_MEDIA_TYPE}"
    );
}

/// A name and a value of a caller environment.
type Pair = (&'static str, &'static str);

/// The token is `GITHUB_TOKEN`, else `GH_TOKEN`, sent on every request to the
/// `https` API; with neither, no authorization header is sent.
#[test]
fn the_token_comes_from_github_token_then_gh_token() {
    let head = commit('b');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let cases: [(&[Pair], Option<&str>); 5] = [
        (&[("GITHUB_TOKEN", "first")][..], Some("Bearer first")),
        (&[("GH_TOKEN", "second")][..], Some("Bearer second")),
        (
            &[("GITHUB_TOKEN", "first"), ("GH_TOKEN", "second")][..],
            Some("Bearer first"),
        ),
        (
            &[("GITHUB_TOKEN", ""), ("GH_TOKEN", "second")][..],
            Some("Bearer second"),
        ),
        (&[][..], None),
    ];
    for (pairs, expected) in cases {
        let server = api(&repository);
        let github = fetcher(&server, pairs);
        let resolved = changed(&github, &file_url("main"), None);
        content(&github, &file_url("main"), &resolved).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 3, "{pairs:?}");
        for recorded in requests {
            assert_eq!(recorded.header("authorization"), expected, "{pairs:?}");
        }
    }
}

/// A second check is conditional: `If-None-Match` names the commit of the first,
/// and a 304 answers "unchanged". After the branch moves, the old validator
/// answers the new commit. A full commit ID that the validator already names needs
/// no request.
#[test]
fn a_second_check_is_conditional() {
    let first = commit('c');
    let repository = Arc::new(Mutex::new(Repository::new(&first)));
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let resolved = changed(&github, &file_url("main"), None);
    let count = server.requests().len();
    assert_eq!(
        resolve(&github, &file_url("main"), Some(&resolved.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    let requests = server.requests();
    let checks = &requests[count..];
    assert!(!checks.is_empty());
    for recorded in checks {
        let condition = recorded.header("if-none-match").unwrap();
        assert!(condition.contains(&format!("\"{first}\"")), "{condition}");
    }
    assert_eq!(
        checks.last().unwrap().target(),
        "/repos/owner/repo/commits/refs/heads/main"
    );

    let second = commit('d');
    repository
        .lock()
        .unwrap()
        .refs
        .insert("refs/heads/main".to_owned(), second.clone());
    let moved = changed(&github, &file_url("main"), Some(&resolved.validator));
    assert_eq!(
        moved.validator.get(ValidatorKind::Commit),
        Some(second.as_str())
    );
    assert_eq!(moved.revision, Some(Revision::new(second.clone())));

    let before = server.requests().len();
    assert_eq!(
        resolve(&github, &file_url(&second), Some(&moved.validator)).unwrap(),
        Resolution::Unchanged(None)
    );
    assert_eq!(
        server.requests().len(),
        before,
        "no request for a known commit"
    );
    let pinned = changed(&github, &file_url(&second), Some(&resolved.validator));
    assert_eq!(
        pinned.validator.get(ValidatorKind::Commit),
        Some(second.as_str())
    );
    assert_eq!(
        server.requests().last().unwrap().target(),
        format!("/repos/owner/repo/commits/{second}")
    );
}

/// A name that is both a tag and a branch resolves to the tag;
/// `refs/heads/<name>` resolves to the branch with one request.
#[test]
fn a_tag_wins_over_a_branch() {
    let tag = commit('e');
    let branch = commit('f');
    let repository = Arc::new(Mutex::new(Repository::new(&branch)));
    {
        let mut shared = repository.lock().unwrap();
        shared.refs.insert("refs/tags/v1".to_owned(), tag.clone());
        shared
            .refs
            .insert("refs/heads/v1".to_owned(), branch.clone());
    }
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let by_name = changed(&github, &file_url("v1"), None);
    assert_eq!(
        by_name.validator.get(ValidatorKind::Commit),
        Some(tag.as_str())
    );
    assert_eq!(targets(&server), ["/repos/owner/repo/commits/refs/tags/v1"]);
    let full = changed(&github, &file_url("refs/heads/v1"), None);
    assert_eq!(
        full.validator.get(ValidatorKind::Commit),
        Some(branch.as_str())
    );
    assert_eq!(targets(&server), [
        "/repos/owner/repo/commits/refs/tags/v1",
        "/repos/owner/repo/commits/refs/heads/v1"
    ]);
}

/// A rate-limit refusal, a 403 or a 429 with no requests remaining or with a
/// `Retry-After`, is "no answer"; its message holds the reset time and suggests a
/// token.
#[test]
fn a_rate_limit_is_no_answer() {
    let head = commit('1');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let reset = RESET.to_string();
    for status in [403, 429] {
        repository.lock().unwrap().forced = Some(
            Reply::new(status, "{\"message\":\"API rate limit exceeded\"}")
                .header("X-RateLimit-Remaining", "0")
                .header("X-RateLimit-Reset", &reset),
        );
        for error in [
            resolve(&github, &file_url("main"), None).unwrap_err(),
            content(&github, &file_url("main"), &at(&head)).unwrap_err(),
        ] {
            assert_eq!(error.problem(), &FetchProblem::RateLimited {
                resets_at: Some(RESET)
            });
            assert_eq!(error.class(), ErrorClass::NoAnswer);
            let text = error.to_string();
            assert!(text.contains("2027-01-01T00:00:00Z"), "{text}");
            assert!(text.contains("GITHUB_TOKEN"), "{text}");
        }
    }
    repository.lock().unwrap().forced =
        Some(Reply::new(403, "secondary rate limit").header("Retry-After", "60"));
    let error = resolve(&github, &file_url("main"), None).unwrap_err();
    assert!(
        matches!(error.problem(), FetchProblem::RateLimited {
            resets_at: Some(_)
        }),
        "{error}"
    );
    assert_eq!(error.class(), ErrorClass::NoAnswer);
    assert!(error.to_string().contains("resets at"), "{error}");
}

/// A 404 for the file, a 404 or a 422 for the ref, and a plain 403 are
/// "definite", and their messages say which of them it is.
#[test]
fn definite_answers_say_what_they_are() {
    let head = commit('2');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let server = api(&repository);
    let github = fetcher(&server, &[]);

    let missing_file = content(
        &github,
        "github://owner/repo//dir/missing.txt?ref=main",
        &at(&head),
    )
    .unwrap_err();
    assert_eq!(
        missing_file.problem(),
        &FetchProblem::PathNotInTree("dir/missing.txt".to_owned())
    );
    assert_eq!(missing_file.class(), ErrorClass::Definite);
    assert!(
        missing_file
            .to_string()
            .contains("the path `dir/missing.txt` is not in the repository"),
        "{missing_file}"
    );

    for status in [404, 422] {
        repository.lock().unwrap().missing_ref = status;
        let missing_ref = resolve(&github, &file_url("nope"), None).unwrap_err();
        assert_eq!(
            missing_ref.problem(),
            &FetchProblem::RefNotFound("nope".to_owned())
        );
        assert_eq!(missing_ref.class(), ErrorClass::Definite);
        let text = missing_ref.to_string();
        assert!(
            text.contains("the ref `nope` does not exist in the repository"),
            "{text}"
        );
        assert!(text.contains("neither a tag nor a branch"), "{text}");
    }

    repository.lock().unwrap().forced = Some(Reply::new(403, "{\"message\":\"Forbidden\"}"));
    for denied in [
        resolve(&github, &file_url("main"), None).unwrap_err(),
        content(&github, &file_url("main"), &at(&head)).unwrap_err(),
    ] {
        assert_eq!(denied.problem(), &FetchProblem::AccessDenied);
        assert_eq!(denied.class(), ErrorClass::Definite);
        assert!(denied.to_string().contains("access denied"), "{denied}");
    }
}

/// A directory at the path fails, "definite", with a message that points at the
/// `git+https://github.com/...` form.
#[test]
fn a_directory_points_at_git_https() {
    let head = commit('3');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let url = "github://owner/repo//dir?ref=main";
    let resolved = changed(&github, url, None);
    let error = content(&github, url, &resolved).unwrap_err();
    assert_eq!(error.problem(), &FetchProblem::NotAFile("dir".to_owned()));
    assert_eq!(error.class(), ErrorClass::Definite);
    let text = error.to_string();
    assert!(
        text.contains("git+https://github.com/owner/repo.git//dir/?ref=main"),
        "{text}"
    );
}

/// The token reaches the `https` API and never appears in an error, a validator, a
/// revision or the fetcher's `Debug` form.
#[test]
fn the_token_never_appears() {
    let head = commit('4');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let server = api(&repository);
    let github = fetcher(&server, &[("GITHUB_TOKEN", SECRET)]);
    let resolved = changed(&github, &file_url("main"), None);
    let bearer = format!("Bearer {SECRET}");
    assert_eq!(
        server.requests()[0].header("authorization"),
        Some(bearer.as_str())
    );
    let mut shown = vec![
        format!("{:?}", resolved.validator),
        format!("{:?}", resolved.revision),
        format!("{github:?}"),
    ];
    let mut errors = vec![
        resolve(&github, &file_url("nope"), None).unwrap_err(),
        content(
            &github,
            "github://owner/repo//dir/missing.txt?ref=main",
            &resolved,
        )
        .unwrap_err(),
        content(&github, "github://owner/repo//dir?ref=main", &resolved).unwrap_err(),
    ];
    for forced in [
        Reply::new(403, "rate").header("X-RateLimit-Remaining", "0"),
        Reply::new(403, "forbidden"),
        Reply::new(401, "bad credentials"),
        Reply::new(500, "failed"),
    ] {
        repository.lock().unwrap().forced = Some(forced);
        errors.push(resolve(&github, &file_url("main"), None).unwrap_err());
    }
    for error in &errors {
        shown.push(error.to_string());
        shown.push(format!("{error:?}"));
    }
    for text in shown {
        assert!(!text.contains(SECRET), "{text}");
    }
}

/// Setting the cancellation while the API stalls in the middle of a file ends
/// `get` with "cancelled" in under 2 seconds.
#[test]
fn a_cancelled_transfer_reports_cancelled() {
    let server = Server::http(|_: &Recorded| {
        Reply::new(200, "the first part")
            .header("Content-Type", "application/vnd.github.raw")
            .stalling(Stall::MidBody(1_000_000))
    });
    let github = fetcher(&server, &[]);
    let cancellation = Cancellation::new();
    let cancelling = cancellation.clone();
    let started = Instant::now();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        cancelling.cancel();
    });
    let outcome = content_with(
        &github,
        &file_url("main"),
        &at(&commit('5')),
        &Request::new(cancellation),
    );
    let elapsed = started.elapsed();
    trigger.join().unwrap();
    let stopped = outcome.unwrap_err();
    assert_eq!(stopped.problem(), &FetchProblem::Cancelled);
    assert_eq!(stopped.class(), ErrorClass::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

/// Request headers are for `https` and `http` only: a `github` request with
/// headers is a usage error, made before any request.
#[test]
fn headers_are_not_accepted() {
    let head = commit('6');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let with_headers =
        request().with_headers([("Authorization".to_owned(), "Bearer other".to_owned())]);
    let error = github
        .resolve(&source(&file_url("main")), None, &with_headers)
        .unwrap_err();
    assert_eq!(
        error.problem(),
        &FetchProblem::HeadersNotAccepted(Scheme::Github)
    );
    assert!(server.requests().is_empty());
}

/// With a token set and an `http` API, every operation is a usage error that names
/// `KIZZ_GITHUB_API`, made before any request, so nothing reaches the server and
/// the token never travels in clear text. With no token set, the `http` API is used
/// anonymously.
#[test]
fn a_token_is_never_sent_to_an_http_api() {
    let head = commit('7');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    for pairs in [&[("GITHUB_TOKEN", SECRET)][..], &[("GH_TOKEN", SECRET)][..]] {
        let server = plain_api(&repository);
        let github = fetcher(&server, pairs);
        for error in [
            resolve(&github, &file_url("main"), None).unwrap_err(),
            content(&github, &file_url("main"), &at(&head)).unwrap_err(),
        ] {
            assert!(
                matches!(error.problem(), FetchProblem::Usage(_)),
                "{pairs:?}: {error}"
            );
            let text = error.to_string();
            assert!(text.contains("KIZZ_GITHUB_API"), "{text}");
            assert!(text.contains("`https`"), "{text}");
            assert!(!text.contains(SECRET), "{text}");
        }
        assert!(server.requests().is_empty(), "{pairs:?}");
    }

    let server = plain_api(&repository);
    let github = fetcher(&server, &[]);
    let resolved = changed(&github, &file_url("main"), None);
    assert_eq!(
        content(&github, &file_url("main"), &resolved).unwrap(),
        format!("content at {head}").into_bytes()
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for recorded in requests {
        assert_eq!(recorded.header("authorization"), None);
    }
}

/// An answer of the API that redirects to another origin is followed, and the
/// token goes to the API's origin only: the redirect's target receives no
/// authorization header.
#[test]
fn a_redirect_to_another_origin_carries_no_token() {
    let head = commit('8');
    let elsewhere = Server::https(|_: &Recorded| {
        Reply::new(200, "content elsewhere").header("Content-Type", "application/vnd.github.raw")
    });
    let location = elsewhere.url("/raw/dir/file.txt");
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    let shared = Arc::clone(&repository);
    let server = Server::https(move |recorded: &Recorded| {
        if recorded.target().starts_with("/repos/owner/repo/contents/") {
            Reply::new(302, "").header("Location", &location)
        } else {
            answer(&shared.lock().unwrap(), recorded)
        }
    });
    let github = fetcher(&server, &[("GITHUB_TOKEN", SECRET)]);
    let resolved = changed(&github, &file_url("main"), None);
    assert_eq!(
        content(&github, &file_url("main"), &resolved).unwrap(),
        b"content elsewhere".to_vec()
    );
    let bearer = format!("Bearer {SECRET}");
    let asked = server.requests();
    assert_eq!(asked.len(), 3);
    assert_eq!(
        asked[2].target(),
        format!("/repos/owner/repo/contents/dir/file.txt?ref={head}")
    );
    for recorded in asked {
        assert_eq!(recorded.header("authorization"), Some(bearer.as_str()));
    }
    let redirected = elsewhere.requests();
    assert_eq!(redirected.len(), 1);
    assert_eq!(redirected[0].target(), "/raw/dir/file.txt");
    assert_eq!(redirected[0].header("authorization"), None);
}

/// A `ref` that holds `/` and a path with characters that a URL path escapes
/// reach the API as the request targets that name them: the ref's `/` kept, as
/// git names it, and the path's space, `#` and `%` escaped.
#[test]
fn refs_and_paths_reach_the_api_encoded() {
    let head = commit('9');
    let repository = Arc::new(Mutex::new(Repository::new(&head)));
    {
        let mut shared = repository.lock().unwrap();
        shared
            .refs
            .insert("refs/heads/feature/x".to_owned(), head.clone());
        shared.files.insert(
            (head.clone(), "a%20b/c%23d%25e.txt".to_owned()),
            b"special".to_vec(),
        );
    }
    let server = api(&repository);
    let github = fetcher(&server, &[]);
    let url = "github://owner/repo//a%20b/c%23d%25e.txt?ref=feature%2Fx";
    let resolved = changed(&github, url, None);
    assert_eq!(
        resolved.validator.get(ValidatorKind::Commit),
        Some(head.as_str())
    );
    assert_eq!(
        content(&github, url, &resolved).unwrap(),
        b"special".to_vec()
    );
    assert_eq!(targets(&server), [
        "/repos/owner/repo/commits/refs/tags/feature/x".to_owned(),
        "/repos/owner/repo/commits/refs/heads/feature/x".to_owned(),
        format!("/repos/owner/repo/contents/a%20b/c%23d%25e.txt?ref={head}"),
    ]);
}
