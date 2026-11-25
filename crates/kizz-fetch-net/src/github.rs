// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `github` fetcher: one file of a GitHub repository, through the GitHub REST
//! API.
//!
//! * The cheap check, [`Fetcher::resolve`], asks the commits endpoint for the commit that
//!   the `ref` names, with the media type [`SHA_MEDIA_TYPE`], which answers the bare
//!   commit ID, and with `If-None-Match` naming the previous commit (and the previous
//!   `ETag`, when the server sent one), so that an answer of 304 is "unchanged". A short
//!   name is tried as the tag `refs/tags/<name>` first and as the branch
//!   `refs/heads/<name>` second, git's order; a full `refs/...` name and a full commit ID
//!   are asked for as written. A full commit ID that the previous validator already names
//!   needs no request.
//! * Every validator holds the resolved commit as its [`ValidatorKind::Commit`] part, and
//!   the revision is that commit.
//! * [`Fetcher::get`] reads the file from the contents endpoint at the resolved commit,
//!   never at the `ref`, with the media type [`RAW_MEDIA_TYPE`], and streams it to the
//!   sink. The API answers a directory with a JSON listing instead of raw content: that
//!   is an error that points at the `git+https` form, which fetches a tree. The API does
//!   not give a file's mode, so the file is reported as not executable.
//! * The token is [`GITHUB_TOKEN`], else [`GH_TOKEN`], of the caller environment, sent as
//!   `Authorization: Bearer` to the API's origin only; without either the requests are
//!   anonymous. The API is at [`GITHUB_API`], or at the URL that [`KIZZ_GITHUB_API`]
//!   names, for GitHub Enterprise and for tests.
//! * A token is sent over `https` only. When a token is set and [`KIZZ_GITHUB_API`] is an
//!   `http` URL, every operation is a usage error that names [`KIZZ_GITHUB_API`], made
//!   before any request, so the token never travels in clear text; the error is not a
//!   silent fall back to anonymous requests, which would make a private repository look
//!   missing. An `http` API with no token set is used anonymously.
//! * A refusal for a rate limit, a 403 or a 429 with no requests remaining or with a
//!   `Retry-After`, is "no answer" and says when the limit resets; anonymous, it suggests
//!   a token. A ref that does not exist, a path that is not in the repository, and any
//!   other 401, 403 or 404 are "definite".
//! * The transport is the HTTP fetcher's: the same proxies, trust store, time limits,
//!   redirect rules and cancellation.
//! * The token is never in an error, a validator, a revision or a `Debug` form.

use std::{collections::BTreeMap, fmt, io};

use kizz_fetch::{
    FetchError, FetchProblem, Fetcher, FileInfo, Location, Request, Resolution, Resolved, Revision,
    Source, Validator, ValidatorKind, is_full_commit_id,
};
use ureq::{
    Body,
    http::{HeaderMap, Response},
};

use crate::http::{HttpFetcher, header_text, retry_after};

/// `GITHUB_TOKEN`: the token of the GitHub API requests; it wins over [`GH_TOKEN`].
pub const GITHUB_TOKEN: &str = "GITHUB_TOKEN";

/// `GH_TOKEN`: the token of the GitHub API requests when [`GITHUB_TOKEN`] is not
/// set.
pub const GH_TOKEN: &str = "GH_TOKEN";

/// `KIZZ_GITHUB_API`: the URL of the GitHub API, in place of [`GITHUB_API`], for
/// GitHub Enterprise and for tests. It is an `https` URL, or an `http` URL when no
/// token is set: with a token, an `http` URL makes every operation a usage error that
/// names it, and no request is sent.
pub const KIZZ_GITHUB_API: &str = "KIZZ_GITHUB_API";

/// The URL of the GitHub API when [`KIZZ_GITHUB_API`] does not name another.
pub const GITHUB_API: &str = "https://api.github.com";

/// The media type of a check: the commits endpoint answers the bare commit ID.
pub const SHA_MEDIA_TYPE: &str = "application/vnd.github.sha";

/// The media type of a file's content: the contents endpoint answers the raw
/// content of a file.
pub const RAW_MEDIA_TYPE: &str = "application/vnd.github.raw+json";

/// The names of the token, in the order they are tried.
const TOKEN_ORDER: [&str; 2] = [GITHUB_TOKEN, GH_TOKEN];

/// The most bytes of an answer that are kept to be read: a commit ID, or the
/// start of a JSON answer of the contents endpoint.
const KEPT: usize = 1024;

