// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Source URLs: their grammar, canonical URL and display form.
//!
//! A source is named by a URL in one of these forms:
//!
//! | Form | Meaning |
//! | --- | --- |
//! | `https://host/path/file`, `http://host/path/file` | One file, whatever the path ends with. |
//! | `github://owner/repo//path/in/repo?ref=<ref>` | One file, through the GitHub REST API. |
//! | `git+https://host/any/depth/repo.git//path/in/repo?ref=<ref>` | Git over https. |
//! | `git://...` | An alias of `git+https://...`. |
//! | `git+ssh://git@host/org/repo.git//path?ref=<ref>` | Git over ssh. |
//! | `git+file:///abs/path/repo.git//path?ref=<ref>` | Git from a local repository. |
//! | `s3://bucket/key` | One object. |
//! | `s3://bucket/prefix/` | Every object under the prefix: a tree. |
//!
//! `//` separates a repository from the path inside it. On `github` and `git+`
//! URLs, `ref` is required and is the only query parameter. An `s3` URL takes no
//! query. Trees exist on `git+` and `s3` URLs only: there, a path that ends in
//! `/` is a tree and any other path is one file. A `github` URL is always one
//! file, and a path that ends in `/` on it is an error that points at the
//! `git+https` form. An `https` or `http` URL is always exactly one file, whatever
//! its path ends with: `https://host/download/latest/` names one resource, and its
//! trailing `/` is part of the path, kept in the URL that is sent, in the
//! canonical URL and in the display form. The path inside a repository and an S3
//! key are percent-decoded; an `https` path is kept as written, because it is
//! sent verbatim.
//!
//! The canonical URL, the source's identity in the cache, is the URL without its
//! fragment, with the scheme and the host lower-cased and `git://` rewritten to
//! `git+https://`; the path, the query and the `ref` keep their case. Credentials
//! are never part of it: a `git+ssh` URL keeps its user name, which is part of the
//! address, and never a password; every other scheme keeps no userinfo at all,
//! because a user name can be a token too. The display form is the URL as
//! written, without its fragment, with the same userinfo removed. The source
//! still holds the URL as written, userinfo included, for the fetcher to connect
//! with.

use std::fmt;

use crate::{
    entry::validate_entry_path,
    fragment::split_fragment,
    percent::{decode, encode_segment},
};

/// The scheme of a source URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scheme {
    /// `https`: one file.
    Https,
    /// `http`: one file.
    Http,
    /// `github`: one file, through the GitHub REST API.
    Github,
    /// `git+https`, and its alias `git`: git over https.
    GitHttps,
    /// `git+ssh`: git over ssh.
    GitSsh,
    /// `git+file`: git from a local repository.
    GitFile,
    /// `s3`: one object, or every object under a prefix.
    S3,
}

impl Scheme {
    /// Every scheme, in the order of the URL table.
    pub const ALL: [Self; 7] = [
        Self::Https,
        Self::Http,
        Self::Github,
        Self::GitHttps,
        Self::GitSsh,
        Self::GitFile,
        Self::S3,
    ];

    /// The scheme's canonical name, as the canonical URL spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Http => "http",
            Self::Github => "github",
            Self::GitHttps => "git+https",
            Self::GitSsh => "git+ssh",
            Self::GitFile => "git+file",
            Self::S3 => "s3",
        }
    }

    /// The scheme that the lower-case `name` spells, the alias `git` included.
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "git" => Some(Self::GitHttps),
            _ => Self::ALL.into_iter().find(|scheme| scheme.name() == name),
        }
    }

    /// Whether the scheme is one of the `git+` transports.
    const fn is_git(self) -> bool {
        matches!(self, Self::GitHttps | Self::GitSsh | Self::GitFile)
    }

    /// The scheme of the URL that git connects with, for a `git+` transport.
    const fn transport(self) -> &'static str {
        match self {
            Self::GitSsh => "ssh",
            Self::GitFile => "file",
            Self::Https | Self::Http | Self::Github | Self::GitHttps | Self::S3 => "https",
        }
    }
}

impl fmt::Display for Scheme {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Whether a source is one file or a tree of files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    /// One file.
    File,
    /// A tree of files: a path that ends in `/`, on `git+` and `s3` URLs.
    Tree,
}

