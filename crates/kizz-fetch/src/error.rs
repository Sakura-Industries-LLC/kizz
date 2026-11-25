// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The errors of a fetcher, and their classes.
//!
//! The class of an error decides what the caller's failure policy may do with
//! it:
//!
//! * "no answer": upstream gave no answer, so a stored copy may be used when the policy
//!   allows it. Connection, DNS, TLS and timeout errors, HTTP 5xx, 429, a rate-limit
//!   refusal and git transport failures.
//! * "definite": upstream answered, and the answer fails the task whatever the policy.
//!   Not found, gone, access denied (other than a rate limit), a ref that does not exist,
//!   a path that is not in the tree, a file where a tree was asked for and the reverse,
//!   an entry that is not a file, and any other refusal.
//! * "cancelled": the build was cancelled while the operation ran.
//! * "usage": the request cannot be made as asked, such as `headers` on a scheme that
//!   takes none.
//! * "local": this machine failed, such as a sink that refused a write.
//!
//! The text of an error names the source by its display form, which holds no
//! credential, and never holds a header value.

use std::fmt;

use crate::{Scheme, Source};

/// The class of a [`FetchProblem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// Upstream gave no answer: a stored copy may be used if the policy allows.
    NoAnswer,
    /// Upstream answered, and the answer fails the task whatever the policy.
    Definite,
    /// The build was cancelled.
    Cancelled,
    /// The request cannot be made as asked.
    Usage,
    /// This machine failed.
    Local,
}

impl fmt::Display for ErrorClass {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::NoAnswer => "no answer",
            Self::Definite => "definite",
            Self::Cancelled => "cancelled",
            Self::Usage => "usage",
            Self::Local => "local",
        })
    }
}

/// What went wrong in a fetcher operation.
///
/// The texts that a fetcher puts in a variant describe a failure, such as a
/// connection error; they must never hold a credential or a header value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchProblem {
    /// No connection could be made, or it broke.
    #[error("could not connect: {0}")]
    Connection(String),
    /// The host name did not resolve.
    #[error("could not resolve the host name: {0}")]
    Dns(String),
    /// The TLS handshake or certificate check failed.
    #[error("TLS failed: {0}")]
    Tls(String),
    /// Upstream did not answer in time, or the server answered HTTP 408.
    #[error("timed out: {0}")]
    Timeout(String),
    /// The server failed with an HTTP 5xx status.
    #[error("the server failed with HTTP status {0}")]
    ServerError(u16),
    /// The server answered HTTP 429, too many requests.
    #[error("the server answered HTTP status 429, too many requests{}", resets(*.resets_at))]
    TooManyRequests {
        /// When the server may be asked again, in seconds since the Unix epoch,
        /// if it said.
        resets_at: Option<u64>,
    },
    /// The server refused because a rate limit was reached, such as GitHub's 403
    /// with no requests remaining.
    #[error("the rate limit was reached{}", resets(*.resets_at))]
    RateLimited {
        /// When the limit resets, in seconds since the Unix epoch, if the server
        /// said.
        resets_at: Option<u64>,
    },
    /// A git transport failed: git could not reach the remote.
    #[error("git could not reach the repository: {0}")]
    GitTransport(String),
    /// Upstream has no such file, object or repository (HTTP 404).
    #[error("not found")]
    NotFound,
    /// Upstream says the file is gone for good (HTTP 410).
    #[error("gone: upstream removed it")]
    Gone,
    /// Upstream denied access (HTTP 401 or 403), other than by a rate limit.
    #[error("access denied")]
    AccessDenied,
    /// The `ref` names no branch, tag or commit of the repository.
    #[error("the ref `{0}` does not exist in the repository")]
    RefNotFound(String),
    /// The path is not in the repository's tree at the resolved commit.
    #[error("the path `{0}` is not in the repository")]
    PathNotInTree(String),
    /// The URL asks for a file, and upstream has a tree there.
    #[error(
        "upstream has a tree here, not a file: add a trailing `/` to the URL to fetch the tree"
    )]
    TreeNotFile,
    /// The URL asks for a tree, and upstream has a file there.
    #[error(
        "upstream has a file here, not a tree: remove the trailing `/` from the URL to fetch the \
         file"
    )]
    FileNotTree,
    /// The entry of a tree whose content was asked for is not a file, such as a
    /// symbolic link or a submodule.
    #[error("the entry `{0}` is not a file")]
    NotAFile(String),
    /// The server answered an HTTP status that is neither success nor one of the
    /// statuses above, such as 400 or an unfollowed redirect.
    #[error("the server answered HTTP status {0}")]
    Refused(u16),
    /// The build was cancelled while the operation ran.
    #[error("cancelled")]
    Cancelled,
    /// The request gave `headers` for a scheme that takes none.
    #[error("`headers` are accepted on `https` and `http` URLs only, not on `{0}`")]
    HeadersNotAccepted(Scheme),
    /// The request cannot be made as asked, for another reason, which the text
    /// says.
    #[error("{0}")]
    Usage(String),
    /// The sink refused the content.
    #[error("could not write the content: {0}")]
    Sink(String),
    /// Something on this machine failed, such as a helper program that could not
    /// start.
    #[error("{0}")]
    Local(String),
}

