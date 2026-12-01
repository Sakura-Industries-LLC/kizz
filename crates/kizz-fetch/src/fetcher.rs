// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fetcher contract: the cheap check, the content operations, and the request
//! context that every operation takes.
//!
//! A fetcher is stateless and decides no policy. It reads no cache and writes
//! none, and it takes no TTL and no failure policy: the caller supplies the
//! previous validator, keeps what the fetcher returns, and decides what to do with
//! an error from its class.

use std::{fmt, io};

use kizz_trace::Cancellation;

use crate::{FetchError, FetchProblem, Resolution, Resolved, Source, Validator};

/// The context of one fetcher operation: the cancellation signal, and the extras
/// of the request that are never part of an identity.
///
/// Its `Debug` form shows the names of the headers, never their values.
#[derive(Clone, Default)]
pub struct Request {
    /// Set when the build is cancelled, as Ctrl-C does.
    cancellation: Cancellation,
    /// Extra request headers, by name, in the order given.
    headers: Vec<(String, String)>,
}

impl Request {
    /// A request that `cancellation` cancels, with no extra header.
    #[must_use]
    pub fn new(cancellation: Cancellation) -> Self {
        Self {
            cancellation,
            headers: Vec::new(),
        }
    }

    /// The request with the extra request headers `headers`, such as an
    /// authorization header. Their values are never stored, printed or part of an
    /// identity. Only the `https` and `http` fetchers take headers.
    #[must_use]
    pub fn with_headers(
        mut self,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.headers = headers.into_iter().collect();
        self
    }

    /// The cancellation signal.
    #[must_use]
    pub const fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// The extra request headers, by name, in the order given.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Whether the build was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Fail with [`FetchProblem::Cancelled`] when the build was cancelled.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of class "cancelled" about `source`.
    pub fn check_cancelled(
        &self,
        source: &Source,
    ) -> Result<(), FetchError> {
        if self.is_cancelled() {
            Err(FetchError::new(source, FetchProblem::Cancelled))
        } else {
            Ok(())
        }
    }

    /// Fail with [`FetchProblem::HeadersNotAccepted`] when the request has
    /// headers, for a fetcher whose scheme takes none.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of class "usage" about `source`.
    pub fn refuse_headers(
        &self,
        source: &Source,
    ) -> Result<(), FetchError> {
        if self.headers.is_empty() {
            Ok(())
        } else {
            Err(FetchError::new(
                source,
                FetchProblem::HeadersNotAccepted(source.scheme()),
            ))
        }
    }
}

impl fmt::Debug for Request {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("Request")
            .field("cancellation", &self.cancellation)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The kind of an entry of a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A symbolic link.
    SymbolicLink,
    /// A git submodule.
    Submodule,
}

/// One entry of a tree, as its fetcher lists it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entry {
    /// The path relative to the tree's root, `/`-separated, such as
    /// `guide/intro.md`. The caller checks it with
    /// [`validate_entry_path`](crate::validate_entry_path) before writing.
    pub path: String,
    /// The entry's upstream ID, such as a git blob ID or an S3 `ETag`, which changes
    /// when its content changes.
    pub id: String,
    /// The size of its content in bytes when the upstream listing gives it, as an
    /// S3 listing does, and `None` when it is not known before the content is
    /// fetched, as for git, whose trees name no size. No caller may require it.
    pub size: Option<u64>,
    /// Whether the file is executable.
    pub executable: bool,
    /// File, symbolic link or submodule.
    pub kind: EntryKind,
}

/// What [`Fetcher::get`] reports about the file it streamed, beside its content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FileInfo {
    /// Whether the file is executable at the resolved revision. Schemes that have
    /// no executable bit, `https`, `http` and `s3`, report `false`.
    pub executable: bool,
}

/// Where the files of a batch go: each entry is started, written in parts and
/// finished, one entry after the other.
pub trait BatchSink {
    /// The content of `entry` begins.
    ///
    /// # Errors
    ///
    /// An I/O error when the sink cannot take the entry.
    fn start(
        &mut self,
        entry: &Entry,
    ) -> io::Result<()>;

    /// `bytes` is the next part of the content of `entry`, which was started.
    ///
    /// # Errors
    ///
    /// An I/O error when the sink cannot take the bytes.
    fn write(
        &mut self,
        entry: &Entry,
        bytes: &[u8],
    ) -> io::Result<()>;

    /// The content of `entry` is complete.
    ///
    /// # Errors
    ///
    /// An I/O error when the sink cannot finish the entry.
    fn finish(
        &mut self,
        entry: &Entry,
    ) -> io::Result<()>;
}

