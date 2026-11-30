// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fetch cache: when kizz checks a fetched source upstream, and what it does
//! when the check fails.
//!
//! A [`FetchCache`] belongs to the [`Engine`](crate::Engine) of one build, one kizz
//! process. It holds the scheme registry, the store, the memo of the build, the
//! offline switch, the wall clock and the cancellation signal. Remote `load()`,
//! `fetch()` and mirroring reach upstream only through it:
//!
//! * [`FetchCache::update`] brings one source up to date and says what the store now
//!   holds and how kizz decided ([`Decision`]). For a file source the content is in the
//!   content store afterwards; for a tree source the entry list is in its record.
//! * [`FetchCache::fetch_entries`] fetches the content of named entries of a tree that
//!   the store does not hold yet, in one batch, so only new or changed files are
//!   downloaded.
//!
//! The rules, from "When a source is checked" and "Failure policy" in
//! `architecture.md`:
//!
//! * A mutable source is checked once per build: the first use checks upstream, and every
//!   later use in the build reuses the result. A new build checks again.
//! * With a `ttl` above 0, a source whose last successful check is at most that many
//!   seconds old is not checked. A check time in the future counts as expired. A check
//!   that answers "unchanged" renews the time. When uses with different `ttl` values meet
//!   in one build, the stricter one triggers the check, and the checked result holds for
//!   the rest of the build.
//! * An immutable source, a `ref` that is a full commit ID or a `fetch()` with `sha256`,
//!   is never checked once the store holds it.
//! * For `github` and `git+` sources, the memo keeps the commit that each repository and
//!   `ref` resolved to in the build: once any source of the pair is checked, every later
//!   use of any source of the pair is brought to that commit, by a check of the source at
//!   that commit, so every file of one repository and `ref` in a build comes from one
//!   commit.
//! * A use with [`FetchOptions::at_commit`] (a module loaded by a relative path) reads
//!   the source at that commit. It is not a check of the source's `ref`: it leaves the
//!   memo's commit of the pair and the source's outcome alone, so a later use without a
//!   commit still checks the `ref` once in the build. Every read at a commit is kept as
//!   the record of the source pinned to the commit (its URL with the commit as `ref`),
//!   which is immutable, so a later read at that commit is served from the store without
//!   a call. The source's own record takes the content at the commit only when it is
//!   absent or its check is older than the check of a `ref` that gave the commit
//!   ([`AtCommit::checked_at_nanos`]), and it then holds that check's time, because a
//!   check of the source's own `ref` at that moment would have found that commit;
//!   otherwise it stays as it is, with its check time. So the source's own record never
//!   goes back to the commit of an older check.
//! * Offline, nothing is checked, `ttl` is ignored, and the stored content is used; with
//!   no stored copy the caller gets [`UpdateOutcome::NotStoredOffline`].
//! * `on_failure` applies only when the store holds a copy and upstream gave no answer:
//!   `"warn"` and `"reuse"` use the stored copy, `"warn"` with a warning that the engine
//!   collects for the caller to print. Every other failure fails, and so does every
//!   failure without a stored copy. A failed check is remembered for the rest of the
//!   build and is not retried. A cancelled fetch stores nothing partial and is not
//!   remembered.
//!
//! Uses of one source, or of sources of one repository and `ref`, wait for each other,
//! so two tasks of a build never check the same source at once. The memo's other locks
//! are held only for a few operations on the data they guard.
//!
//! The relative path of every tree entry is checked before it reaches a record: an
//! entry path that the entry path rules of `kizz-fetch` reject, or that has a `.`
//! segment, fails the check, so paths that compare equal always encode alike.

use std::{
    collections::{BTreeMap, HashMap},
    fmt, fs,
    io::{self, Read as _},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kizz_fetch::{
    BatchSink, Cancellation, Entry, EntryKind, ErrorClass, FetchError, FetchProblem, Fetcher,
    Location, OnFailure, Registry, Request, Resolution, Resolved, Revision, Source, SourceError,
    SourceKind, UnknownScheme, ValidatorKind, validate_entry_path,
};
use kizz_store::{
    ContentError, ContentWriter, DestinationRecord, FetchDecision, FetchExplanation, FetchFiles,
    FetchKind, FileContent, PathKey, RelativePath, Sha256Hash, SourceContent, SourceKey,
    SourceRecord, Store, StoreError, StoredContent, TreeEntry, TreeEntryKind, path_prefix,
};
use kizz_threads::{LOCK_PATIENCE, LockError};

/// How long a use of a source sleeps between tries while another use of the same
/// source, or of the same repository and `ref`, holds it.
const SLOT_POLL: Duration = Duration::from_millis(1);

/// The number of nanoseconds in a second.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// What the fetch cache's field `memo` holds, as a [`LockError`] names it.
const MEMO: &str = "the build's memo of fetched sources";

/// What the fetch cache's field `slots` holds, as a [`LockError`] names it.
const SLOTS: &str = "the build's fetched sources in use";

/// What the fetch cache's field `warnings` holds, as a [`LockError`] names it.
const WARNINGS: &str = "the build's fetch warnings";

/// What the fetch cache's field `notices` holds, as a [`LockError`] names it.
const NOTICES: &str = "the build's notices of remote modules";

/// What the fetch cache's field `destinations` holds, as a [`LockError`] names it.
const DESTINATIONS: &str = "the build's destination files of `fetch()`";

/// What the fetch cache's field `mirrors` holds, as a [`LockError`] names it.
const MIRRORS: &str = "the build's mirror destinations of `fetch()`";

/// The wall clock that ages the checks of the fetch store.
///
/// The engine uses [`SystemClock`]; tests give one that they set.
pub trait WallClock: Send + Sync {
    /// The current time.
    fn now(&self) -> SystemTime;
}

/// The system's wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl WallClock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// How one use of a source asks for it: the options of a `fetch()` call or of a
/// `load()` fragment, and the extras of its requests.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FetchOptions {
    /// How many seconds a successful check stays fresh; 0, the default, checks once
    /// per build.
    pub ttl: u64,
    /// What a check that upstream does not answer does when the store holds a copy.
    pub on_failure: OnFailure,
    /// The SHA-256 hash that the content of a file source must have; with it the
    /// source is immutable.
    pub sha256: Option<Sha256Hash>,
    /// Extra request headers, which are never stored, printed or part of an
    /// identity.
    pub headers: Vec<(String, String)>,
    /// For a `github` or `git+` source, the commit that the use must get: a module
    /// that a remote module loads by a relative path is read at the commit of the
    /// module that loads it.
    ///
    /// Such a use is a read of the source at that commit, not a check of its `ref`:
    /// it neither sets nor reads the commit that the build's memo keeps for the
    /// repository and `ref`, and it does not count as the build's check of the
    /// source. What it reads is kept as the record of the source pinned to the
    /// commit, from which later reads at the commit are served. The source's own
    /// record takes that content only when it is absent or its check is older than
    /// [`AtCommit::checked_at_nanos`], and then holds that time as its check time.
    /// `None` leaves the commit to the build's memo.
    pub at_commit: Option<AtCommit>,
}

/// The commit at which a use reads a source ([`FetchOptions::at_commit`]), and
/// when the check that gave that commit was made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtCommit {
    /// The full commit ID.
    pub commit: String,
    /// The time, in nanoseconds since the Unix epoch, of the check of a `ref` that
    /// gave the commit: the check time of the record of the module that loads by
    /// a relative path, or the one that module inherited itself. A read at the
    /// commit stores it as the check time of the records it writes.
    pub checked_at_nanos: u64,
}

impl fmt::Debug for FetchOptions {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("FetchOptions")
            .field("ttl", &self.ttl)
            .field("on_failure", &self.on_failure)
            .field("sha256", &self.sha256)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("at_commit", &self.at_commit)
            .finish()
    }
}