/// What the user can do when anonymous requests are refused.
const TOKEN_HINT: &str = "anonymous requests to the GitHub API have a low rate limit and cannot \
                          read private repositories: set `GITHUB_TOKEN` or `GH_TOKEN` to a token";

/// The token of the API requests: the name it came from, and its value, which is
/// never printed.
#[derive(Clone)]
struct Token {
    /// The name it came from, such as `GITHUB_TOKEN`.
    name: &'static str,
    /// The token.
    value: String,
}

/// The URL of the GitHub API.
#[derive(Clone)]
enum Api {
    /// A URL that kizz can send requests to.
    Valid {
        /// The URL, without a trailing `/`; it may hold a credential and is never
        /// printed.
        base: String,
        /// The URL without its userinfo, for the `Debug` form.
        shown: String,
        /// Whether it is an `https` URL, the only kind that a token is sent to.
        secure: bool,
    },
    /// A URL that is not an `https` or `http` URL without a query or a fragment.
    Invalid,
}

impl Api {
    /// The API of `environment`: [`KIZZ_GITHUB_API`] when it is set, else
    /// [`GITHUB_API`].
    fn new(environment: &BTreeMap<String, String>) -> Self {
        let written = environment
            .get(KIZZ_GITHUB_API)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or(GITHUB_API);
        let base = written.trim_end_matches('/');
        if base.contains(['?', '#']) || !HttpFetcher::can_send(base) {
            return Self::Invalid;
        }
        Self::Valid {
            base: base.to_owned(),
            shown: without_userinfo(base),
            secure: base
                .get(.."https://".len())
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://")),
        }
    }
}

/// `url` without the userinfo of its authority.
fn without_userinfo(url: &str) -> String {
    let Some((scheme, after)) = url.split_once("://") else {
        return String::new();
    };
    let end = after.find(['/', '?']).unwrap_or(after.len());
    let (Some(authority), Some(rest)) = (after.get(..end), after.get(end..)) else {
        return String::new();
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_userinfo, host)| host);
    format!("{scheme}://{host}{rest}")
}

/// The fetcher of `github` URLs.
///
/// It is built from the caller environment and keeps nothing between operations
/// but what its HTTP transport keeps. Its `Debug` form shows the API's URL without
/// userinfo, the name that the token came from, and the transport's `Debug` form;
/// it shows no token.
pub struct GithubFetcher {
    /// The transport.
    http: HttpFetcher,
    /// The token, if the caller environment gives one.
    token: Option<Token>,
    /// The API.
    api: Api,
}

/// The parts of a `github` source that the requests need.
struct Repository<'source> {
    /// The owner.
    owner: &'source str,
    /// The repository's name.
    name: &'source str,
    /// The path in the repository, percent-decoded.
    path: &'source str,
    /// The `ref`, percent-decoded.
    git_ref: &'source str,
}

/// What the commits endpoint answered about one name of a `ref`.
enum Answer {
    /// 304: the commit is one that `If-None-Match` named.
    NotModified,
    /// The commit, and the answer's `ETag` if it has one.
    Commit {
        /// The commit ID, lower-cased.
        commit: String,
        /// The `ETag`, as sent.
        etag: Option<String>,
    },
    /// 404 or 422: the name is not a ref of the repository.
    Missing,
}

/// What a refused request asked for, which decides what a 404 means.
#[derive(Clone, Copy)]
enum Asked<'source> {
    /// A commit, for the `ref`.
    Commit(&'source str),
    /// The file at `path`, at `commit`.
    File {
        /// The path in the repository.
        path: &'source str,
        /// The commit.
        commit: &'source str,
    },
}

impl GithubFetcher {
    /// The fetcher of the caller environment `environment`. It reads
    /// [`GITHUB_TOKEN`], [`GH_TOKEN`] and [`KIZZ_GITHUB_API`] there, and what the HTTP
    /// fetcher reads, and never the process environment.
    #[must_use]
    pub fn new(environment: &BTreeMap<String, String>) -> Self {
        let token = TOKEN_ORDER.iter().find_map(|&name| {
            environment
                .get(name)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(|value| {
                    Token {
                        name,
                        value: value.to_owned(),
                    }
                })
        });
        Self {
            http: HttpFetcher::new(environment),
            token,
            api: Api::new(environment),
        }
    }