/// Where a source is, by scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// An `https` or `http` file.
    Http {
        /// The host, lower-cased, with its port if the URL gives one.
        host: String,
        /// The path as written, which is sent verbatim; it is empty or starts
        /// with `/`.
        path: String,
        /// The query as written, without its `?`, if the URL has one.
        query: Option<String>,
    },
    /// A file in a GitHub repository.
    Github {
        /// The owner, lower-cased.
        owner: String,
        /// The repository's name.
        repository: String,
        /// The percent-decoded path in the repository.
        path: String,
        /// The `ref`, percent-decoded.
        git_ref: String,
    },
    /// A file or a tree in a git repository.
    Git {
        /// The repository's canonical URL, such as `git+https://host/org/repo.git`:
        /// with the user name for `git+ssh`, and no other userinfo.
        repository: String,
        /// The percent-decoded path in the repository: empty for the whole
        /// repository, and ending in `/` for any other tree.
        path: String,
        /// The `ref`, percent-decoded.
        git_ref: String,
    },
    /// An S3 object, or every object under a prefix.
    S3 {
        /// The bucket, lower-cased.
        bucket: String,
        /// The percent-decoded key, or for a tree the prefix, which ends in `/`
        /// or is empty for the whole bucket.
        key: String,
    },
}

/// What is wrong with a source URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceProblem {
    /// The text has no `scheme://`.
    #[error("it is not a URL: expected `scheme://...`")]
    NotUrl,
    /// The scheme is not one that kizz knows.
    #[error(
        "the scheme `{0}` is not supported; the schemes are `https`, `http`, `github`, \
         `git+https`, `git`, `git+ssh`, `git+file` and `s3`"
    )]
    UnknownScheme(String),
    /// The URL has no host.
    #[error("the URL has an empty host")]
    EmptyHost,
    /// A host, owner or bucket with characters that it cannot hold, which is
    /// what a user name or password with an unencoded `/`, `?` or `#` leaves.
    #[error(
        "the URL's host is not valid: expected {0}; a `/`, `?`, `#` or `@` in a user name or a \
         password must be percent-encoded"
    )]
    InvalidHost(&'static str),
    /// A `git+file` URL with a host.
    #[error(
        "a `git+file` URL names a local path and takes no host: write \
         `git+file:///abs/path/repo.git//path?ref=<ref>`"
    )]
    FileHost,
    /// A `github` URL with no owner.
    #[error("the URL has an empty owner: write `github://owner/repo//path/in/repo?ref=<ref>`")]
    EmptyOwner,
    /// A `github` or `git+` URL with no repository before `//`.
    #[error("the URL has an empty repository before `//`")]
    EmptyRepository,
    /// A `github` repository that is not one name.
    #[error(
        "a `github` URL names `owner/repo` and then `//`: write \
         `github://owner/repo//path/in/repo?ref=<ref>`"
    )]
    GithubRepository,
    /// A `github` or `git+` URL without `//` after the repository.
    #[error(
        "the URL has no `//` after the repository: `//` separates the repository from the path \
         in it, as in `git+https://host/org/repo.git//path/in/repo?ref=<ref>`, or `//?ref=<ref>` \
         for the whole repository"
    )]
    MissingSeparator,
    /// An S3 URL with no bucket.
    #[error("the URL has an empty bucket: write `s3://bucket/key`")]
    EmptyBucket,
    /// An S3 URL that names a bucket only.
    #[error(
        "the URL names a bucket and no object: write `s3://bucket/key` for one object, or \
         `s3://bucket/` for every object in the bucket"
    )]
    MissingKey,
    /// A `?` in an S3 URL.
    #[error("an `s3` URL takes no query: percent-encode a `?` that is part of the key as `%3F`")]
    S3Query,
    /// A `github` or `git+` URL without `ref`.
    #[error(
        "the URL has no `?ref=`: a `github` or `git+` URL must name a branch, a tag or a commit \
         with `?ref=`, because there is no implicit default branch"
    )]
    MissingRef,
    /// A `ref` given twice.
    #[error("the URL gives `ref` more than once")]
    RepeatedRef,
    /// An empty `ref`.
    #[error("the URL has an empty `ref`: name a branch, a tag or a commit")]
    EmptyRef,
    /// A query parameter other than `ref`.
    #[error(
        "the URL has the query parameter `{0}`: `ref` is the only query parameter of a \
         `github` or `git+` URL"
    )]
    UnknownParameter(String),
    /// A tree URL on `github`.
    #[error(
        "a `github` URL names one file, and a path that ends in `/` is a tree: fetch a tree \
         with `{0}`"
    )]
    GithubTree(String),
    /// A malformed `%` escape, or escapes that do not decode to UTF-8.
    #[error("the URL has a `%` that is not followed by two hexadecimal digits of UTF-8 text")]
    Escape,
    /// A path in a repository that the entry path rules reject.
    #[error("the path in the repository is not valid: {0}")]
    RepositoryPath(String),
    /// The URL's path has no last segment that can name a file.
    #[error(
        "the URL's path has no last segment that can name a file: give `to` a file name \
         instead of a directory that ends in `/`"
    )]
    NoFileName,
    /// A module path that is an absolute local path.
    #[error(
        "the module `{0}` is an absolute local path, which a remote module cannot load: load a \
         relative path or a full URL"
    )]
    AbsoluteModule(String),
    /// A module path that is not one file.
    #[error("the module `{0}` is not a file path: a module is one file")]
    ModuleNotFile(String),
    /// A module path with an empty segment.
    #[error("the module path `{0}` has an empty segment")]
    ModuleEmptySegment(String),
    /// A module path that leaves the repository's root.
    #[error("the module `{0}` leaves the root of the repository")]
    LeavesRepository(String),
    /// A module path that leaves the root of a URL's path.
    #[error("the module `{0}` leaves the root of the URL's path")]
    LeavesRoot(String),
}