/// How kizz decided what a use of a source gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Upstream was checked, and the content changed, or the store held none.
    CheckedChanged,
    /// Upstream was checked, and the content is the stored one.
    CheckedUnchanged,
    /// The last successful check is fresh by `ttl`, so upstream was not checked.
    FreshByTtl {
        /// How old the last successful check is.
        age: Duration,
    },
    /// Upstream was checked earlier in this build, and that result holds.
    ReusedFromBuild,
    /// The use asked for the source at a commit ([`FetchOptions::at_commit`]), and the
    /// store held it at that commit, so upstream was not asked.
    AtCommit,
    /// The source is immutable and the store holds it, so it is never checked.
    Immutable,
    /// The build is offline, so the stored copy is used without a check.
    Offline,
    /// The check failed without an answer from upstream, and the failure policy uses
    /// the stored copy.
    ReusedAfterFailure {
        /// The error of the failed check.
        error: FetchError,
    },
}

impl Decision {
    /// Whether upstream was checked in this build: by this use, or by an earlier
    /// one whose result this use reuses.
    #[must_use]
    pub const fn checked(&self) -> bool {
        matches!(
            self,
            Self::CheckedChanged | Self::CheckedUnchanged | Self::ReusedFromBuild
        )
    }

    /// Whether the stored copy is used unverified: after a failed check, or
    /// offline.
    #[must_use]
    pub const fn stale(&self) -> bool {
        matches!(self, Self::ReusedAfterFailure { .. } | Self::Offline)
    }

    /// The decision as a task record keeps it for explanations: the age of a check
    /// that is fresh by `ttl` in whole seconds, and the error of a failed check as
    /// its message, which holds no credential.
    #[must_use]
    pub fn explained(&self) -> FetchDecision {
        match self {
            Self::CheckedChanged => FetchDecision::Changed,
            Self::CheckedUnchanged => FetchDecision::Unchanged,
            Self::FreshByTtl { age } => {
                FetchDecision::Fresh {
                    age_seconds: age.as_secs(),
                }
            },
            Self::ReusedFromBuild => FetchDecision::Reused,
            Self::AtCommit => FetchDecision::AtCommit,
            Self::Immutable => FetchDecision::Immutable,
            Self::Offline => FetchDecision::Offline,
            Self::ReusedAfterFailure { error } => {
                FetchDecision::ReusedAfterFailure {
                    error: error.to_string(),
                }
            },
        }
    }
}

impl Fetched {
    /// The explanation of this use of the source with the canonical URL `url`, a
    /// fetch of `kind`, which wrote, removed and adopted the files that `counts`
    /// counts.
    #[must_use]
    pub fn explanation(
        &self,
        url: &str,
        kind: FetchKind,
        counts: FileCounts,
    ) -> FetchExplanation {
        FetchExplanation {
            url: url.to_owned(),
            kind,
            decision: self.decision.explained(),
            old_revision: self.previous_revision.clone(),
            new_revision: self.record.revision.clone(),
            stale: self.decision.stale(),
            written: counts.written,
            removed: counts.removed,
            adopted: counts.adopted,
        }
    }
}

/// The numbers of files that one fetch wrote, removed and adopted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileCounts {
    /// The files it created or changed.
    pub written: u64,
    /// The files it removed.
    pub removed: u64,
    /// The files it found with upstream's content and took into its record.
    pub adopted: u64,
}

/// What the store holds for a source after a use, and how kizz decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// The source record, as the store now holds it.
    pub record: SourceRecord,
    /// How kizz decided.
    pub decision: Decision,
    /// The revision that the store held before this use, if it held the source.
    pub previous_revision: Option<String>,
    /// The content that the store held before this use, if it held the source, so
    /// the caller can tell whether the content changed.
    pub previous_content: Option<SourceContent>,
}

/// The outcome of [`FetchCache::update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The store holds the source.
    Current(Box<Fetched>),
    /// The build is offline and the store holds no copy of the source; nothing was
    /// recorded. The caller decides what that means: an existing destination is
    /// used as it is, and a missing one fails the task.
    NotStoredOffline,
}

/// A warning of the `"warn"` failure policy: a stored copy was used because
/// upstream gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchWarning {
    /// The source's display form, which holds no credential.
    pub url: String,
    /// The error of the failed check.
    pub error: FetchError,
}

impl fmt::Display for FetchWarning {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(
            f,
            "using the stored copy of `{}` because the check failed: {}",
            self.url, self.error
        )
    }
}

/// A loud notice of a remote `load()`, which the caller prints in kizz's warning
/// style and repeats in the summary, each once per build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadNotice {
    /// A remote module's content differs from what the fetch store held before
    /// this build, which the previous build used.
    ModuleChanged {
        /// The module's canonical URL.
        url: String,
        /// The revision that the store held before, if upstream gave one.
        old_revision: Option<String>,
        /// The revision that the store holds now, if upstream gives one.
        new_revision: Option<String>,
    },
    /// An option of a remote `load()` URL's fragment uses a variable without a
    /// `:-default`, and the caller environment has it unset or empty, so the option
    /// takes its built-in default.
    UnsetVariable {
        /// The `load` statement: the file that holds it and its line.
        site: String,
        /// The module's display form, which holds no credential.
        url: String,
        /// The option.
        option: &'static str,
        /// The variable that is unset or empty.
        variable: String,
        /// The option's built-in default, as the fragment writes it.
        default: &'static str,
    },
    /// The build is offline, the fetch store holds no copy of a `fetch()` source,
    /// and its destination exists, so it is used as it is, unverified, and nothing
    /// is recorded.
    Unverified {
        /// The `fetch()` call: the file that holds it and its line.
        site: String,
        /// The source's display form, which holds no credential.
        url: String,
        /// The destination file.
        path: String,
    },
    /// A mirror overwrote a file that was edited in the project since a fetch wrote
    /// it, because its content also changed upstream.
    Overwritten {
        /// The `fetch()` call: the file that holds it and its line.
        site: String,
        /// The source's display form, which holds no credential.
        url: String,
        /// The file that was overwritten.
        path: String,
    },
    /// The build is offline, and a file of a vendored mirror does not match the
    /// mirror's `.kizz.vendor`.
    VendorMismatch {
        /// The `fetch()` call: the file that holds it and its line.
        site: String,
        /// The source's display form, which holds no credential.
        url: String,
        /// The file.
        path: String,
        /// What does not match.
        problem: String,
    },
}

impl fmt::Display for LoadNotice {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::ModuleChanged {
                url,
                old_revision,
                new_revision,
            } => {
                let revision = |revision: Option<&str>| {
                    revision.map_or_else(
                        || "no revision".to_owned(),
                        |revision| format!("revision {revision}"),
                    )
                };
                write!(
                    f,
                    "the remote module `{url}` changed since the previous build, from {} to {}",
                    revision(old_revision.as_deref()),
                    revision(new_revision.as_deref())
                )
            },
            Self::UnsetVariable {
                site,
                url,
                option,
                variable,
                default,
            } => {
                write!(
                    f,
                    "{site}: the fragment option `{option}` of the load of `{url}` uses \
                     `${{{variable}}}`, which is unset or empty in the caller environment, so \
                     `{option}` takes its built-in default, {default}; write \
                     `${{{variable}:-<value>}}` to give it a default"
                )
            },
            Self::Unverified { site, url, path } => {
                write!(
                    f,
                    "{site}: the build is offline and the fetch store holds no copy of `{url}`, \
                     so {path} is used as it is and cannot be verified"
                )
            },
            Self::Overwritten { site, url, path } => {
                write!(
                    f,
                    "{site}: {path} was edited since `{url}` was mirrored into it, and it changed \
                     upstream too, so the mirror overwrote the local edit"
                )
            },
            Self::VendorMismatch {
                site,
                url,
                path,
                problem,
            } => {
                write!(
                    f,
                    "{site}: the build is offline, and {path} does not match `.kizz.vendor` of \
                     the vendored mirror of `{url}`: {problem}"
                )
            },
        }
    }
}