    /// The API's URL, or the usage error of a [`KIZZ_GITHUB_API`] that names none,
    /// or that is an `http` URL while a token is set: a token is sent over `https`
    /// only, and this error comes before any request.
    fn base(
        &self,
        source: &Source,
    ) -> Result<&str, FetchError> {
        match (&self.api, &self.token) {
            (Api::Valid { secure: false, .. }, Some(token)) => {
                Err(FetchError::new(
                    source,
                    FetchProblem::Usage(format!(
                        "`KIZZ_GITHUB_API` is an `http` URL and a token is set in `{}`: kizz \
                         sends a token over `https` only",
                        token.name
                    )),
                )
                .with_hint(format!(
                    "make `KIZZ_GITHUB_API` an `https` URL, or unset `{}` to use the API \
                     anonymously",
                    token.name
                )))
            },
            (Api::Valid { base, .. }, _) => Ok(base),
            (Api::Invalid, _) => {
                Err(FetchError::new(
                    source,
                    FetchProblem::Usage(
                        "`KIZZ_GITHUB_API` is not an `https` or `http` URL without a query that \
                         kizz can send requests to"
                            .to_owned(),
                    ),
                ))
            },
        }
    }

    /// The headers that go to the API's origin only: the token's authorization,
    /// for an `https` API only.
    fn origin_headers(&self) -> Vec<(String, String)> {
        match (&self.api, &self.token) {
            (Api::Valid { secure: true, .. }, Some(token)) => {
                vec![(
                    "Authorization".to_owned(),
                    format!("Bearer {}", token.value),
                )]
            },
            _ => Vec::new(),
        }
    }

    /// The URL of the repository of `repository` in the API.
    fn repository_url(
        &self,
        source: &Source,
        repository: &Repository<'_>,
    ) -> Result<String, FetchError> {
        Ok(format!(
            "{}/repos/{}/{}",
            self.base(source)?,
            encode_path(repository.owner),
            encode_path(repository.name)
        ))
    }

    /// Ask the commits endpoint for the commit of `name`, with `If-None-Match`
    /// naming `previous` when given.
    fn commit_of(
        &self,
        source: &Source,
        repository: &Repository<'_>,
        name: &str,
        previous: Option<&str>,
        request: &Request,
    ) -> Result<Answer, FetchError> {
        let url = format!(
            "{}/commits/{}",
            self.repository_url(source, repository)?,
            encode_path(name)
        );
        let mut headers = vec![("Accept", SHA_MEDIA_TYPE.to_owned())];
        if let Some(previous) = previous {
            headers.push(("If-None-Match", previous.to_owned()));
        }
        let response =
            self.http
                .open_url(source, &url, &self.origin_headers(), &headers, request)?;
        match response.status().as_u16() {
            304 if previous.is_some() => Ok(Answer::NotModified),
            200..=299 => {
                let etag = header_text(response.headers(), "etag");
                let mut kept = Kept::default();
                self.http.copy(source, response, request, &mut kept)?;
                let text = String::from_utf8_lossy(&kept.bytes);
                let commit = text.trim();
                if kept.overflow || !is_full_commit_id(commit) {
                    return Err(FetchError::new(
                        source,
                        FetchProblem::Connection(
                            "the GitHub API answered something that is not a commit ID".to_owned(),
                        ),
                    ));
                }
                Ok(Answer::Commit {
                    commit: commit.to_ascii_lowercase(),
                    etag,
                })
            },
            404 | 422 => Ok(Answer::Missing),
            _ => Err(self.refusal(source, &response, Asked::Commit(repository.git_ref))),
        }
    }

    /// The error of an answer of the API that is neither a success nor an answer
    /// that the caller reads itself, to a request for `asked`.
    fn refusal(
        &self,
        source: &Source,
        response: &Response<Body>,
        asked: Asked<'_>,
    ) -> FetchError {
        let status = response.status().as_u16();
        let headers = response.headers();
        if matches!(status, 403 | 429)
            && let Some(problem) = rate_limit(headers)
        {
            let error = FetchError::new(source, problem);
            return match &self.token {
                None => error.with_hint(TOKEN_HINT),
                Some(token) => {
                    error.with_hint(format!(
                        "the rate limit of the token of `{}` was reached; wait until it resets",
                        token.name
                    ))
                },
            };
        }
        match status {
            401 | 403 => {
                let error = FetchError::new(source, FetchProblem::AccessDenied);
                match &self.token {
                    None => error.with_hint(TOKEN_HINT),
                    Some(token) => {
                        error.with_hint(format!(
                            "the GitHub API refused the token of `{}`, or the token cannot read \
                             the repository",
                            token.name
                        ))
                    },
                }
            },
            404 => {
                match asked {
                    Asked::Commit(git_ref) => self.ref_not_found(source, git_ref),
                    Asked::File { path, commit } => path_not_found(source, path, commit),
                }
            },
            429 => {
                FetchError::new(source, FetchProblem::TooManyRequests {
                    resets_at: retry_after(headers),
                })
            },
            _ => {
                FetchError::new(
                    source,
                    FetchProblem::from_http_status(status).unwrap_or(FetchProblem::Refused(status)),
                )
            },
        }
    }