impl FetchProblem {
    /// The class of the problem.
    #[must_use]
    pub const fn class(&self) -> ErrorClass {
        match self {
            Self::Connection(_)
            | Self::Dns(_)
            | Self::Tls(_)
            | Self::Timeout(_)
            | Self::ServerError(_)
            | Self::TooManyRequests { .. }
            | Self::RateLimited { .. }
            | Self::GitTransport(_) => ErrorClass::NoAnswer,
            Self::NotFound
            | Self::Gone
            | Self::AccessDenied
            | Self::RefNotFound(_)
            | Self::PathNotInTree(_)
            | Self::TreeNotFile
            | Self::FileNotTree
            | Self::NotAFile(_)
            | Self::Refused(_) => ErrorClass::Definite,
            Self::Cancelled => ErrorClass::Cancelled,
            Self::HeadersNotAccepted(_) | Self::Usage(_) => ErrorClass::Usage,
            Self::Sink(_) | Self::Local(_) => ErrorClass::Local,
        }
    }

    /// The problem that an HTTP answer of `status` is, or `None` for a success
    /// (2xx) and for 304, "not modified".
    ///
    /// 408 is a timeout, 429 is "too many requests" with no reset time, 5xx is a
    /// server error, 404 is "not found", 410 is "gone", 401 and 403 are "access
    /// denied", and every other status is a refusal. A fetcher that recognizes a
    /// rate-limit refusal behind a 403, or a reset time, makes
    /// [`FetchProblem::RateLimited`] or [`FetchProblem::TooManyRequests`] itself.
    #[must_use]
    pub fn from_http_status(status: u16) -> Option<Self> {
        match status {
            200..=299 | 304 => None,
            404 => Some(Self::NotFound),
            410 => Some(Self::Gone),
            401 | 403 => Some(Self::AccessDenied),
            408 => {
                Some(Self::Timeout(format!(
                    "the server answered HTTP status {status}"
                )))
            },
            429 => Some(Self::TooManyRequests { resets_at: None }),
            500..=599 => Some(Self::ServerError(status)),
            _ => Some(Self::Refused(status)),
        }
    }
}

/// The text that says when a limit resets, for the messages of
/// [`FetchProblem::TooManyRequests`] and [`FetchProblem::RateLimited`].
fn resets(resets_at: Option<u64>) -> String {
    resets_at.map_or_else(String::new, |seconds| {
        format!("; it resets at {}", format_utc(seconds))
    })
}

/// A fetcher operation that failed: the source, by its display form, and the
/// problem, with an optional hint for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchError {
    /// The source's display form, which holds no credential.
    url: String,
    /// What went wrong.
    problem: FetchProblem,
    /// What the user can do about it, such as "set `GITHUB_TOKEN`".
    hint: Option<String>,
}

impl FetchError {
    /// The error `problem` of an operation on `source`.
    #[must_use]
    pub fn new(
        source: &Source,
        problem: FetchProblem,
    ) -> Self {
        Self {
            url: source.display().to_owned(),
            problem,
            hint: None,
        }
    }

    /// The error with `hint`, what the user can do about it, added to its text.
    /// The hint must hold no credential and no header value.
    #[must_use]
    pub fn with_hint(
        mut self,
        hint: impl Into<String>,
    ) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// The source's display form.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// What went wrong.
    #[must_use]
    pub const fn problem(&self) -> &FetchProblem {
        &self.problem
    }