/// A source URL that kizz cannot use, with what is wrong.
///
/// The URL is the display form: it never holds a password, and for schemes
/// other than `git+ssh` it holds no userinfo. When the scheme or the host is
/// not valid, it is only the scheme and `://`, and when the text is not a URL
/// and holds an `@` it is empty, so that no part of a malformed credential is
/// shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError {
    /// The URL, without its fragment and with its credentials removed; empty
    /// when none of it can be shown.
    pub url: String,
    /// What is wrong with it.
    pub problem: SourceProblem,
}

impl fmt::Display for SourceError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        if self.url.is_empty() {
            write!(
                f,
                "a source URL, not shown because it may hold a credential: {}",
                self.problem
            )
        } else {
            write!(f, "`{}`: {}", self.url, self.problem)
        }
    }
}

impl std::error::Error for SourceError {}

/// A parsed source URL.
///
/// Its `Debug` and `Display` forms show the display form, so they never print a
/// credential.
#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    /// The URL as written, userinfo included, without its fragment.
    written: String,
    /// The fragment after `#`, if the URL has one.
    fragment: Option<String>,
    /// The scheme.
    scheme: Scheme,
    /// File or tree.
    kind: SourceKind,
    /// The parts of the URL that the scheme needs.
    location: Location,
    /// The canonical URL.
    canonical: String,
    /// The display form.
    display: String,
    /// For `git+` URLs, the URL that git connects with, userinfo included.
    remote: Option<String>,
    /// The written text before the path that relative module paths replace: up
    /// to the repository's `//` for `github` and `git+` URLs, up to the path for
    /// the others.
    base: String,
    /// The written query with its `?`, which a `github` or `git+` module path
    /// keeps; empty for the others.
    suffix: String,
}

/// The parts of a URL that every scheme shares.
struct Parts<'url> {
    /// The scheme as written.
    scheme_text: &'url str,
    /// The userinfo as written, if the authority has an `@`.
    userinfo: Option<&'url str>,
    /// The host as written.
    host: &'url str,
    /// The path as written: empty or starting with `/`.
    path: &'url str,
    /// The query as written, without its `?`.
    query: Option<&'url str>,
}