    /// The error of a `ref` that names no tag, branch or commit of the
    /// repository.
    fn ref_not_found(
        &self,
        source: &Source,
        git_ref: &str,
    ) -> FetchError {
        let tried = if is_full_commit_id(git_ref) || git_ref.starts_with("refs/") {
            format!("`{git_ref}` names no commit of the repository")
        } else {
            format!("`{git_ref}` is neither a tag nor a branch of the repository")
        };
        let error = FetchError::new(source, FetchProblem::RefNotFound(git_ref.to_owned()));
        if self.token.is_none() {
            error.with_hint(format!(
                "{tried}, or the repository does not exist or is private; {TOKEN_HINT}"
            ))
        } else {
            error.with_hint(format!(
                "{tried}, or the repository does not exist or the token cannot read it"
            ))
        }
    }
}

impl fmt::Debug for GithubFetcher {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let api = match &self.api {
            Api::Valid { shown, .. } => shown.as_str(),
            Api::Invalid => "(not a URL that kizz can use)",
        };
        f.debug_struct("GithubFetcher")
            .field("api", &api)
            .field("token", &self.token.as_ref().map(|token| token.name))
            .field("http", &self.http)
            .finish()
    }
}

impl Fetcher for GithubFetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let repository = repository_of(source)?;
        let previous_commit = previous.and_then(|validator| validator.get(ValidatorKind::Commit));
        if is_full_commit_id(repository.git_ref)
            && previous_commit.is_some_and(|commit| commit.eq_ignore_ascii_case(repository.git_ref))
        {
            return Ok(Resolution::Unchanged(None));
        }
        let condition = previous.and_then(if_none_match);
        for name in names(repository.git_ref) {
            let (commit, etag) =
                match self.commit_of(source, &repository, &name, condition.as_deref(), request)? {
                    Answer::NotModified => return Ok(Resolution::Unchanged(None)),
                    Answer::Missing => continue,
                    Answer::Commit { commit, etag } => (commit, etag),
                };
            let mut parts = vec![(ValidatorKind::Commit, commit.clone())];
            if let Some(etag) = etag {
                parts.push((ValidatorKind::ETag, etag));
            }
            let resolved = Resolved {
                validator: Validator::new(parts),
                revision: Some(Revision::new(commit.clone())),
            };
            return Ok(match previous {
                Some(previous) if previous_commit == Some(commit.as_str()) => {
                    if previous == &resolved.validator {
                        Resolution::Unchanged(None)
                    } else {
                        Resolution::Unchanged(Some(resolved))
                    }
                },
                _ => Resolution::Changed(resolved),
            });
        }
        Err(self.ref_not_found(source, repository.git_ref))
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let repository = repository_of(source)?;
        let commit = at
            .validator
            .get(ValidatorKind::Commit)
            .or_else(|| is_full_commit_id(repository.git_ref).then_some(repository.git_ref))
            .filter(|commit| is_full_commit_id(commit))
            .ok_or_else(|| {
                FetchError::new(
                    source,
                    FetchProblem::Usage(
                        "a `github` file is read at the commit that a check resolved, and none \
                         was given"
                            .to_owned(),
                    ),
                )
            })?;
        let url = format!(
            "{}/contents/{}?ref={commit}",
            self.repository_url(source, &repository)?,
            encode_path(repository.path)
        );
        let headers = [("Accept", RAW_MEDIA_TYPE.to_owned())];
        let response =
            self.http
                .open_url(source, &url, &self.origin_headers(), &headers, request)?;
        let status = response.status().as_u16();
        if !(200..=299).contains(&status) {
            return Err(self.refusal(source, &response, Asked::File {
                path: repository.path,
                commit,
            }));
        }
        if is_json(response.headers()) {
            let mut kept = Kept::default();
            self.http.copy(source, response, request, &mut kept)?;
            return Err(not_a_file(source, &repository, &kept.bytes));
        }
        self.http.copy(source, response, request, sink)?;
        Ok(FileInfo::default())
    }
}