    /// The hint, if the error has one.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// The class of the error.
    #[must_use]
    pub const fn class(&self) -> ErrorClass {
        self.problem.class()
    }
}

impl fmt::Display for FetchError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "`{}`: {}", self.url, self.problem)?;
        if let Some(hint) = &self.hint {
            write!(f, "; {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.problem)
    }
}

/// Formats `seconds` since the Unix epoch as a UTC time, such as
/// `2026-11-25T12:00:00Z`, or as the number of seconds after the epoch when the
/// conversion cannot be made, which no `u64` causes.
fn format_utc(seconds: u64) -> String {
    civil_utc(seconds).unwrap_or_else(|| format!("{seconds} seconds after the Unix epoch"))
}

/// The UTC time `seconds` after the Unix epoch, converted to a civil date with
/// checked arithmetic; `None` when a step overflows.
fn civil_utc(seconds: u64) -> Option<String> {
    let days = seconds.checked_div(86_400)?;
    let second_of_day = seconds.checked_rem(86_400)?;
    // The conversion from days since the epoch to a civil date, for days on or after
    // 1970-01-01.
    let shifted = days.checked_add(719_468)?;
    let era = shifted.checked_div(146_097)?;
    let day_of_era = shifted.checked_rem(146_097)?;
    let year_of_era = day_of_era
        .checked_sub(day_of_era.checked_div(1_460)?)?
        .checked_add(day_of_era.checked_div(36_524)?)?
        .checked_sub(day_of_era.checked_div(146_096)?)?
        .checked_div(365)?;
    let day_of_year = day_of_era.checked_sub(
        year_of_era
            .checked_mul(365)?
            .checked_add(year_of_era.checked_div(4)?)?
            .checked_sub(year_of_era.checked_div(100)?)?,
    )?;
    let shifted_month = day_of_year
        .checked_mul(5)?
        .checked_add(2)?
        .checked_div(153)?;
    let day = day_of_year
        .checked_sub(
            shifted_month
                .checked_mul(153)?
                .checked_add(2)?
                .checked_div(5)?,
        )?
        .checked_add(1)?;
    let month = if shifted_month < 10 {
        shifted_month.checked_add(3)?
    } else {
        shifted_month.checked_sub(9)?
    };
    let year = year_of_era
        .checked_add(era.checked_mul(400)?)?
        .checked_add(u64::from(month <= 2))?;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day.checked_div(3_600)?,
        second_of_day.checked_rem(3_600)?.checked_div(60)?,
        second_of_day.checked_rem(60)?
    ))
}