/// A fetcher of the sources of one or more schemes.
///
/// It has two operations: the cheap check, [`Fetcher::resolve`], and the content
/// operations, [`Fetcher::get`] for a file source and, for a tree source,
/// [`Fetcher::list`], [`Fetcher::get_entry`] and [`Fetcher::get_batch`]. It is
/// stateless and decides no policy: it reads and writes no cache, takes no TTL and
/// no failure policy, and keeps nothing between calls that changes its answers.
/// Each operation fails with [`FetchProblem::Cancelled`] when the request's
/// cancellation is set while it runs, and with
/// [`FetchProblem::HeadersNotAccepted`] when the request has headers that its
/// scheme does not take.
///
/// A file's validator changes whenever its content or its executable bit changes,
/// even when only the bit changes, so that a caller that keeps the bit with the
/// content sees the change as "changed". In git a change of mode alone keeps the
/// blob ID, so a git fetcher puts the file's mode in the object part of its
/// validator, beside the blob ID.
pub trait Fetcher: Send + Sync {
    /// The cheap check of `source` against `previous`, the validator that the
    /// caller kept from the last check, if any.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of its class.
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError>;

    /// Stream the content of the file source `source`, at the revision `at` that a
    /// check resolved, to `sink`, in parts, without holding the whole file in
    /// memory, and report the file's executable bit at that revision.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of its class; a sink that refuses a write is
    /// [`FetchProblem::Sink`].
    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError>;

    /// The entries of the tree source `source` at the revision `at`, sorted by
    /// path.
    ///
    /// A fetcher of schemes without trees keeps the default, which fails with a
    /// usage error.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of its class.
    fn list(
        &self,
        source: &Source,
        _at: &Resolved,
        _request: &Request,
    ) -> Result<Vec<Entry>, FetchError> {
        Err(no_trees(source))
    }

    /// Stream the content of `entry`, a file of the tree source `source` at the
    /// revision `at`, to `sink`.
    ///
    /// A fetcher of schemes without trees keeps the default, which fails with a
    /// usage error.
    ///
    /// # Errors
    ///
    /// A [`FetchError`] of its class; an entry that is not a file is
    /// [`FetchProblem::NotAFile`], and a sink that refuses a write is
    /// [`FetchProblem::Sink`].
    fn get_entry(
        &self,
        source: &Source,
        _at: &Resolved,
        _entry: &Entry,
        _request: &Request,
        _sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        Err(no_trees(source))
    }

    /// Stream the content of each of `entries`, files of the tree source `source`
    /// at the revision `at`, to `sink`, in their order.
    ///
    /// The default fetches them one by one with [`Fetcher::get_entry`], checking
    /// for cancellation before each; a fetcher that can fetch several files at
    /// once overrides it.
    ///
    /// # Errors
    ///
    /// The first [`FetchError`]; the entries before it are finished, and the one
    /// that failed is started and not finished.
    fn get_batch(
        &self,
        source: &Source,
        at: &Resolved,
        entries: &[Entry],
        request: &Request,
        sink: &mut dyn BatchSink,
    ) -> Result<(), FetchError> {
        for entry in entries {
            request.check_cancelled(source)?;
            sink.start(entry)
                .map_err(|error| sink_error(source, &error))?;
            self.get_entry(source, at, entry, request, &mut EntryWriter {
                sink: &mut *sink,
                entry,
            })?;
            sink.finish(entry)
                .map_err(|error| sink_error(source, &error))?;
        }
        Ok(())
    }
}

/// The error of an operation on a tree of `source`, whose scheme has no trees.
fn no_trees(source: &Source) -> FetchError {
    FetchError::new(
        source,
        FetchProblem::Usage(format!("`{}` URLs have no trees", source.scheme())),
    )
}

/// The [`FetchProblem::Sink`] error of a sink that refused content of `source`
/// with `error`.
#[must_use]
pub fn sink_error(
    source: &Source,
    error: &io::Error,
) -> FetchError {
    FetchError::new(source, FetchProblem::Sink(error.to_string()))
}

/// A writer that passes what it is given to a [`BatchSink`] as the content of one
/// entry.
struct EntryWriter<'sink, 'entry> {
    /// The sink of the batch.
    sink: &'sink mut dyn BatchSink,
    /// The entry being written.
    entry: &'entry Entry,
}

impl io::Write for EntryWriter<'_, '_> {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.sink.write(self.entry, bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