impl Parts<'_> {
    /// The scheme and authority for the canonical URL: the canonical scheme
    /// name, the user name for `git+ssh`, and the lower-cased host.
    fn canonical_authority(
        &self,
        scheme: Scheme,
    ) -> String {
        let host = self.host.to_ascii_lowercase();
        match (scheme, self.userinfo) {
            (Scheme::GitSsh, Some(userinfo)) => format!("{scheme}://{}@{host}", user(userinfo)),
            _ => format!("{scheme}://{host}"),
        }
    }

    /// The query with its `?`, or nothing.
    fn query_suffix(&self) -> String {
        self.query
            .map_or_else(String::new, |query| format!("?{query}"))
    }

    /// The display form: the URL as written without its fragment, with the user
    /// name for `git+ssh` and no other userinfo.
    fn display(
        &self,
        scheme: Scheme,
    ) -> String {
        let user = match (scheme, self.userinfo) {
            (Scheme::GitSsh, Some(userinfo)) => format!("{}@", user(userinfo)),
            _ => String::new(),
        };
        format!(
            "{}://{user}{}{}{}",
            self.scheme_text,
            self.host,
            self.path,
            self.query_suffix()
        )
    }
}

/// The user name of `userinfo`: the text before its first `:`.
fn user(userinfo: &str) -> &str {
    userinfo.split_once(':').map_or(userinfo, |(user, _)| user)
}

/// Split `written`, a URL without its fragment, into its shared parts.
fn split_parts(written: &str) -> Result<Parts<'_>, SourceProblem> {
    let (scheme_text, rest) = written.split_once("://").ok_or(SourceProblem::NotUrl)?;
    if !is_scheme(scheme_text) {
        return Err(SourceProblem::NotUrl);
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at_checked(end).ok_or(SourceProblem::NotUrl)?;
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((userinfo, host)) => (Some(userinfo), host),
        None => (None, authority),
    };
    let (path, query) = match after.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (after, None),
    };
    Ok(Parts {
        scheme_text,
        userinfo,
        host,
        path,
        query,
    })
}

/// Whether `text` is a scheme as RFC 3986 spells it: a letter, then letters,
/// digits, `+`, `.` and `-`.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// The form that the host of a network URL takes, for
/// [`SourceProblem::InvalidHost`].
const NETWORK_HOST: &str = "a host name, an IPv4 address or an IP literal in `[]`, with an \
                            optional `:` and a decimal port";

/// Check the host of a URL of `scheme`: a host name, an IPv4 address or a
/// bracketed IP literal with an optional port for the network schemes, an
/// owner name for `github`, a bucket name for `s3`, and no host for
/// `git+file`.
fn check_host(
    scheme: Scheme,
    host: &str,
) -> Result<(), SourceProblem> {
    match scheme {
        Scheme::Https | Scheme::Http | Scheme::GitHttps | Scheme::GitSsh => {
            check_network_host(host)
        },
        Scheme::GitFile if host.is_empty() => Ok(()),
        Scheme::GitFile => Err(SourceProblem::FileHost),
        Scheme::Github if host.is_empty() => Err(SourceProblem::EmptyOwner),
        Scheme::Github if host.bytes().all(is_name_byte) => Ok(()),
        Scheme::Github => Err(SourceProblem::InvalidHost("a GitHub owner name")),
        Scheme::S3 if host.is_empty() => Err(SourceProblem::EmptyBucket),
        Scheme::S3 if host.bytes().all(is_name_byte) => Ok(()),
        Scheme::S3 => Err(SourceProblem::InvalidHost("an S3 bucket name")),
    }
}

/// Whether `byte` may be part of a GitHub owner or an S3 bucket name: an ASCII
/// letter or digit, `-`, `_` or `.`.
const fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Whether `byte` is unreserved or a sub-delimiter in RFC 3986.
const fn is_unreserved_or_sub_delimiter(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
        )
}

/// Check the host of a network URL: a registered name (RFC 3986 `reg-name`
/// characters, percent escapes included) or an IPv4 address, or an IP literal
/// in `[]`, then an optional `:` and a decimal port.
fn check_network_host(host: &str) -> Result<(), SourceProblem> {
    let invalid = SourceProblem::InvalidHost(NETWORK_HOST);
    let (name_is_valid, port) = if let Some(literal) = host.strip_prefix('[') {
        let (inside, rest) = literal.split_once(']').ok_or_else(|| invalid.clone())?;
        let port = if rest.is_empty() {
            None
        } else {
            Some(rest.strip_prefix(':').ok_or_else(|| invalid.clone())?)
        };
        (is_ip_literal(inside), port)
    } else {
        let (name, port) = host
            .split_once(':')
            .map_or((host, None), |(name, port)| (name, Some(port)));
        if name.is_empty() {
            return Err(SourceProblem::EmptyHost);
        }
        let is_valid = name
            .bytes()
            .all(|byte| is_unreserved_or_sub_delimiter(byte) || byte == b'%')
            && decode(name).is_some();
        (is_valid, port)
    };
    let port_is_valid =
        port.is_none_or(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()));
    if name_is_valid && port_is_valid {
        Ok(())
    } else {
        Err(invalid)
    }
}