/// Why a use of a source failed.
#[derive(Debug, thiserror::Error)]
pub enum FetchCacheError {
    /// No registered fetcher serves the source's scheme.
    #[error(transparent)]
    UnknownScheme(#[from] UnknownScheme),
    /// The fetcher failed, and the failure policy does not use a stored copy.
    #[error(transparent)]
    Fetch(FetchError),
    /// The build was cancelled; nothing partial was stored.
    #[error("`{url}`: cancelled")]
    Cancelled {
        /// The source's display form.
        url: String,
    },
    /// The content of a source given `sha256` has another hash; nothing was stored
    /// under its URL.
    #[error("`{url}`: the content has the SHA-256 hash {actual}, but `sha256` asks for {expected}")]
    Sha256Mismatch {
        /// The source's display form.
        url: String,
        /// The hash that `sha256` asks for.
        expected: Sha256Hash,
        /// The hash of the content.
        actual: Sha256Hash,
    },
    /// `sha256` was given for a tree.
    #[error("`{url}`: `sha256` is for single files only, and this URL names a tree")]
    Sha256OnTree {
        /// The source's display form.
        url: String,
    },
    /// Upstream listed a tree entry whose path kizz rejects.
    #[error("`{url}`: the tree entry path {path:?} is rejected because {reason}")]
    EntryPath {
        /// The source's display form.
        url: String,
        /// The rejected path.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// Upstream listed one tree entry path twice.
    #[error("`{url}`: upstream lists the tree entry `{path}` twice")]
    DuplicateEntry {
        /// The source's display form.
        url: String,
        /// The path.
        path: String,
    },
    /// The store holds no tree for the source whose entries were asked for.
    #[error("`{url}`: the store holds no entry list of this tree; bring it up to date first")]
    NoStoredTree {
        /// The source's display form.
        url: String,
    },
    /// An entry that was asked for is not in the stored tree.
    #[error("`{url}`: the tree has no entry `{path}`")]
    NoSuchEntry {
        /// The source's display form.
        url: String,
        /// The path asked for.
        path: String,
    },
    /// An entry that was asked for is not a file, so it has no content.
    #[error("`{url}`: the tree entry `{path}` is a {kind}, not a file")]
    NotAFile {
        /// The source's display form.
        url: String,
        /// The entry's path.
        path: String,
        /// What the entry is.
        kind: &'static str,
    },
    /// The content of an entry is not stored, and the build is offline.
    #[error(
        "`{url}`: the content of the tree entry `{path}` is not stored, and the build is offline"
    )]
    EntryNotStoredOffline {
        /// The source's display form.
        url: String,
        /// The entry's path.
        path: String,
    },
    /// The URL of a source at the commit of its repository and `ref` does not
    /// parse.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// The store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The content store failed.
    #[error(transparent)]
    Content(#[from] ContentError),
    /// The memo stayed locked.
    #[error(transparent)]
    Lock(#[from] LockError),
    /// Two `fetch()` calls of the build write one destination file from different
    /// sources.
    #[error(
        "{path} is the destination of two `fetch()` calls of this build with different \
         sources: `{first_url}` at {first_site}, and `{url}` at {site}; give each source its \
         own destination"
    )]
    DestinationTaken {
        /// The destination file.
        path: String,
        /// The display form of the source of the first call.
        first_url: String,
        /// The first call: the file that holds it and its line.
        first_site: String,
        /// The display form of the source of this call.
        url: String,
        /// This call.
        site: String,
    },
    /// A mirror destination of this call and another mirror's destination, of
    /// another call of the build or recorded by an earlier build, lie one inside the
    /// other.
    #[error(transparent)]
    MirrorOverlap(Box<Overlap>),
    /// The destination file of a single-file `fetch()` of the build lies inside the
    /// destination directory of a mirror of the build.
    #[error(transparent)]
    FileInMirror(Box<FileInMirror>),
}

/// A single-file `fetch()` destination that lies inside a mirror's directory, both
/// named by calls of one build.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{path}, the destination of `{url}` at {site}, lies inside {dir}, where `{mirror_url}` at \
     {mirror_site} mirrors a tree; a mirrored directory holds only the mirror's files, so give \
     the file a destination outside it"
)]
pub struct FileInMirror {
    /// The single-file destination.
    pub path: String,
    /// The display form of the single-file source.
    pub url: String,
    /// The single-file call: the file that holds it and its line.
    pub site: String,
    /// The mirror's destination directory.
    pub dir: String,
    /// The display form of the mirror's source.
    pub mirror_url: String,
    /// The mirror's call.
    pub mirror_site: String,
}

/// Two mirror destinations that lie one inside the other: one of a `fetch()` call,
/// and one of another call of the build or of a mirror that an earlier build
/// recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    /// This call's destination directory.
    pub dir: String,
    /// The display form of this call's source.
    pub url: String,
    /// This call: the file that holds it and its line.
    pub site: String,
    /// The other mirror's destination directory.
    pub other_dir: String,
    /// The display form of the other mirror's source; for a recorded mirror, its
    /// canonical URL.
    pub other_url: String,
    /// The other call, the file that holds it and its line, or `None` for a mirror
    /// that an earlier build recorded.
    pub other_site: Option<String>,
}

impl fmt::Display for Overlap {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let Self {
            dir,
            url,
            site,
            other_dir,
            other_url,
            other_site,
        } = self;
        match other_site {
            Some(other_site) => {
                write!(
                    f,
                    "{dir}, the destination of `{url}` at {site}, and {other_dir}, the \
                     destination of `{other_url}` at {other_site}, lie one inside the other; a \
                     mirror cannot hold another mirror, so give each its own directory"
                )
            },
            None => {
                write!(
                    f,
                    "{dir}, the destination of `{url}` at {site}, and {other_dir}, where an \
                     earlier build mirrored `{other_url}`, lie one inside the other; a mirror \
                     cannot hold another mirror, so give this mirror another directory, or \
                     delete the other mirror's directory and run `kizz cache clean`"
                )
            },
        }
    }
}

impl std::error::Error for Overlap {}

/// A destination file that a `fetch()` of the build writes, with the source and
/// the call that first named it.
#[derive(Debug, Clone)]
struct Claim {
    /// The source's canonical URL.
    canonical: String,
    /// The source's display form.
    url: String,
    /// The call: the file that holds it and its line.
    site: String,
}

impl FetchCacheError {
    /// Whether the build was cancelled.
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    /// The error of a fetcher, or the cancellation that it reports.
    fn fetch(error: FetchError) -> Self {
        if error.class() == ErrorClass::Cancelled {
            Self::Cancelled {
                url: error.url().to_owned(),
            }
        } else {
            Self::Fetch(error)
        }
    }
}

/// How a check failed: by the fetcher, which the memo and the failure policy see,
/// or otherwise.
enum CheckError {
    /// The fetcher failed.
    Fetch(FetchError),
    /// Something else failed.
    Other(FetchCacheError),
}

impl From<FetchError> for CheckError {
    fn from(error: FetchError) -> Self {
        Self::Fetch(error)
    }
}

impl From<FetchCacheError> for CheckError {
    fn from(error: FetchCacheError) -> Self {
        Self::Other(error)
    }
}

impl From<StoreError> for CheckError {
    fn from(error: StoreError) -> Self {
        Self::Other(error.into())
    }
}