/// Unit tests for the error classes.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{ErrorClass, FetchError, FetchProblem, format_utc};
    use crate::{Scheme, Source};

    /// Every problem is in the class that the design gives it.
    #[test]
    fn every_problem_has_its_class() {
        let table = [
            (
                FetchProblem::Connection("refused".to_owned()),
                ErrorClass::NoAnswer,
            ),
            (
                FetchProblem::Dns("no such host".to_owned()),
                ErrorClass::NoAnswer,
            ),
            (
                FetchProblem::Tls("bad certificate".to_owned()),
                ErrorClass::NoAnswer,
            ),
            (
                FetchProblem::Timeout("60 seconds".to_owned()),
                ErrorClass::NoAnswer,
            ),
            (FetchProblem::ServerError(503), ErrorClass::NoAnswer),
            (
                FetchProblem::TooManyRequests { resets_at: None },
                ErrorClass::NoAnswer,
            ),
            (
                FetchProblem::RateLimited { resets_at: Some(0) },
                ErrorClass::NoAnswer,
            ),
            (
                FetchProblem::GitTransport("hung up".to_owned()),
                ErrorClass::NoAnswer,
            ),
            (FetchProblem::NotFound, ErrorClass::Definite),
            (FetchProblem::Gone, ErrorClass::Definite),
            (FetchProblem::AccessDenied, ErrorClass::Definite),
            (
                FetchProblem::RefNotFound("v9".to_owned()),
                ErrorClass::Definite,
            ),
            (
                FetchProblem::PathNotInTree("a/b".to_owned()),
                ErrorClass::Definite,
            ),
            (FetchProblem::TreeNotFile, ErrorClass::Definite),
            (FetchProblem::FileNotTree, ErrorClass::Definite),
            (
                FetchProblem::NotAFile("link".to_owned()),
                ErrorClass::Definite,
            ),
            (FetchProblem::Refused(400), ErrorClass::Definite),
            (FetchProblem::Cancelled, ErrorClass::Cancelled),
            (
                FetchProblem::HeadersNotAccepted(Scheme::S3),
                ErrorClass::Usage,
            ),
            (
                FetchProblem::Usage("no trees".to_owned()),
                ErrorClass::Usage,
            ),
            (
                FetchProblem::Sink("disk full".to_owned()),
                ErrorClass::Local,
            ),
            (FetchProblem::Local("no git".to_owned()), ErrorClass::Local),
        ];
        for (problem, class) in table {
            assert_eq!(problem.class(), class, "{problem:?}");
        }
    }

    /// HTTP statuses map to their problems and classes: 429 and 5xx are "no
    /// answer", 404, 410, 401 and 403 are "definite", and success and 304 are no
    /// problem.
    #[test]
    fn http_statuses_are_classified() {
        let table = [
            (200, None),
            (206, None),
            (304, None),
            (404, Some((FetchProblem::NotFound, ErrorClass::Definite))),
            (410, Some((FetchProblem::Gone, ErrorClass::Definite))),
            (
                401,
                Some((FetchProblem::AccessDenied, ErrorClass::Definite)),
            ),
            (
                403,
                Some((FetchProblem::AccessDenied, ErrorClass::Definite)),
            ),
            (
                400,
                Some((FetchProblem::Refused(400), ErrorClass::Definite)),
            ),
            (
                301,
                Some((FetchProblem::Refused(301), ErrorClass::Definite)),
            ),
            (
                429,
                Some((
                    FetchProblem::TooManyRequests { resets_at: None },
                    ErrorClass::NoAnswer,
                )),
            ),
            (
                500,
                Some((FetchProblem::ServerError(500), ErrorClass::NoAnswer)),
            ),
            (
                502,
                Some((FetchProblem::ServerError(502), ErrorClass::NoAnswer)),
            ),
            (
                503,
                Some((FetchProblem::ServerError(503), ErrorClass::NoAnswer)),
            ),
            (
                504,
                Some((FetchProblem::ServerError(504), ErrorClass::NoAnswer)),
            ),
        ];
        for (status, expected) in table {
            let problem = FetchProblem::from_http_status(status);
            assert_eq!(
                problem
                    .as_ref()
                    .map(|problem| (problem.clone(), problem.class())),
                expected,
                "HTTP {status}"
            );
        }
        assert_eq!(
            FetchProblem::from_http_status(408).map(|problem| problem.class()),
            Some(ErrorClass::NoAnswer)
        );
    }

    /// The text of an error names the source by its display form, so a user name
    /// and a password in the URL never appear, and it ends with the hint.
    #[test]
    fn error_text_holds_no_credential() {
        let source = Source::parse("https://token:secret@example.com/f.txt").unwrap();
        let error = FetchError::new(&source, FetchProblem::NotFound).with_hint("check the URL");
        let text = error.to_string();
        assert_eq!(
            text,
            "`https://example.com/f.txt`: not found; check the URL"
        );
        assert!(!text.contains("secret") && !text.contains("token"));
        assert_eq!(error.class(), ErrorClass::Definite);
        assert_eq!(error.url(), "https://example.com/f.txt");
        assert_eq!(error.hint(), Some("check the URL"));
    }

    /// A rate-limit refusal says when the limit resets, as a UTC time.
    #[test]
    fn a_rate_limit_says_when_it_resets() {
        let source = Source::parse("github://o/r//f?ref=main").unwrap();
        let error = FetchError::new(&source, FetchProblem::RateLimited {
            resets_at: Some(1_764_072_000),
        });
        assert_eq!(
            error.to_string(),
            "`github://o/r//f?ref=main`: the rate limit was reached; it resets at \
             2025-11-25T12:00:00Z"
        );
        assert_eq!(
            FetchProblem::RateLimited { resets_at: None }.to_string(),
            "the rate limit was reached"
        );
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    /// The file-or-tree errors say to add or remove the trailing `/`.
    #[test]
    fn kind_mismatches_say_what_to_change() {
        assert!(
            FetchProblem::TreeNotFile
                .to_string()
                .contains("add a trailing `/`")
        );
        assert!(
            FetchProblem::FileNotTree
                .to_string()
                .contains("remove the trailing `/`")
        );
    }
}