/// Whether `inside`, the text between `[` and `]`, is an IPv6 address or an
/// RFC 3986 `IPvFuture` literal.
fn is_ip_literal(inside: &str) -> bool {
    if let Some(future) = inside.strip_prefix(['v', 'V']) {
        future.split_once('.').is_some_and(|(version, address)| {
            !version.is_empty()
                && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !address.is_empty()
                && address
                    .bytes()
                    .all(|byte| is_unreserved_or_sub_delimiter(byte) || byte == b':')
        })
    } else {
        inside.contains(':')
            && inside
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
    }
}

/// Whether a `load` target names a remote module: it starts with a scheme and
/// `://`, matching `^[a-z][a-z0-9+.-]*://`.
///
/// Any other target is a local path, so a local name such as `lib#1.star` is
/// never parsed for a fragment.
#[must_use]
pub fn is_remote(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '.' | '-'))
}

/// Whether `git_ref` is a full commit ID: 40 or 64 hexadecimal digits.
#[must_use]
pub fn is_full_commit_id(git_ref: &str) -> bool {
    matches!(git_ref.len(), 40 | 64) && git_ref.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The `ref` of a `github` or `git+` query: required, given once, the only
/// parameter, and percent-decoded.
fn parse_ref(query: Option<&str>) -> Result<String, SourceProblem> {
    let query = query
        .filter(|query| !query.is_empty())
        .ok_or(SourceProblem::MissingRef)?;
    let mut git_ref = None;
    for parameter in query.split('&') {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        if name != "ref" {
            return Err(SourceProblem::UnknownParameter(name.to_owned()));
        }
        if git_ref.is_some() {
            return Err(SourceProblem::RepeatedRef);
        }
        git_ref = Some(value);
    }
    let git_ref = decode(git_ref.unwrap_or_default()).ok_or(SourceProblem::Escape)?;
    if git_ref.is_empty() {
        Err(SourceProblem::EmptyRef)
    } else {
        Ok(git_ref)
    }
}

/// The kind of the path `raw` in a repository or bucket, and its decoded form,
/// checked by the entry path rules when `check` is set.
fn repository_path(
    raw: &str,
    check: bool,
) -> Result<(SourceKind, String), SourceProblem> {
    let path = decode(raw).ok_or(SourceProblem::Escape)?;
    let (kind, file_part) = if path.is_empty() {
        (SourceKind::Tree, "")
    } else if let Some(prefix) = path.strip_suffix('/') {
        (SourceKind::Tree, prefix)
    } else {
        (SourceKind::File, path.as_str())
    };
    if check && !file_part.is_empty() {
        validate_entry_path(file_part)
            .map_err(|error| SourceProblem::RepositoryPath(error.to_string()))?;
    }
    Ok((kind, path))
}

/// A source before its written URL and fragment are attached.
struct Parsed {
    /// The scheme.
    scheme: Scheme,
    /// File or tree.
    kind: SourceKind,
    /// The parts that the scheme needs.
    location: Location,
    /// The canonical URL.
    canonical: String,
    /// The URL that git connects with, for `git+` URLs.
    remote: Option<String>,
    /// The written text before the path that module paths replace.
    base: String,
    /// The written query that module paths keep.
    suffix: String,
}

/// Parse an `https` or `http` URL.
fn parse_http(
    scheme: Scheme,
    parts: &Parts<'_>,
) -> Parsed {
    let authority = parts.canonical_authority(scheme);
    Parsed {
        scheme,
        kind: SourceKind::File,
        canonical: format!("{authority}{}{}", parts.path, parts.query_suffix()),
        location: Location::Http {
            host: parts.host.to_ascii_lowercase(),
            path: parts.path.to_owned(),
            query: parts.query.map(str::to_owned),
        },
        remote: None,
        base: written_authority(parts),
        suffix: String::new(),
    }
}

/// The written scheme and authority of `parts`, userinfo included.
fn written_authority(parts: &Parts<'_>) -> String {
    match parts.userinfo {
        Some(userinfo) => format!("{}://{userinfo}@{}", parts.scheme_text, parts.host),
        None => format!("{}://{}", parts.scheme_text, parts.host),
    }
}

/// Split the path of a `github` or `git+` URL at the `//` after the
/// repository, into the repository's path and the raw path in it.
fn split_repository(path: &str) -> Result<(&str, &str), SourceProblem> {
    let (repository, inner) = path
        .split_once("//")
        .ok_or(SourceProblem::MissingSeparator)?;
    if repository.is_empty() || repository == "/" {
        Err(SourceProblem::EmptyRepository)
    } else {
        Ok((repository, inner))
    }
}

/// Parse a `github` URL.
fn parse_github(parts: &Parts<'_>) -> Result<Parsed, SourceProblem> {
    let (repository, raw_path) = split_repository(parts.path)?;
    let name = repository.strip_prefix('/').unwrap_or(repository);
    if name.contains('/') {
        return Err(SourceProblem::GithubRepository);
    }
    let git_ref = parse_ref(parts.query)?;
    let owner = parts.host.to_ascii_lowercase();
    let (kind, path) = repository_path(raw_path, true)?;
    if kind == SourceKind::Tree {
        return Err(SourceProblem::GithubTree(format!(
            "git+https://github.com/{owner}/{name}.git//{raw_path}{}",
            parts.query_suffix()
        )));
    }
    Ok(Parsed {
        scheme: Scheme::Github,
        kind,
        canonical: format!(
            "{}{repository}//{raw_path}{}",
            parts.canonical_authority(Scheme::Github),
            parts.query_suffix()
        ),
        location: Location::Github {
            owner,
            repository: name.to_owned(),
            path,
            git_ref,
        },
        remote: None,
        base: format!("{}{repository}", written_authority(parts)),
        suffix: parts.query_suffix(),
    })
}

/// Parse a `git+https`, `git`, `git+ssh` or `git+file` URL.
fn parse_git(
    scheme: Scheme,
    parts: &Parts<'_>,
) -> Result<Parsed, SourceProblem> {
    let (repository, raw_path) = split_repository(parts.path)?;
    let git_ref = parse_ref(parts.query)?;
    let (kind, path) = repository_path(raw_path, true)?;
    let canonical_repository = format!("{}{repository}", parts.canonical_authority(scheme));
    let remote = match parts.userinfo {
        Some(userinfo) => {
            format!(
                "{}://{userinfo}@{}{repository}",
                scheme.transport(),
                parts.host
            )
        },
        None => format!("{}://{}{repository}", scheme.transport(), parts.host),
    };
    Ok(Parsed {
        scheme,
        kind,
        canonical: format!("{canonical_repository}//{raw_path}{}", parts.query_suffix()),
        location: Location::Git {
            repository: canonical_repository,
            path,
            git_ref,
        },
        remote: Some(remote),
        base: format!("{}{repository}", written_authority(parts)),
        suffix: parts.query_suffix(),
    })
}

/// Parse an `s3` URL.
fn parse_s3(parts: &Parts<'_>) -> Result<Parsed, SourceProblem> {
    if parts.query.is_some() {
        return Err(SourceProblem::S3Query);
    }
    let raw_key = parts
        .path
        .strip_prefix('/')
        .ok_or(SourceProblem::MissingKey)?;
    let (kind, key) = repository_path(raw_key, false)?;
    Ok(Parsed {
        scheme: Scheme::S3,
        kind,
        canonical: format!("{}{}", parts.canonical_authority(Scheme::S3), parts.path),
        location: Location::S3 {
            bucket: parts.host.to_ascii_lowercase(),
            key,
        },
        remote: None,
        base: written_authority(parts),
        suffix: String::new(),
    })
}

impl Source {
    /// Parse a source URL.
    ///
    /// The URL may have a fragment, which is kept apart: it is never part of the
    /// canonical URL. The scheme may be written in any case.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] when the URL does not follow the grammar of its
    /// scheme: an unknown scheme, an empty or malformed host, owner or bucket, an
    /// empty repository, a missing `//` after a repository, a missing, repeated
    /// or empty `ref`, a query parameter other than `ref`, a query on `s3`, a
    /// tree on `github`, a malformed escape, or a path in a repository that the
    /// entry path rules reject. An `https` or `http` URL is never a tree, so a
    /// trailing `/` on it is never an error.
    ///
    /// The host is checked before anything is built from the authority, because
    /// a user name or password that holds an unencoded `/`, `?` or `#` ends the
    /// authority early and leaves part of the credential where the host should
    /// be. An error about a URL whose scheme or host is not valid shows only the
    /// scheme, and an error about text that is not a URL and holds an `@` shows
    /// none of it, so no part of a credential is printed.
    pub fn parse(url: &str) -> Result<Self, SourceError> {
        let (written, fragment) = split_fragment(url);
        let parts = split_parts(written).map_err(|problem| {
            SourceError {
                url: if url.contains('@') {
                    String::new()
                } else {
                    written.to_owned()
                },
                problem,
            }
        })?;
        let scheme_only = |problem: SourceProblem| {
            SourceError {
                url: format!("{}://", parts.scheme_text),
                problem,
            }
        };
        let scheme_name = parts.scheme_text.to_ascii_lowercase();
        let scheme = Scheme::from_name(&scheme_name)
            .ok_or_else(|| scheme_only(SourceProblem::UnknownScheme(scheme_name.clone())))?;
        check_host(scheme, parts.host).map_err(scheme_only)?;
        let display = parts.display(scheme);
        let parsed = match scheme {
            Scheme::Https | Scheme::Http => Ok(parse_http(scheme, &parts)),
            Scheme::Github => parse_github(&parts),
            Scheme::GitHttps | Scheme::GitSsh | Scheme::GitFile => parse_git(scheme, &parts),
            Scheme::S3 => parse_s3(&parts),
        }
        .map_err(|problem| {
            SourceError {
                url: display.clone(),
                problem,
            }
        })?;
        Ok(Self {
            written: written.to_owned(),
            fragment: fragment.map(str::to_owned),
            scheme: parsed.scheme,
            kind: parsed.kind,
            location: parsed.location,
            canonical: parsed.canonical,
            display,
            remote: parsed.remote,
            base: parsed.base,
            suffix: parsed.suffix,
        })
    }

    /// The URL as written, userinfo included, without its fragment.
    ///
    /// An `https` or `http` fetcher sends this URL. It may hold a credential:
    /// never print it, store it or make it part of an identity.
    #[must_use]
    pub fn written(&self) -> &str {
        &self.written
    }

    /// The fragment after `#`, if the URL has one.
    #[must_use]
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    /// The scheme; `git` is [`Scheme::GitHttps`].
    #[must_use]
    pub const fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// File or tree.
    #[must_use]
    pub const fn kind(&self) -> SourceKind {
        self.kind
    }

    /// The parts of the URL that the scheme needs.
    #[must_use]
    pub const fn location(&self) -> &Location {
        &self.location
    }

    /// The canonical URL: the source's identity in the cache.
    #[must_use]
    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// The display form: the URL as written, without its fragment, with no
    /// password, and for schemes other than `git+ssh` with no userinfo.
    #[must_use]
    pub fn display(&self) -> &str {
        &self.display
    }

    /// For `git+` URLs, the URL that git connects with, such as
    /// `https://host/org/repo.git`, userinfo included as written.
    ///
    /// It may hold a credential: never print it, store it or make it part of an
    /// identity.
    #[must_use]
    pub fn remote(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// The `ref` of a `github` or `git+` source.
    #[must_use]
    pub fn git_ref(&self) -> Option<&str> {
        match &self.location {
            Location::Github { git_ref, .. } | Location::Git { git_ref, .. } => Some(git_ref),
            Location::Http { .. } | Location::S3 { .. } => None,
        }
    }

    /// Whether the URL alone makes the source immutable: its `ref` is a full
    /// commit ID. A `fetch()` with `sha256` is immutable too, which the caller
    /// decides.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        self.git_ref().is_some_and(is_full_commit_id)
    }

    /// The name of the file that a `fetch()` into a directory writes: the
    /// percent-decoded last segment of the URL's path, or of the path in the
    /// repository or of the key.
    ///
    /// A source can be valid and still have no file name: an `https` or `http`
    /// URL with an empty path or a path that ends in `/`, such as
    /// `https://host/download/latest/`, is one file whose name the URL does not
    /// give, and a `fetch()` of it needs a `to` that names the file.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] with [`SourceProblem::NoFileName`] when that
    /// segment is empty, `.` or `..`, or decodes to text that holds a `/` or a
    /// NUL.
    pub fn file_name(&self) -> Result<String, SourceError> {
        let last = match &self.location {
            Location::Http { path, .. } => last_segment(path).and_then(decode),
            Location::Github { path, .. } | Location::Git { path, .. } => {
                last_segment(path).map(str::to_owned)
            },
            Location::S3 { key, .. } => last_segment(key).map(str::to_owned),
        };
        last.filter(|name| !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\0']))
            .ok_or_else(|| self.error(SourceProblem::NoFileName))
    }

    /// Resolve the `load` target `target` of this remote module.
    ///
    /// A full URL stands for itself. A relative path resolves against this
    /// module's location: in the same repository and `ref` for `github` and
    /// `git+` sources, and against the URL's path for `https`, `http` and `s3`
    /// sources. `.` segments are dropped and `..` goes up one directory. Under an
    /// `https` or `http` module, a target that ends in `/` (or in a `.` or `..`
    /// segment) resolves to that URL, `/` included, which is one module file like
    /// every `https` or `http` URL; under any other module it names a directory,
    /// which is an error.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] when the target is an absolute local path, is not
    /// a file path, has an empty segment, leaves the repository's root or the root
    /// of the URL's path, or resolves to a URL that does not parse.
    pub fn resolve_module(
        &self,
        target: &str,
    ) -> Result<Self, SourceError> {
        if is_remote(target) {
            return Self::parse(target);
        }
        if target.starts_with('/') {
            return Err(self.error(SourceProblem::AbsoluteModule(target.to_owned())));
        }
        let http = matches!(self.scheme, Scheme::Https | Scheme::Http);
        let (relative, slash) = match target.strip_suffix('/') {
            Some(relative) => (relative, true),
            None => (target, false),
        };
        let directory = slash || matches!(last_segment(relative), Some("." | ".."));
        if target.is_empty() || (directory && !http) {
            return Err(self.error(SourceProblem::ModuleNotFile(target.to_owned())));
        }
        let mut segments = self.directory_segments();
        for segment in relative.split('/') {
            match segment {
                "" => {
                    return Err(self.error(SourceProblem::ModuleEmptySegment(target.to_owned())));
                },
                "." => {},
                ".." => {
                    if segments.pop().is_none() {
                        return Err(self.error(if self.is_repository() {
                            SourceProblem::LeavesRepository(target.to_owned())
                        } else {
                            SourceProblem::LeavesRoot(target.to_owned())
                        }));
                    }
                },
                name => segments.push(encode_segment(name)),
            }
        }
        let mut path = segments.join("/");
        if directory && !path.is_empty() {
            path.push('/');
        }
        let separator = if self.is_repository() { "//" } else { "/" };
        Self::parse(&format!("{}{separator}{path}{}", self.base, self.suffix))
    }

    /// Whether the source is in a repository: a `github` or `git+` source.
    const fn is_repository(&self) -> bool {
        matches!(self.scheme, Scheme::Github) || self.scheme.is_git()
    }

    /// The encoded segments of the directory that holds this source, which a
    /// relative module path starts from.
    fn directory_segments(&self) -> Vec<String> {
        let (path, encoded) = match &self.location {
            Location::Http { path, .. } => (path.as_str(), true),
            Location::Github { path, .. } | Location::Git { path, .. } => (path.as_str(), false),
            Location::S3 { key, .. } => (key.as_str(), false),
        };
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        directory
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(|segment| {
                if encoded {
                    segment.to_owned()
                } else {
                    encode_segment(segment)
                }
            })
            .collect()
    }

    /// An error about this source.
    fn error(
        &self,
        problem: SourceProblem,
    ) -> SourceError {
        SourceError {
            url: self.display.clone(),
            problem,
        }
    }
}

/// The last `/`-separated segment of `path`.
fn last_segment(path: &str) -> Option<&str> {
    path.rsplit('/').next()
}

impl fmt::Debug for Source {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("Source")
            .field("display", &self.display)
            .field("canonical", &self.canonical)
            .field("kind", &self.kind)
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Source {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.display)
    }
}

/// Unit tests for source URLs.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests;