impl From<ContentError> for CheckError {
    fn from(error: ContentError) -> Self {
        Self::Other(error.into())
    }
}

/// The outcome of a source's check in this build.
#[derive(Debug, Clone)]
enum Checked {
    /// The check succeeded, and the store holds its result.
    Succeeded,
    /// The check failed with this error of the fetcher.
    Failed(FetchError),
}

/// The memo of one build.
#[derive(Debug, Default)]
struct Memo {
    /// The outcome of each source's check in this build, by canonical URL.
    sources: HashMap<String, Checked>,
    /// The commit that each repository and `ref` resolved to in this build, by the
    /// key of [`pair_key`].
    commits: HashMap<String, String>,
}

/// The fetch cache of one build.
pub struct FetchCache<'a> {
    /// Holds the source records and the content files.
    store: &'a Store,
    /// The fetcher of each scheme.
    registry: Registry,
    /// Whether the build is offline.
    offline: bool,
    /// The wall clock that ages the checks.
    clock: Arc<dyn WallClock>,
    /// Set when the build is cancelled.
    cancel: Cancellation,
    /// How long a lock of the memo, the slots or the warnings may stay held.
    lock_patience: Duration,
    /// The memo of the build.
    memo: Mutex<Memo>,
    /// One lock per source, or per repository and `ref`, held by its use.
    slots: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// The warnings of the `"warn"` policy, one per source, in order.
    warnings: Mutex<Vec<FetchWarning>>,
    /// The notices of remote `load()`s, each once, in order.
    notices: Mutex<Vec<LoadNotice>>,
    /// The destination files of the build's `fetch()` calls, each with the first
    /// source and call that named it.
    destinations: Mutex<HashMap<PathBuf, Claim>>,
    /// The mirror destination directories of the build's `fetch()` calls, each with
    /// the first source and call that named it.
    mirrors: Mutex<HashMap<PathBuf, Claim>>,
}

impl fmt::Debug for FetchCache<'_> {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("FetchCache")
            .field("registry", &self.registry)
            .field("offline", &self.offline)
            .field("memo", &self.memo)
            .field("warnings", &self.warnings)
            .field("notices", &self.notices)
            .finish_non_exhaustive()
    }
}

impl<'a> FetchCache<'a> {
    /// A fetch cache for one build that keeps its records in `store` and stops when
    /// `cancel` is set, with no registered scheme, online, on the system clock.
    #[must_use]
    pub fn new(
        store: &'a Store,
        cancel: Cancellation,
    ) -> Self {
        Self {
            store,
            registry: Registry::new(),
            offline: false,
            clock: Arc::new(SystemClock),
            cancel,
            lock_patience: LOCK_PATIENCE,
            memo: Mutex::new(Memo::default()),
            slots: Mutex::new(HashMap::new()),
            warnings: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            destinations: Mutex::new(HashMap::new()),
            mirrors: Mutex::new(HashMap::new()),
        }
    }

    /// Serve the schemes of `registry`.
    pub(crate) fn set_registry(
        &mut self,
        registry: Registry,
    ) {
        self.registry = registry;
    }

    /// Make the build offline, or online.
    pub(crate) const fn set_offline(
        &mut self,
        offline: bool,
    ) {
        self.offline = offline;
    }

    /// Age the checks with `clock`.
    pub(crate) fn set_clock(
        &mut self,
        clock: Arc<dyn WallClock>,
    ) {
        self.clock = clock;
    }

    /// Wait at most `patience` for a lock of the memo, the slots or the warnings.
    pub(crate) const fn set_lock_patience(
        &mut self,
        patience: Duration,
    ) {
        self.lock_patience = patience;
    }

    /// Whether the build is offline.
    #[must_use]
    pub const fn is_offline(&self) -> bool {
        self.offline
    }

    /// The scheme registry.
    #[must_use]
    pub const fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The warnings of the `"warn"` policy so far, one per source, in order.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the warnings stay locked.
    pub fn warnings(&self) -> Result<Vec<FetchWarning>, LockError> {
        Ok(self.lock(&self.warnings, WARNINGS)?.clone())
    }

    /// The notices of remote `load()`s so far, each once, in order.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the notices stay locked.
    pub fn notices(&self) -> Result<Vec<LoadNotice>, LockError> {
        Ok(self.lock(&self.notices, NOTICES)?.clone())
    }

    /// Keep `notice`, unless the build already has the same one, so each is printed
    /// once per build.
    ///
    /// # Errors
    ///
    /// A [`LockError`] when the notices stay locked.
    pub fn notify(
        &self,
        notice: LoadNotice,
    ) -> Result<(), LockError> {
        let mut notices = self.lock(&self.notices, NOTICES)?;
        if !notices.contains(&notice) {
            notices.push(notice);
        }
        Ok(())
    }

    /// Note that the `fetch()` call at `site` writes the destination file `path`
    /// from `source`, unless another call of the build writes it from a different
    /// source, so a build cannot move a file between two sources in every pass. The
    /// same source may write one file from any number of calls. Destinations are
    /// compared by their lexical form, with `.` and `..` collapsed, so
    /// `a/../b` and `b` are one file. A destination inside the directory of a mirror
    /// of the build fails too.
    ///
    /// # Errors
    ///
    /// [`FetchCacheError::DestinationTaken`] naming both sources and both calls,
    /// [`FetchCacheError::FileInMirror`] naming the file and the mirror, or a
    /// [`LockError`] when the destinations stay locked.
    pub fn claim_destination(
        &self,
        path: &Path,
        source: &Source,
        site: &str,
    ) -> Result<(), FetchCacheError> {
        let path = lexical(path);
        let mut destinations = self.lock(&self.destinations, DESTINATIONS)?;
        let mirrors = self.lock(&self.mirrors, MIRRORS)?;
        if let Some((dir, mirror)) = mirrors
            .iter()
            .find(|(dir, _)| path.starts_with(dir) && path != **dir)
        {
            return Err(FetchCacheError::FileInMirror(Box::new(FileInMirror {
                path: path.display().to_string(),
                url: source.display().to_owned(),
                site: site.to_owned(),
                dir: dir.display().to_string(),
                mirror_url: mirror.url.clone(),
                mirror_site: mirror.site.clone(),
            })));
        }
        drop(mirrors);
        let claim = destinations.entry(path.clone()).or_insert_with(|| {
            Claim {
                canonical: source.canonical().to_owned(),
                url: source.display().to_owned(),
                site: site.to_owned(),
            }
        });
        if claim.canonical == source.canonical() {
            return Ok(());
        }
        Err(FetchCacheError::DestinationTaken {
            path: path.display().to_string(),
            first_url: claim.url.clone(),
            first_site: claim.site.clone(),
            url: source.display().to_owned(),
            site: site.to_owned(),
        })
    }