/// The parts of the `github` source `source` that the requests need.
fn repository_of(source: &Source) -> Result<Repository<'_>, FetchError> {
    match source.location() {
        Location::Github {
            owner,
            repository,
            path,
            git_ref,
        } => {
            Ok(Repository {
                owner,
                name: repository,
                path,
                git_ref,
            })
        },
        Location::Http { .. } | Location::Git { .. } | Location::S3 { .. } => {
            Err(FetchError::new(
                source,
                FetchProblem::Usage("the GitHub fetcher serves `github` URLs only".to_owned()),
            ))
        },
    }
}

/// The names that `git_ref` is asked for, in order: a full commit ID and a full
/// `refs/...` name as written, and a short name as a tag, then as a branch.
fn names(git_ref: &str) -> Vec<String> {
    if is_full_commit_id(git_ref) || git_ref.starts_with("refs/") {
        vec![git_ref.to_owned()]
    } else {
        vec![
            format!("refs/tags/{git_ref}"),
            format!("refs/heads/{git_ref}"),
        ]
    }
}

/// The `If-None-Match` of a check against `previous`: its `ETag`, when the server
/// sent one, and its commit as an entity tag, which the commits endpoint matches
/// with the media type [`SHA_MEDIA_TYPE`]; `None` when it has neither.
fn if_none_match(previous: &Validator) -> Option<String> {
    let mut tags: Vec<String> = Vec::new();
    if let Some(etag) = previous.get(ValidatorKind::ETag) {
        tags.push(etag.to_owned());
    }
    if let Some(commit) = previous.get(ValidatorKind::Commit) {
        let tag = format!("\"{commit}\"");
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    (!tags.is_empty()).then(|| tags.join(", "))
}

/// The [`FetchProblem::RateLimited`] of a 403 or 429 answer with `headers` that
/// hit a rate limit: no requests remain, or the answer says when to retry. It
/// holds the reset time when the answer gives one; `None` for any other answer.
fn rate_limit(headers: &HeaderMap) -> Option<FetchProblem> {
    let resets_at = if header_text(headers, "x-ratelimit-remaining").as_deref() == Some("0") {
        header_text(headers, "x-ratelimit-reset")
            .and_then(|reset| reset.parse().ok())
            .or_else(|| retry_after(headers))
    } else if header_text(headers, "retry-after").is_some() {
        retry_after(headers)
    } else {
        return None;
    };
    Some(FetchProblem::RateLimited { resets_at })
}

/// Whether the answer is JSON, which the contents endpoint sends for anything but
/// a file's raw content, such as a directory's listing.
fn is_json(headers: &HeaderMap) -> bool {
    header_text(headers, "content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    })
}

/// The error of a JSON answer of the contents endpoint that starts with `start`:
/// a directory, whose listing is a JSON array, points at the `git+https` form, and
/// anything else is not a file.
fn not_a_file(
    source: &Source,
    repository: &Repository<'_>,
    start: &[u8],
) -> FetchError {
    let error = FetchError::new(source, FetchProblem::NotAFile(repository.path.to_owned()));
    let listing = start
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|&byte| byte == b'[');
    if listing {
        error.with_hint(format!(
            "it is a directory, and a `github` URL names one file: fetch a tree with \
             `git+https://github.com/{}/{}.git//{}/?ref={}`",
            repository.owner,
            repository.name,
            encode_path(repository.path),
            encode_path(repository.git_ref)
        ))
    } else {
        error.with_hint("the GitHub API gives no raw content for it")
    }
}

/// The error of a path that is not in the repository at `commit`.
fn path_not_found(
    source: &Source,
    path: &str,
    commit: &str,
) -> FetchError {
    FetchError::new(source, FetchProblem::PathNotInTree(path.to_owned()))
        .with_hint(format!("it is not at the commit `{commit}`"))
}

/// Encode `text` for a URL path: each `/`-separated segment, with every byte but an
/// ASCII letter or digit, `-`, `.`, `_` and `~` as a `%XX` escape.
fn encode_path(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte.checked_shr(4).unwrap_or(0)));
            encoded.push(hex_digit(byte & 0x0F));
        }
    }
    encoded
}

/// The upper-case hexadecimal digit of `nibble`, which is below 16.
fn hex_digit(nibble: u8) -> char {
    b"0123456789ABCDEF"
        .get(usize::from(nibble))
        .map_or('0', |&digit| char::from(digit))
}