    /// Note that the `fetch()` call at `site` mirrors `source` into the directory
    /// `dir`, compared by its lexical form, unless that overlaps another mirror: the
    /// same directory claimed by another call of the build with a different
    /// source, a directory of the build's other mirrors that lies inside `dir` or
    /// holds it, or the destination of a mirror that the store records inside `dir`
    /// or holding it. A record of `dir` itself is the same mirror, whatever its
    /// source, so a changed `ref` or filter continues it. A single-file destination
    /// of the build inside `dir` fails too.
    ///
    /// # Errors
    ///
    /// [`FetchCacheError::DestinationTaken`], [`FetchCacheError::MirrorOverlap`] or
    /// [`FetchCacheError::FileInMirror`] naming both calls, a [`LockError`], or a
    /// failure of the store.
    pub fn claim_mirror(
        &self,
        dir: &Path,
        source: &Source,
        site: &str,
    ) -> Result<(), FetchCacheError> {
        let dir = lexical(dir);
        let shown = dir.display().to_string();
        let destinations = self.lock(&self.destinations, DESTINATIONS)?;
        let mut mirrors = self.lock(&self.mirrors, MIRRORS)?;
        if let Some((path, file)) = destinations
            .iter()
            .find(|(path, _)| path.starts_with(&dir) && **path != dir)
        {
            return Err(FetchCacheError::FileInMirror(Box::new(FileInMirror {
                path: path.display().to_string(),
                url: file.url.clone(),
                site: file.site.clone(),
                dir: shown,
                mirror_url: source.display().to_owned(),
                mirror_site: site.to_owned(),
            })));
        }
        drop(destinations);
        for (claimed, claim) in mirrors.iter() {
            if *claimed == dir {
                if claim.canonical == source.canonical() {
                    continue;
                }
                return Err(FetchCacheError::DestinationTaken {
                    path: shown,
                    first_url: claim.url.clone(),
                    first_site: claim.site.clone(),
                    url: source.display().to_owned(),
                    site: site.to_owned(),
                });
            }
            if claimed.starts_with(&dir) || dir.starts_with(claimed) {
                return Err(FetchCacheError::MirrorOverlap(Box::new(Overlap {
                    dir: shown,
                    url: source.display().to_owned(),
                    site: site.to_owned(),
                    other_dir: claimed.display().to_string(),
                    other_url: claim.url.clone(),
                    other_site: Some(claim.site.clone()),
                })));
            }
        }
        let txn = self.store.read()?;
        let mut recorded: Vec<(PathBuf, DestinationRecord)> = Vec::new();
        for ancestor in dir.ancestors().skip(1) {
            let key = PathKey(ancestor.to_path_buf());
            if let Some(record) = txn.get::<DestinationRecord>(&key)? {
                recorded.push((key.0, record));
            }
        }
        recorded.extend(
            txn.scan::<DestinationRecord>(&path_prefix(&dir))?
                .into_iter()
                .map(|(key, record)| (key.0, record)),
        );
        if let Some((other, record)) = recorded.into_iter().next() {
            return Err(FetchCacheError::MirrorOverlap(Box::new(Overlap {
                dir: shown,
                url: source.display().to_owned(),
                site: site.to_owned(),
                other_dir: other.display().to_string(),
                other_url: record.source,
                other_site: None,
            })));
        }
        mirrors.entry(dir).or_insert_with(|| {
            Claim {
                canonical: source.canonical().to_owned(),
                url: source.display().to_owned(),
                site: site.to_owned(),
            }
        });
        Ok(())
    }

    /// The destination record of the mirror in the directory `dir`, if the store
    /// holds one.
    ///
    /// # Errors
    ///
    /// A failure of the store.
    pub fn destination(
        &self,
        dir: &Path,
    ) -> Result<Option<DestinationRecord>, FetchCacheError> {
        Ok(self
            .store
            .read()?
            .get::<DestinationRecord>(&PathKey(dir.to_path_buf()))?)
    }

    /// Store `record` as the destination record of the mirror in `dir`.
    ///
    /// # Errors
    ///
    /// A failure of the store.
    pub fn put_destination(
        &self,
        dir: &Path,
        record: &DestinationRecord,
    ) -> Result<(), FetchCacheError> {
        let mut txn = self.store.write()?;
        txn.put(&PathKey(dir.to_path_buf()), record)?;
        txn.commit()?;
        Ok(())
    }

    /// The content file of the file `file` of a source record, open for reading, so
    /// that its content can be streamed to a destination.
    ///
    /// # Errors
    ///
    /// A [`ContentError`] when the content file cannot be opened.
    pub fn open_file(
        &self,
        file: &FileContent,
    ) -> Result<fs::File, ContentError> {
        self.store.fetch_files().open(&file.hashes.blake3)
    }

    /// The content of the file `file` of a source record, read whole, as a remote
    /// module is.
    ///
    /// # Errors
    ///
    /// A [`ContentError`] when the content file cannot be opened or read.
    pub fn read_file(
        &self,
        file: &FileContent,
    ) -> Result<Vec<u8>, ContentError> {
        let files = self.store.fetch_files();
        let mut bytes = Vec::new();
        files
            .open(&file.hashes.blake3)?
            .read_to_end(&mut bytes)
            .map_err(|source| {
                ContentError::Io {
                    action: "read the content file",
                    path: files.content_path(&file.hashes.blake3),
                    source,
                }
            })?;
        Ok(bytes)
    }

    /// Bring `source` up to date as `options` ask, and return what the store now
    /// holds and how kizz decided, or, offline with no stored copy,
    /// [`UpdateOutcome::NotStoredOffline`].
    ///
    /// For a file source the content is in the content store afterwards. For a tree
    /// source the entry list is in the record, and [`FetchCache::fetch_entries`]
    /// fetches the content of entries.
    ///
    /// # Errors
    ///
    /// A [`FetchCacheError`]: an unknown scheme, a failed check that the policy does
    /// not cover, a cancellation, a `sha256` mismatch, a rejected entry path, or a
    /// failure of the store.
    pub fn update(
        &self,
        source: &Source,
        options: &FetchOptions,
    ) -> Result<UpdateOutcome, FetchCacheError> {
        let fetcher = self.registry.fetcher(source)?;
        if options.sha256.is_some() && source.kind() == SourceKind::Tree {
            return Err(FetchCacheError::Sha256OnTree {
                url: source.display().to_owned(),
            });
        }
        let slot = self.slot(source)?;
        let _held = self.hold(&slot, source)?;
        let stored = self.stored_copy(source, options)?;
        let previous_revision = stored.as_ref().and_then(|record| record.revision.clone());
        let previous_content = stored.as_ref().map(|record| record.content.clone());
        let current = |record: SourceRecord, decision: Decision| {
            Ok(UpdateOutcome::Current(Box::new(Fetched {
                record,
                decision,
                previous_revision: previous_revision.clone(),
                previous_content: previous_content.clone(),
            })))
        };
        let immutable = source.is_immutable() || options.sha256.is_some();
        if immutable && let Some(record) = stored {
            return current(record, Decision::Immutable);
        }
        if self.offline {
            return match stored {
                Some(record) => current(record, Decision::Offline),
                None => Ok(UpdateOutcome::NotStoredOffline),
            };
        }
        let pair = pair_key(source);
        if let (Some(_), Some(at)) = (&pair, options.at_commit.as_ref()) {
            return self
                .read_at_commit(fetcher, source, stored.as_ref(), at, options)
                .map(|fetched| UpdateOutcome::Current(Box::new(fetched)));
        }
        let (checked, pair_commit) = {
            let memo = self.lock(&self.memo, MEMO)?;
            (
                memo.sources.get(source.canonical()).cloned(),
                pair.as_ref()
                    .and_then(|pair| memo.commits.get(pair).cloned()),
            )
        };
        let at_pair_commit = |record: &SourceRecord| {
            pair_commit
                .as_deref()
                .is_none_or(|commit| record.validator.get(ValidatorKind::Commit) == Some(commit))
        };
        match (checked, stored) {
            (Some(Checked::Failed(error)), stored) => {
                self.after_failure(source, error, stored, options)
                    .and_then(|(record, decision)| current(record, decision))
            },
            (Some(Checked::Succeeded), Some(record)) if at_pair_commit(&record) => {
                current(record, Decision::ReusedFromBuild)
            },
            (_, Some(record)) if options.ttl > 0 && at_pair_commit(&record) => {
                if let Some(age) = self.fresh_age(record.checked_at_nanos, options.ttl) {
                    return current(record, Decision::FreshByTtl { age });
                }
                self.check_and_remember(
                    fetcher,
                    source,
                    Some(record),
                    options,
                    pair,
                    pair_commit.as_deref(),
                )
                .and_then(|(record, decision)| current(record, decision))
            },
            (_, stored) => {
                self.check_and_remember(
                    fetcher,
                    source,
                    stored,
                    options,
                    pair,
                    pair_commit.as_deref(),
                )
                .and_then(|(record, decision)| current(record, decision))
            },
        }
    }

    /// Fetch the content of the entries at `paths` of the tree source `source`
    /// whose content the store does not hold yet, in one batch, at the revision of
    /// its record, and return the record with their hashes.
    ///
    /// Entries whose content is stored are not downloaded, so after one upstream
    /// file changes only that file is.
    ///
    /// # Errors
    ///
    /// A [`FetchCacheError`]: no stored tree, a path that is not a file entry of
    /// it, content that is not stored while offline, a failed fetch, a
    /// cancellation, or a failure of the store. Nothing is recorded then.
    pub fn fetch_entries(
        &self,
        source: &Source,
        paths: &[RelativePath],
    ) -> Result<SourceRecord, FetchCacheError> {
        let fetcher = self.registry.fetcher(source)?;
        let url = || source.display().to_owned();
        let slot = self.slot(source)?;
        let _held = self.hold(&slot, source)?;
        let key = SourceKey(source.canonical().to_owned());
        let mut record = self
            .store
            .read()?
            .get::<SourceRecord>(&key)?
            .filter(|record| record.kind() == kizz_store::SourceKind::Tree)
            .ok_or_else(|| FetchCacheError::NoStoredTree { url: url() })?;
        let files = self.store.fetch_files();
        let SourceContent::Tree { entries } = &mut record.content else {
            return Err(FetchCacheError::NoStoredTree { url: url() });
        };
        let mut missing: BTreeMap<String, Entry> = BTreeMap::new();
        for path in paths {
            let text = path.as_path().to_str().unwrap_or_default().to_owned();
            let entry = entries.get(path).ok_or_else(|| {
                FetchCacheError::NoSuchEntry {
                    url: url(),
                    path: text.clone(),
                }
            })?;
            if entry.kind != TreeEntryKind::File {
                return Err(FetchCacheError::NotAFile {
                    url: url(),
                    path: text,
                    kind: kind_name(entry.kind),
                });
            }
            if entry
                .stored
                .is_some_and(|hashes| files.contains(&hashes.blake3))
            {
                continue;
            }
            missing.insert(text.clone(), Entry {
                path: text,
                id: entry.upstream_id.clone(),
                size: entry.size,
                executable: entry.executable,
                kind: EntryKind::File,
            });
        }
        if missing.is_empty() {
            return Ok(record);
        }
        if self.offline {
            return Err(FetchCacheError::EntryNotStoredOffline {
                url: url(),
                path: missing.into_keys().next().unwrap_or_default(),
            });
        }
        let at = Resolved {
            validator: record.validator.clone(),
            revision: record.revision.clone().map(Revision::new),
        };
        let wanted: Vec<Entry> = missing.into_values().collect();
        let mut sink = StoreSink {
            files: files.clone(),
            current: None,
            done: Vec::new(),
        };
        fetcher
            .get_batch(source, &at, &wanted, &self.request(&[]), &mut sink)
            .map_err(FetchCacheError::fetch)?;
        for (path, content) in sink.done {
            if let Some(entry) = entries.get_mut(&RelativePath::new(path)) {
                entry.stored = Some(content.hashes);
                entry.size = Some(content.size);
            }
        }
        let mut txn = self.store.write()?;
        txn.put(&key, &record)?;
        txn.commit()?;
        Ok(record)
    }

    /// Check `source`, remember the outcome in the memo, and apply the failure
    /// policy to a failed check.
    fn check_and_remember(
        &self,
        fetcher: &dyn Fetcher,
        source: &Source,
        stored: Option<SourceRecord>,
        options: &FetchOptions,
        pair: Option<String>,
        pair_commit: Option<&str>,
    ) -> Result<(SourceRecord, Decision), FetchCacheError> {
        if self.cancel.is_cancelled() {
            return Err(FetchCacheError::Cancelled {
                url: source.display().to_owned(),
            });
        }
        let target = match pair_commit {
            Some(commit) => pinned(source, commit)?,
            None => source.clone(),
        };
        match self.check(fetcher, source, &target, stored.as_ref(), options, None) {
            Ok((record, changed)) => {
                let mut memo = self.lock(&self.memo, MEMO)?;
                memo.sources
                    .insert(source.canonical().to_owned(), Checked::Succeeded);
                if let (Some(pair), Some(commit)) =
                    (pair, record.validator.get(ValidatorKind::Commit))
                {
                    memo.commits
                        .entry(pair)
                        .or_insert_with(|| commit.to_owned());
                }
                let decision = if changed {
                    Decision::CheckedChanged
                } else {
                    Decision::CheckedUnchanged
                };
                Ok((record, decision))
            },
            Err(CheckError::Fetch(error)) if error.class() == ErrorClass::Cancelled => {
                Err(FetchCacheError::fetch(error))
            },
            Err(CheckError::Fetch(error)) => {
                self.lock(&self.memo, MEMO)?.sources.insert(
                    source.canonical().to_owned(),
                    Checked::Failed(error.clone()),
                );
                self.after_failure(source, error, stored, options)
            },
            Err(CheckError::Other(error)) => Err(error),
        }
    }

    /// Read `source` at the commit that [`FetchOptions::at_commit`] gives, `at`, and
    /// apply the failure policy to a failed read.
    ///
    /// The read is not a check of the source's `ref`: it neither reads nor sets the
    /// commit that the memo keeps for the repository and `ref`, and it does not record
    /// an outcome for the source. A failed read is remembered for the rest of the
    /// build under the source at the commit, which is not the source's own key, so it
    /// is not retried in every pass and it is not the outcome of a check of the `ref`.
    ///
    /// Where the content at the commit comes from, in this order, with no upstream
    /// call for the first two:
    ///
    /// * the record of the source pinned to the commit, which every earlier read at the
    ///   commit stored and which is immutable;
    /// * the source's own record, `stored`, when it is at the commit; it is then copied
    ///   to the pinned record;
    /// * upstream, at the commit, stored as the pinned record.
    ///
    /// Every record that the read writes holds [`AtCommit::checked_at_nanos`], the
    /// time of the check of a `ref` that gave the commit, as its check time: a check
    /// of the source's own `ref` at that time would have found the same commit.
    ///
    /// The source's own record takes the content at the commit, and that time, only
    /// when it is absent or its check is older; the caller is then told of a change
    /// when its content differs. Otherwise it stays as it is, with its check time, and
    /// the caller is told of no change. So the own record never goes back to the
    /// commit of an older check, and once each commit has been read, later reads at
    /// it make no call and change nothing.
    fn read_at_commit(
        &self,
        fetcher: &dyn Fetcher,
        source: &Source,
        stored: Option<&SourceRecord>,
        at: &AtCommit,
        options: &FetchOptions,
    ) -> Result<Fetched, FetchCacheError> {
        let commit = at.commit.as_str();
        let at_commit =
            |record: &SourceRecord| record.validator.get(ValidatorKind::Commit) == Some(commit);
        let target = pinned(source, commit)?;
        let kept = self
            .stored_copy(&target, options)?
            .filter(|record| at_commit(record));
        let (read, decision) = match (kept, stored.filter(|record| at_commit(record))) {
            (Some(record), _) => (record, Decision::AtCommit),
            (None, Some(own)) => {
                let record = SourceRecord {
                    checked_at_nanos: at.checked_at_nanos,
                    ..own.clone()
                };
                self.put_record(&target, &record)?;
                (record, Decision::AtCommit)
            },
            (None, None) => {
                let failure = |error: FetchError| {
                    self.after_failure(source, error, stored.cloned(), options)
                        .map(|(record, decision)| {
                            Fetched {
                                previous_revision: stored.and_then(|own| own.revision.clone()),
                                previous_content: stored.map(|own| own.content.clone()),
                                record,
                                decision,
                            }
                        })
                };
                let key = target.canonical().to_owned();
                let failed = match self.lock(&self.memo, MEMO)?.sources.get(&key) {
                    Some(Checked::Failed(error)) => Some(error.clone()),
                    Some(Checked::Succeeded) | None => None,
                };
                if let Some(error) = failed {
                    return failure(error);
                }
                if self.cancel.is_cancelled() {
                    return Err(FetchCacheError::Cancelled {
                        url: source.display().to_owned(),
                    });
                }
                match self.check(
                    fetcher,
                    &target,
                    &target,
                    stored,
                    options,
                    Some(at.checked_at_nanos),
                ) {
                    Ok((record, true)) => (record, Decision::CheckedChanged),
                    Ok((record, false)) => (record, Decision::CheckedUnchanged),
                    Err(CheckError::Fetch(error)) if error.class() == ErrorClass::Cancelled => {
                        return Err(FetchCacheError::fetch(error));
                    },
                    Err(CheckError::Fetch(error)) => {
                        self.lock(&self.memo, MEMO)?
                            .sources
                            .insert(key, Checked::Failed(error.clone()));
                        return failure(error);
                    },
                    Err(CheckError::Other(error)) => return Err(error),
                }
            },
        };
        let moves = stored.is_none_or(|own| own.checked_at_nanos < at.checked_at_nanos);
        if moves {
            self.put_record(source, &SourceRecord {
                checked_at_nanos: at.checked_at_nanos,
                ..read.clone()
            })?;
        }
        let previous = if moves { stored } else { Some(&read) };
        Ok(Fetched {
            previous_revision: previous.and_then(|record| record.revision.clone()),
            previous_content: previous.map(|record| record.content.clone()),
            record: read,
            decision,
        })
    }