/// A sink that keeps the first [`KEPT`] bytes it is given and notes whether there
/// were more.
#[derive(Default)]
struct Kept {
    /// The bytes kept.
    bytes: Vec<u8>,
    /// Whether more bytes than [`KEPT`] were given.
    overflow: bool,
}

impl io::Write for Kept {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        let room = KEPT.saturating_sub(self.bytes.len());
        let taken = bytes.get(..room.min(bytes.len())).unwrap_or_default();
        self.bytes.extend_from_slice(taken);
        if taken.len() < bytes.len() {
            self.overflow = true;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Unit tests for the parts of the GitHub fetcher that need no server.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::collections::BTreeMap;

    use kizz_fetch::{Validator, ValidatorKind};

    use super::{Api, encode_path, if_none_match, names, without_userinfo};

    /// A short name is a tag first and a branch second; a full name and a full
    /// commit ID are asked for as written.
    #[test]
    fn short_names_are_tags_then_branches() {
        assert_eq!(names("v1"), ["refs/tags/v1", "refs/heads/v1"]);
        assert_eq!(names("feature/x"), [
            "refs/tags/feature/x",
            "refs/heads/feature/x"
        ]);
        assert_eq!(names("refs/heads/v1"), ["refs/heads/v1"]);
        let commit = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(names(commit), [commit]);
    }

    /// `If-None-Match` names the previous `ETag` and the previous commit, once.
    #[test]
    fn checks_name_the_previous_commit() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let only = Validator::new([(ValidatorKind::Commit, commit.to_owned())]);
        assert_eq!(
            if_none_match(&only).as_deref(),
            Some(format!("\"{commit}\"").as_str())
        );
        let both = Validator::new([
            (ValidatorKind::Commit, commit.to_owned()),
            (ValidatorKind::ETag, "W/\"abc\"".to_owned()),
        ]);
        assert_eq!(
            if_none_match(&both).as_deref(),
            Some(format!("W/\"abc\", \"{commit}\"").as_str())
        );
        let same = Validator::new([
            (ValidatorKind::Commit, commit.to_owned()),
            (ValidatorKind::ETag, format!("\"{commit}\"")),
        ]);
        assert_eq!(
            if_none_match(&same).as_deref(),
            Some(format!("\"{commit}\"").as_str())
        );
        assert_eq!(if_none_match(&Validator::none()), None);
    }

    /// Paths keep their `/` and escape everything that is not unreserved.
    #[test]
    fn paths_are_escaped() {
        assert_eq!(encode_path("docs/a b/c%d?.md"), "docs/a%20b/c%25d%3F.md");
        assert_eq!(encode_path("refs/heads/x#y"), "refs/heads/x%23y");
        assert_eq!(encode_path("é"), "%C3%A9");
    }

    /// The API is `https://api.github.com` unless `KIZZ_GITHUB_API` names another
    /// URL; a trailing `/` is dropped, a URL with a query is refused, and only an
    /// `https` URL is secure.
    #[test]
    fn the_api_comes_from_the_environment() {
        let base = |pairs: &[(&str, &str)]| {
            let environment: BTreeMap<String, String> = pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect();
            match Api::new(&environment) {
                Api::Valid { base, secure, .. } => Some((base, secure)),
                Api::Invalid => None,
            }
        };
        assert_eq!(base(&[]), Some(("https://api.github.com".to_owned(), true)));
        assert_eq!(
            base(&[("KIZZ_GITHUB_API", "")]),
            Some(("https://api.github.com".to_owned(), true))
        );
        assert_eq!(
            base(&[("KIZZ_GITHUB_API", "https://ghe.example.com/api/v3/")]),
            Some(("https://ghe.example.com/api/v3".to_owned(), true))
        );
        assert_eq!(
            base(&[("KIZZ_GITHUB_API", "HTTPS://ghe.example.com/api/v3")]),
            Some(("HTTPS://ghe.example.com/api/v3".to_owned(), true))
        );
        assert_eq!(
            base(&[("KIZZ_GITHUB_API", "http://ghe.example.com/api/v3")]),
            Some(("http://ghe.example.com/api/v3".to_owned(), false))
        );
        assert_eq!(base(&[("KIZZ_GITHUB_API", "https://h/api?x=1")]), None);
        assert_eq!(base(&[("KIZZ_GITHUB_API", "ftp://h/api")]), None);
        assert_eq!(
            without_userinfo("https://user:secret@ghe.example.com/api/v3"),
            "https://ghe.example.com/api/v3"
        );
    }
}