    /// Store `record` as the record of `source`.
    fn put_record(
        &self,
        source: &Source,
        record: &SourceRecord,
    ) -> Result<(), FetchCacheError> {
        let mut txn = self.store.write()?;
        txn.put(&SourceKey(source.canonical().to_owned()), record)?;
        txn.commit()?;
        Ok(())
    }

    /// The failure policy: the stored copy when upstream gave no answer and the
    /// policy uses it, with a warning for `"warn"`; otherwise the error.
    fn after_failure(
        &self,
        source: &Source,
        error: FetchError,
        stored: Option<SourceRecord>,
        options: &FetchOptions,
    ) -> Result<(SourceRecord, Decision), FetchCacheError> {
        match (error.class(), stored, options.on_failure) {
            (ErrorClass::NoAnswer, Some(record), OnFailure::Warn | OnFailure::Reuse) => {
                if options.on_failure == OnFailure::Warn {
                    let mut warnings = self.lock(&self.warnings, WARNINGS)?;
                    if !warnings.iter().any(|known| known.url == source.display()) {
                        warnings.push(FetchWarning {
                            url: source.display().to_owned(),
                            error: error.clone(),
                        });
                    }
                }
                Ok((record, Decision::ReusedAfterFailure { error }))
            },
            _ => Err(FetchCacheError::fetch(error)),
        }
    }

    /// Check `target`, which is `source` or `source` at a commit, against the stored
    /// copy, fetch what changed, and store the new record under `source`; returns it
    /// and whether the content changed.
    ///
    /// The record holds `checked_at_nanos` as the time of its check, or, when that is
    /// `None`, now: a check of `source` or of `source` at the commit that its
    /// repository and `ref` resolved to in this build is made now, while a read at a
    /// commit gives the time of the check of a `ref` that gave the commit.
    fn check(
        &self,
        fetcher: &dyn Fetcher,
        source: &Source,
        target: &Source,
        stored: Option<&SourceRecord>,
        options: &FetchOptions,
        checked_at_nanos: Option<u64>,
    ) -> Result<(SourceRecord, bool), CheckError> {
        let request = self.request(&options.headers);
        let resolution =
            fetcher.resolve(target, stored.map(|record| &record.validator), &request)?;
        let checked_at_nanos = checked_at_nanos.unwrap_or_else(|| self.now_nanos());
        let (resolved, changed, previous) = match (resolution, stored) {
            (Resolution::Changed(resolved), stored) => (resolved, true, stored),
            (Resolution::Unchanged(newer), Some(record)) => {
                let resolved = newer.unwrap_or_else(|| {
                    Resolved {
                        validator: record.validator.clone(),
                        revision: record.revision.clone().map(Revision::new),
                    }
                });
                (resolved, false, Some(record))
            },
            (Resolution::Unchanged(Some(resolved)), None) => (resolved, true, None),
            (Resolution::Unchanged(None), None) => {
                return Err(CheckError::Fetch(FetchError::new(
                    source,
                    FetchProblem::Local(
                        "the fetcher answered \"unchanged\" to a check without a previous \
                         validator"
                            .to_owned(),
                    ),
                )));
            },
        };
        let files = self.store.fetch_files();
        let content = match (source.kind(), previous.map(|record| &record.content)) {
            (SourceKind::File, Some(SourceContent::File { file }))
                if !changed && files.contains(&file.hashes.blake3) =>
            {
                SourceContent::File { file: *file }
            },
            (SourceKind::File, _) => {
                let file = download(fetcher, source, &resolved, &request, &files)?;
                if let Some(expected) = options.sha256
                    && file.hashes.sha256 != expected
                {
                    return Err(CheckError::Other(FetchCacheError::Sha256Mismatch {
                        url: source.display().to_owned(),
                        expected,
                        actual: file.hashes.sha256,
                    }));
                }
                SourceContent::File { file }
            },
            (SourceKind::Tree, Some(SourceContent::Tree { entries })) if !changed => {
                SourceContent::Tree {
                    entries: entries.clone(),
                }
            },
            (SourceKind::Tree, previous) => {
                let listed = fetcher.list(source, &resolved, &request)?;
                SourceContent::Tree {
                    entries: tree_entries(source, listed, previous, &files)?,
                }
            },
        };
        let record = SourceRecord {
            validator: resolved.validator,
            revision: resolved
                .revision
                .map(|revision| revision.as_str().to_owned()),
            checked_at_nanos,
            content,
        };
        let mut txn = self.store.write()?;
        txn.put(&SourceKey(source.canonical().to_owned()), &record)?;
        txn.commit()?;
        Ok((record, changed))
    }

    /// The stored copy of `source` that a use with `options` can be served from:
    /// its record when it has the source's kind, the content file of a file source
    /// is stored, and a `sha256` that `options` give matches.
    fn stored_copy(
        &self,
        source: &Source,
        options: &FetchOptions,
    ) -> Result<Option<SourceRecord>, FetchCacheError> {
        let record = self
            .store
            .read()?
            .get::<SourceRecord>(&SourceKey(source.canonical().to_owned()))?;
        let files = self.store.fetch_files();
        Ok(record.filter(|record| {
            match (&record.content, source.kind()) {
                (SourceContent::File { file }, SourceKind::File) => {
                    files.contains(&file.hashes.blake3)
                        && options
                            .sha256
                            .is_none_or(|expected| expected == file.hashes.sha256)
                },
                (SourceContent::Tree { .. }, SourceKind::Tree) => true,
                _ => false,
            }
        }))
    }

    /// The age of a check made at `checked_at_nanos`, when it is fresh by `ttl`
    /// seconds: at most that old, and not in the future.
    fn fresh_age(
        &self,
        checked_at_nanos: u64,
        ttl: u64,
    ) -> Option<Duration> {
        let age = self.now_nanos().checked_sub(checked_at_nanos)?;
        let limit = ttl.saturating_mul(NANOS_PER_SECOND);
        (age <= limit).then(|| Duration::from_nanos(age))
    }

    /// Now, in nanoseconds since the Unix epoch; 0 before it.
    fn now_nanos(&self) -> u64 {
        self.clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            })
    }

    /// A request that the build's cancellation stops, with `headers`.
    fn request(
        &self,
        headers: &[(String, String)],
    ) -> Request {
        Request::new(self.cancel.clone()).with_headers(headers.iter().cloned())
    }

    /// Lock `mutex`, which guards `what`, with the cache's patience.
    fn lock<'m, T>(
        &self,
        mutex: &'m Mutex<T>,
        what: &'static str,
    ) -> Result<MutexGuard<'m, T>, LockError> {
        kizz_threads::lock_within(mutex, what, self.lock_patience)
    }

    /// The lock that the uses of `source`, or of its repository and `ref`, hold.
    fn slot(
        &self,
        source: &Source,
    ) -> Result<Arc<Mutex<()>>, LockError> {
        let key = pair_key(source).unwrap_or_else(|| source.canonical().to_owned());
        let mut slots = self.lock(&self.slots, SLOTS)?;
        Ok(Arc::clone(slots.entry(key).or_default()))
    }

    /// Hold `slot` for a use of `source`, waiting while another use holds it, as
    /// long as that use runs, until the build is cancelled.
    fn hold<'m>(
        &self,
        slot: &'m Mutex<()>,
        source: &Source,
    ) -> Result<MutexGuard<'m, ()>, FetchCacheError> {
        loop {
            match slot.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => {},
            }
            if self.cancel.is_cancelled() {
                return Err(FetchCacheError::Cancelled {
                    url: source.display().to_owned(),
                });
            }
            thread::sleep(SLOT_POLL);
        }
    }
}

/// Stream the file source `source` at `resolved` into a new content file.
fn download(
    fetcher: &dyn Fetcher,
    source: &Source,
    resolved: &Resolved,
    request: &Request,
    files: &FetchFiles<'_>,
) -> Result<FileContent, CheckError> {
    let mut writer = files.writer()?;
    let info = fetcher.get(source, resolved, request, &mut writer)?;
    let stored = writer.finish()?;
    Ok(FileContent {
        hashes: stored.hashes,
        size: stored.size,
        executable: info.executable,
    })
}

/// `path` with `.` components dropped and each `..` removing the component before
/// it, without asking the file system; `..` at the root stays at the root.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {},
            Component::ParentDir => {
                // At the root, `..` is the root again, so nothing is removed.
                result.pop();
            },
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                result.push(component);
            },
        }
    }
    result
}

/// The key of the repository and `ref` of a `github` or `git+` source whose `ref`
/// is not a full commit ID, under which the memo keeps the commit of the build.
fn pair_key(source: &Source) -> Option<String> {
    if source.is_immutable() {
        return None;
    }
    match source.location() {
        Location::Github {
            owner,
            repository,
            git_ref,
            ..
        } => Some(format!("github://{owner}/{repository}?ref={git_ref}")),
        Location::Git {
            repository,
            git_ref,
            ..
        } => Some(format!("{repository}?ref={git_ref}")),
        Location::Http { .. } | Location::S3 { .. } => None,
    }
}

/// `source`, a `github` or `git+` source, at `commit`: its URL as written, with
/// `commit` as its `ref`.
fn pinned(
    source: &Source,
    commit: &str,
) -> Result<Source, SourceError> {
    let written = source.written();
    let base = written.split_once('?').map_or(written, |(base, _)| base);
    Source::parse(&format!("{base}?ref={commit}"))
}

/// The name of a tree entry kind, for messages.
const fn kind_name(kind: TreeEntryKind) -> &'static str {
    match kind {
        TreeEntryKind::File => "file",
        TreeEntryKind::SymbolicLink => "symbolic link",
        TreeEntryKind::Submodule => "submodule",
    }
}

/// The entries of the tree source `source` that upstream listed as `listed`, with
/// the stored content of each entry that `previous` holds with the same upstream
/// ID, when its content file is still stored. An entry's size is the listed one;
/// when the listing gives none and the stored content is carried over, it is the
/// size known from the previous record.
fn tree_entries(
    source: &Source,
    listed: Vec<Entry>,
    previous: Option<&SourceContent>,
    files: &FetchFiles<'_>,
) -> Result<BTreeMap<RelativePath, TreeEntry>, FetchCacheError> {
    let previous = match previous {
        Some(SourceContent::Tree { entries }) => Some(entries),
        _ => None,
    };
    let mut entries = BTreeMap::new();
    for entry in listed {
        let path = entry_path(source, &entry.path)?;
        let kind = match entry.kind {
            EntryKind::File => TreeEntryKind::File,
            EntryKind::SymbolicLink => TreeEntryKind::SymbolicLink,
            EntryKind::Submodule => TreeEntryKind::Submodule,
        };
        let kept = previous
            .and_then(|entries| entries.get(&path))
            .filter(|known| {
                kind == TreeEntryKind::File
                    && known.kind == TreeEntryKind::File
                    && known.upstream_id == entry.id
                    && known
                        .stored
                        .is_some_and(|hashes| files.contains(&hashes.blake3))
            });
        let stored = kept.and_then(|known| known.stored);
        let size = entry.size.or_else(|| kept.and_then(|known| known.size));
        let tree_entry = TreeEntry {
            upstream_id: entry.id,
            size,
            executable: entry.executable,
            stored,
            kind,
        };
        if entries.insert(path, tree_entry).is_some() {
            return Err(FetchCacheError::DuplicateEntry {
                url: source.display().to_owned(),
                path: entry.path,
            });
        }
    }
    Ok(entries)
}

/// The relative path of the tree entry `path` of `source`, checked by the entry
/// path rules, with no `.` segment either, so that it is normalized: paths that
/// compare equal are the same text.
fn entry_path(
    source: &Source,
    path: &str,
) -> Result<RelativePath, FetchCacheError> {
    let rejected = |reason: String| {
        FetchCacheError::EntryPath {
            url: source.display().to_owned(),
            path: path.to_owned(),
            reason,
        }
    };
    validate_entry_path(path).map_err(|error| rejected(error.problem.to_string()))?;
    if path.split('/').any(|segment| segment == ".") {
        return Err(rejected("it has a `.` component".to_owned()));
    }
    Ok(RelativePath::new(path))
}

/// Where [`FetchCache::fetch_entries`] puts the content of a batch: each entry in a
/// new content file.
struct StoreSink<'s> {
    /// The content files.
    files: FetchFiles<'s>,
    /// The writer of the entry that is started and not finished.
    current: Option<ContentWriter<'s>>,
    /// Each finished entry's path and stored content.
    done: Vec<(String, StoredContent)>,
}

impl BatchSink for StoreSink<'_> {
    fn start(
        &mut self,
        _entry: &Entry,
    ) -> io::Result<()> {
        self.current = Some(self.files.writer().map_err(io::Error::other)?);
        Ok(())
    }

    fn write(
        &mut self,
        _entry: &Entry,
        bytes: &[u8],
    ) -> io::Result<()> {
        match self.current.as_mut() {
            Some(writer) => io::Write::write_all(writer, bytes),
            None => Err(io::Error::other("no entry of the batch was started")),
        }
    }

    fn finish(
        &mut self,
        entry: &Entry,
    ) -> io::Result<()> {
        let writer = self
            .current
            .take()
            .ok_or_else(|| io::Error::other("no entry of the batch was started"))?;
        let stored = writer.finish().map_err(io::Error::other)?;
        self.done.push((entry.path.clone(), stored));
        Ok(())
    }
}
