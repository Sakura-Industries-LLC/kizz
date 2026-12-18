// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The file operations of task programs, behind the `fs` functions and the dotenv
//! reads of `env.load_file` and `env.read`.
//!
//! Every operation resolves its path against the task directory, where an
//! absolute path stands for itself and paths outside the tree are allowed, and it
//! records each access it makes in the task's [`Accesses`]:
//!
//! * a read of a file's content is a `read`, and a path found missing is a `probe`;
//! * an existence check is a `probe`;
//! * reading a directory's entries is a `list`, and a missing directory is a `probe`;
//! * a write is a `write` of the file and of every parent directory it created.
//!
//! Writes happen only when the content differs, so an unchanged file keeps its
//! timestamps; a write is recorded either way. A write that changes the file is
//! also a change, which [`FileChanges`] keeps with when it happened, so a pass in
//! which a task program changed a file does work and the task is the file's last
//! writer. Text is UTF-8: bytes that are not valid UTF-8 are replaced with U+FFFD, as
//! with command output. JSON is written in a stable form: object keys sorted by their
//! UTF-8 bytes, `indent` spaces per level, and a trailing newline.
//!
//! A file of the fetch store reaches its destination through
//! [`Files::write_stored`], with the same rules as a write: nothing is written when
//! the destination already holds the content, which is compared by size and by a
//! hash that is computed while the file is read in parts, never by loading either
//! file whole; otherwise the content is copied from a reader in parts of
//! [`COPY_BUFFER`] bytes into a new file beside the destination, which is renamed
//! over it, so memory stays bounded and a failed copy leaves the destination as it
//! was.
//!
//! For the observation report of `kizz run --output`, the operations can also note
//! how each access ended ([`Files::noting`]): into [`AccessOutcomes`], `ok` for an
//! access whose operation succeeded, and otherwise the number of the system's
//! error, which [`AccessOutcomes::observations`] names through the tracer's
//! error-name query, such as `ENOENT` for a missing file's probe. Without it, as in
//! every build, nothing more than the accesses is kept.
//!
//! Kizz owns the preload file of the directory where kizz runs, `.kizz.json`, when
//! the caller names it ([`Files::owning`]): every operation that would write,
//! create or remove it fails with [`FileError::KizzOwned`] before it touches
//! anything, whatever spelling of the path reaches it, `..` parts, the absolute
//! path or a symbolic link to it included, and even when a write would leave the
//! file as it is. A `.kizz.json` anywhere else is an ordinary file.
//!
//! No operation can panic ("Kizz never panics"): a glob pattern is split at its
//! first glob component with `slice::get`, never `split_at`, and the indentation of
//! JSON is built in space reserved with `String::try_reserve_exact`, never with
//! `str::repeat`, which panics when the length overflows, so an indent too large
//! for memory is an error of the write.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind, Read, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use globset::{GlobBuilder, GlobMatcher};
use kizz_trace::{AbsolutePath, AccessKind, Accesses, Observations, Outcome};
use serde::ser::Error as _;
use sha2::{Digest as _, Sha256};

use crate::observe::is_device;

/// The size of the buffer through which [`Files::write_stored`] copies a file and
/// hashes a destination: the most of either that is in memory at once.
pub const COPY_BUFFER: usize = 64 * 1024;

/// The number of the next temporary file that [`Files::write_stored`] makes, so
/// that two copies in one process never pick the same name.
static NEXT_COPY: AtomicU64 = AtomicU64::new(0);

/// A file of the fetch store that [`Files::write_stored`] copies to a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredFile {
    /// The size of the content in bytes.
    pub size: u64,
    /// The BLAKE3 hash of the content.
    pub blake3: [u8; 32],
    /// Whether the destination is made executable.
    pub executable: bool,
}

/// What the destination of [`Files::write_stored`] holds.
enum Holds {
    /// The content and the executable bit of the stored file.
    Same,
    /// The content, with the other executable bit.
    OtherMode,
    /// Something else, or nothing.
    Other,
}

/// Whether the mode `mode` makes a file executable: its owner may execute it.
const fn is_executable(mode: u32) -> bool {
    mode & 0o100 != 0
}

/// `mode` made executable wherever it is readable, or not executable at all.
const fn with_executable(
    mode: u32,
    executable: bool,
) -> u32 {
    if executable {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    }
}

/// What the file at `path` holds compared with `stored`: its size first, then the
/// BLAKE3 hash of its content, read in parts of [`COPY_BUFFER`] bytes, then its
/// executable bit. A path that is missing, not a regular file or unreadable holds
/// something else.
fn holds(
    path: &Path,
    stored: &StoredFile,
) -> Holds {
    let Ok(metadata) = fs::metadata(path) else {
        return Holds::Other;
    };
    if !metadata.is_file() || metadata.len() != stored.size {
        return Holds::Other;
    }
    let Ok(file) = fs::File::open(path) else {
        return Holds::Other;
    };
    let mut hasher = blake3::Hasher::new();
    if copy_in_parts(file, &mut hasher).is_err()
        || *blake3::Hasher::finalize(&hasher).as_bytes() != stored.blake3
    {
        return Holds::Other;
    }
    if is_executable(metadata.permissions().mode()) == stored.executable {
        Holds::Same
    } else {
        Holds::OtherMode
    }
}

/// Copy everything that `reader` gives into `writer`, in parts of at most
/// [`COPY_BUFFER`] bytes, and return the number of bytes copied.
fn copy_in_parts(
    mut reader: impl Read,
    writer: &mut impl io::Write,
) -> io::Result<u64> {
    let mut buffer = vec![0_u8; COPY_BUFFER];
    let mut copied: u64 = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => return Ok(copied),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let part = buffer.get(..read).ok_or_else(|| {
            io::Error::other("the reader reported more bytes than its buffer holds")
        })?;
        writer.write_all(part)?;
        copied = copied.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
}

/// The BLAKE3 hash of the content of the file at `path`, read in parts of
/// [`COPY_BUFFER`] bytes, never whole.
///
/// # Errors
///
/// The error of opening or reading the file.
pub fn blake3_of_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    copy_in_parts(fs::File::open(path)?, &mut hasher)?;
    Ok(*blake3::Hasher::finalize(&hasher).as_bytes())
}

/// The SHA-256 hash of the content of the file at `path`, read in parts of
/// [`COPY_BUFFER`] bytes, never whole.
///
/// # Errors
///
/// The error of opening or reading the file.
pub fn sha256_of_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256Writer(Sha256::new());
    copy_in_parts(fs::File::open(path)?, &mut hasher)?;
    Ok(hasher.0.finalize().into())
}

/// A SHA-256 hasher that [`copy_in_parts`] can write into.
struct Sha256Writer(Sha256);

impl io::Write for Sha256Writer {
    fn write(
        &mut self,
        buf: &[u8],
    ) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The file that a write of `path` writes: `path` itself, or, when it is a symbolic
/// link, the file the chain of links ends at, as opening `path` for writing
/// follows it. A chain longer than 40 links is an error, as the system's own limit
/// makes it.
fn write_target(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link = fs::read_link(&target)?;
                let parent = target.parent().unwrap_or_else(|| Path::new("/"));
                target = parent.join(link);
            },
            _ => return Ok(target),
        }
    }
    Err(io::Error::other(format!(
        "{} is a chain of more than 40 symbolic links",
        path.display()
    )))
}

/// Whether writing `path` would write the file `owned`: `path` names it, after the
/// symbolic links that a write follows when `follow` is set, either exactly or
/// through a parent directory that resolves to the directory of `owned`, by any
/// spelling, `..` parts and symbolic links included. A removal or a directory
/// creation follows no final link, so it passes `follow` unset.
fn writes_owned(
    path: &Path,
    owned: &AbsolutePath,
    follow: bool,
) -> bool {
    let target = if follow {
        write_target(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    if target == owned.as_path() {
        return true;
    }
    let owned = owned.as_path();
    let (Some(name), Some(parent), Some(owned_name), Some(owned_parent)) = (
        target.file_name(),
        target.parent(),
        owned.file_name(),
        owned.parent(),
    ) else {
        return false;
    };
    name == owned_name
        && fs::canonicalize(parent).is_ok_and(|parent| {
            fs::canonicalize(owned_parent).is_ok_and(|owned_parent| parent == owned_parent)
        })
}

/// Copy the content that `open` gives, which must be `stored`, into a new file
/// beside the file that `path` names, with the executable bit of `stored`, and
/// rename it over that file; when `path` is a symbolic link, the file is the link's
/// target, so the content is written through the link, as a plain write does.
/// A failed copy removes the new file and leaves `path` as it was.
fn copy_into<R: Read>(
    path: &Path,
    stored: &StoredFile,
    open: impl FnOnce() -> io::Result<R>,
) -> io::Result<()> {
    let path = &write_target(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let number = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{name}.kizz-fetch.{}.{number}",
        std::process::id()
    ));
    let copied =
        copy_to_new_file(&temporary, stored, open).and_then(|()| fs::rename(&temporary, path));
    if copied.is_err() {
        // The copy already failed; a temporary file that cannot be removed only
        // stays behind, and the copy's own error is the one that matters.
        let _ignored = fs::remove_file(&temporary);
    }
    copied
}

/// Copy the content that `open` gives, which must be `stored`, into the new file
/// `temporary`, with the executable bit of `stored`.
fn copy_to_new_file<R: Read>(
    temporary: &Path,
    stored: &StoredFile,
    open: impl FnOnce() -> io::Result<R>,
) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)?;
    let size = copy_in_parts(open()?, &mut file)?;
    if size != stored.size {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "the stored content has {size} bytes, but its record says {}",
                stored.size
            ),
        ));
    }
    file.flush()?;
    let mode = file.metadata()?.permissions().mode();
    file.set_permissions(fs::Permissions::from_mode(with_executable(
        mode,
        stored.executable,
    )))
}

/// A file operation that failed.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// The file system reported an error for a path.
    #[error("{action} {path}: {source}")]
    Io {
        /// What was being done, such as `cannot read`.
        action: &'static str,
        /// The path.
        path: AbsolutePath,
        /// The error.
        source: io::Error,
    },
    /// A file did not hold valid JSON.
    #[error("{path} does not hold valid JSON: {source}")]
    InvalidJson {
        /// The file.
        path: AbsolutePath,
        /// What is wrong with it.
        source: serde_json::Error,
    },
    /// A value could not be written as JSON.
    #[error("cannot write {path} as JSON: {message}")]
    NotJson {
        /// The file.
        path: AbsolutePath,
        /// Why the value has no JSON form.
        message: String,
    },
    /// A glob pattern is not valid.
    #[error("invalid glob pattern `{pattern}`: {message}")]
    Pattern {
        /// The pattern.
        pattern: String,
        /// What is wrong with it.
        message: String,
    },
    /// A task program tried to write, create or remove the preload file of the
    /// directory where kizz runs, which kizz owns ([`Files::owning`]).
    #[error(
        "cannot write {path}: kizz owns this file, the `.kizz.json` of the directory where kizz \
         runs, so a task program may not write, create or remove it"
    )]
    KizzOwned {
        /// The path that the program named, resolved against the task directory.
        path: AbsolutePath,
    },
}

impl FileError {
    /// An I/O error of `action` on `path`.
    const fn io(
        action: &'static str,
        path: AbsolutePath,
        source: io::Error,
    ) -> Self {
        Self::Io {
            action,
            path,
            source,
        }
    }
}

/// Whether an error says that a path, or one of its parent directories, does not
/// exist.
fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Whether the mode of `metadata` has an execute bit for its owner, group or
/// others, as `command -v` asks.
#[cfg(unix)]
fn has_execute_bit(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

/// Every regular file may be executed where modes have no execute bit.
#[cfg(not(unix))]
const fn has_execute_bit(_metadata: &fs::Metadata) -> bool {
    true
}

/// A file that a task program changed, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// The absolute path of the file.
    pub path: AbsolutePath,
    /// When the program last changed it, in nanoseconds since the Unix epoch.
    pub at_nanos: u64,
}

/// The files that a task program changed through `fs.write` and `fs.write_json`, in
/// the order it first changed each one, without repeats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileChanges {
    /// The changed files.
    files: Vec<ChangedFile>,
    /// The changed files that a `fetch()` changed first, so a run can tell a
    /// fetch's writes apart from the program's own.
    fetched: Vec<AbsolutePath>,
}

impl FileChanges {
    /// No changes.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            files: Vec::new(),
            fetched: Vec::new(),
        }
    }

    /// Note that the file at `path` changed at `at_nanos`; a file already noted
    /// keeps its place and takes the later time.
    pub fn record(
        &mut self,
        path: AbsolutePath,
        at_nanos: u64,
    ) {
        if let Some(file) = self.files.iter_mut().find(|file| file.path == path) {
            file.at_nanos = file.at_nanos.max(at_nanos);
        } else {
            self.files.push(ChangedFile { path, at_nanos });
        }
    }

    /// Add the changes of `other`, which came after these; a file that `other`
    /// notes as changed first by a fetch stays so when it is new here.
    pub fn merge(
        &mut self,
        other: Self,
    ) {
        for file in other.files {
            let new = !self.files.iter().any(|noted| noted.path == file.path);
            if new && other.fetched.contains(&file.path) {
                self.fetched.push(file.path.clone());
            }
            self.record(file.path, file.at_nanos);
        }
    }

    /// How many files changed.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.files.len()
    }

    /// Note that the files changed first after the first `start` were changed by
    /// a fetch.
    pub fn fetched_after(
        &mut self,
        start: usize,
    ) {
        for file in self.files.iter().skip(start) {
            if !self.fetched.contains(&file.path) {
                self.fetched.push(file.path.clone());
            }
        }
    }

    /// Whether the program changed a file other than through a fetch.
    #[must_use]
    pub fn changed_by_program(&self) -> bool {
        self.files
            .iter()
            .any(|file| !self.fetched.contains(&file.path))
    }

    /// Whether no file changed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The changed files, in the order they first changed.
    #[must_use]
    pub fn files(&self) -> &[ChangedFile] {
        &self.files
    }

    /// The paths of the changed files, in the order they first changed.
    #[must_use]
    pub fn paths(&self) -> Vec<AbsolutePath> {
        self.files.iter().map(|file| file.path.clone()).collect()
    }
}

/// Now, in nanoseconds since the Unix epoch.
fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// How one file operation of a task program ended, before its error is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Noted {
    /// The operation succeeded.
    Ok,
    /// The operation failed with the system's error of this number.
    Errno(i32),
    /// The operation failed with an error that has no number.
    Unnumbered,
}

impl Noted {
    /// How an operation ended that failed with `error`, or succeeded when it is
    /// `None`.
    fn of(error: Option<&io::Error>) -> Self {
        match error {
            None => Self::Ok,
            Some(error) => error.raw_os_error().map_or(Self::Unnumbered, Self::Errno),
        }
    }

    /// The outcome as a report shows it: `ok`, the error's name, which `error_name`
    /// gives its number, or `unknown` for an error without a number.
    fn outcome(
        self,
        error_name: &impl Fn(i32) -> String,
    ) -> Outcome {
        match self {
            Self::Ok => Outcome::Ok,
            Self::Errno(errno) => Outcome::Error(error_name(errno)),
            Self::Unnumbered => Outcome::Unknown,
        }
    }
}

/// How the file accesses of a task program ended, for the observation report of
/// `kizz run --output`: each path with its access kinds, and each kind with how
/// the operations that made it ended, before the errors are named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessOutcomes {
    /// How the accesses of each kind to each path ended.
    noted: BTreeMap<AbsolutePath, BTreeMap<AccessKind, BTreeSet<Noted>>>,
}

impl AccessOutcomes {
    /// No accesses.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Note that an operation touched `path` in the way `kind` names, and failed
    /// with `error`, or succeeded when it is `None`.
    pub fn note(
        &mut self,
        path: AbsolutePath,
        kind: AccessKind,
        error: Option<&io::Error>,
    ) {
        self.noted
            .entry(path)
            .or_default()
            .entry(kind)
            .or_default()
            .insert(Noted::of(error));
    }

    /// Add every access of `other`.
    pub fn merge(
        &mut self,
        other: Self,
    ) {
        for (path, kinds) in other.noted {
            let known = self.noted.entry(path).or_default();
            for (kind, outcomes) in kinds {
                known.entry(kind).or_default().extend(outcomes);
            }
        }
    }

    /// Whether no access was noted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.noted.is_empty()
    }

    /// The accesses as observations: `ok`, the name that `error_name` gives the
    /// number of an error, such as the tracer's error-name query, or `unknown` for
    /// an error without a number.
    #[must_use]
    pub fn observations(
        &self,
        error_name: impl Fn(i32) -> String,
    ) -> Observations {
        let mut observations = Observations::new();
        for (path, kinds) in &self.noted {
            for (kind, outcomes) in kinds {
                for noted in outcomes {
                    observations.record(path.clone(), *kind, noted.outcome(&error_name));
                }
            }
        }
        observations
    }
}

/// The file operations of one task: paths resolve against the task directory, and
/// every access is recorded, with every file a write changed.
pub struct Files<'a> {
    /// The task directory.
    dir: &'a AbsolutePath,
    /// The task's accesses.
    accesses: &'a mut Accesses,
    /// The files the task's writes changed.
    changes: &'a mut FileChanges,
    /// How each access ended, when the run notes it for a report.
    outcomes: Option<&'a mut AccessOutcomes>,
    /// The preload file of the directory where kizz runs, which kizz owns and no
    /// operation writes, when the caller named it.
    owned: Option<&'a AbsolutePath>,
}

impl<'a> Files<'a> {
    /// The file operations of the task in `dir`, recording into `accesses` and,
    /// for writes that change a file, into `changes`.
    pub const fn new(
        dir: &'a AbsolutePath,
        accesses: &'a mut Accesses,
        changes: &'a mut FileChanges,
    ) -> Self {
        Self {
            dir,
            accesses,
            changes,
            outcomes: None,
            owned: None,
        }
    }

    /// The file operations, which also note how each access ended into `outcomes`
    /// when it is `Some`, for the observation report of `kizz run --output`.
    #[must_use]
    pub fn noting(
        mut self,
        outcomes: Option<&'a mut AccessOutcomes>,
    ) -> Self {
        self.outcomes = outcomes;
        self
    }

    /// The file operations, which refuse to write, create or remove `owned`, the
    /// preload file of the directory where kizz runs, when it is `Some`: kizz owns
    /// that file ("Never a dependency" in the architecture). Each such operation
    /// fails with [`FileError::KizzOwned`] before it touches anything.
    #[must_use]
    pub const fn owning(
        mut self,
        owned: Option<&'a AbsolutePath>,
    ) -> Self {
        self.owned = owned;
        self
    }

    /// Fail with [`FileError::KizzOwned`] when writing `path` would write the file
    /// that kizz owns, following a final symbolic link when `follow` is set.
    fn refuse_owned(
        &self,
        path: &AbsolutePath,
        follow: bool,
    ) -> Result<(), FileError> {
        match self.owned {
            Some(owned) if writes_owned(path.as_path(), owned, follow) => {
                Err(FileError::KizzOwned { path: path.clone() })
            },
            _ => Ok(()),
        }
    }

    /// Fail with [`FileError::KizzOwned`] when `path`, followed through a final
    /// symbolic link, is the file that kizz owns, without touching anything. A
    /// `fetch()` checks its destination with this before it fetches, so it fails
    /// online and offline alike.
    ///
    /// # Errors
    ///
    /// Returns [`FileError::KizzOwned`] when `path` is the owned file.
    pub fn refuse_owned_destination(
        &self,
        path: &AbsolutePath,
    ) -> Result<(), FileError> {
        self.refuse_owned(path, true)
    }

    /// Record that an operation touched `path` in the way `kind` names, and note
    /// that it failed with `error`, or succeeded when it is `None`, when the
    /// outcomes are noted.
    fn record(
        &mut self,
        path: AbsolutePath,
        kind: AccessKind,
        error: Option<&io::Error>,
    ) {
        if let Some(outcomes) = &mut self.outcomes {
            outcomes.note(path.clone(), kind, error);
        }
        self.accesses.record(path, kind);
    }

    /// The absolute path of `path`, relative to the task directory unless absolute.
    #[must_use]
    pub fn resolve(
        &self,
        path: &str,
    ) -> AbsolutePath {
        self.dir.join(path)
    }

    /// Read the bytes of the file at `path`, or `None` when it is missing; the
    /// file is recorded as read, or probed when missing.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file exists but cannot be read.
    pub fn read_bytes_if_present(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<Option<Vec<u8>>, FileError> {
        match fs::read(path) {
            Ok(bytes) => {
                self.record(path.clone(), AccessKind::Read, None);
                Ok(Some(bytes))
            },
            Err(error) if is_missing(&error) => {
                self.record(path.clone(), AccessKind::Probe, Some(&error));
                Ok(None)
            },
            Err(error) => {
                self.record(path.clone(), AccessKind::Read, Some(&error));
                Err(FileError::io("cannot read", path.clone(), error))
            },
        }
    }

    /// The SHA-256 hash of the file at `path`, read in parts of [`COPY_BUFFER`]
    /// bytes, or `None` when it is missing; the file is recorded as read, or probed
    /// when missing.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file exists but cannot be read.
    pub fn sha256_if_present(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<Option<[u8; 32]>, FileError> {
        let hashed = fs::File::open(path).and_then(|file| {
            let mut hasher = Sha256Writer(Sha256::new());
            copy_in_parts(file, &mut hasher)?;
            Ok(hasher.0.finalize().into())
        });
        match hashed {
            Ok(hash) => {
                self.record(path.clone(), AccessKind::Read, None);
                Ok(Some(hash))
            },
            Err(error) if is_missing(&error) => {
                self.record(path.clone(), AccessKind::Probe, Some(&error));
                Ok(None)
            },
            Err(error) => {
                self.record(path.clone(), AccessKind::Read, Some(&error));
                Err(FileError::io("cannot read", path.clone(), error))
            },
        }
    }

    /// Read the bytes of the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file is missing or cannot be read.
    pub fn read_bytes(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<Vec<u8>, FileError> {
        self.read_bytes_if_present(path)?.ok_or_else(|| {
            FileError::io(
                "cannot read",
                path.clone(),
                io::Error::from(ErrorKind::NotFound),
            )
        })
    }

    /// Read the file at `path` as text, with bytes that are not valid UTF-8
    /// replaced.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file is missing or cannot be read.
    pub fn read_text(
        &mut self,
        path: &str,
    ) -> Result<String, FileError> {
        let path = self.resolve(path);
        let bytes = self.read_bytes(&path)?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        })
    }

    /// Write `content` to the file at `path`, creating parent directories, unless
    /// the file already holds exactly `content`. Returns whether the file was
    /// written; a written file is noted as changed, unless it is a device, whose
    /// write is no output (see [`crate::observe::is_device_state`]). A write that
    /// leaves the file as it was succeeds; each parent directory it created has the
    /// outcome of creating them.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when a directory cannot be created or the file cannot
    /// be written, and [`FileError::KizzOwned`], before anything is written, when
    /// the file is the one that kizz owns ([`Files::owning`]).
    pub fn write_bytes(
        &mut self,
        path: &str,
        content: &[u8],
    ) -> Result<bool, FileError> {
        let path = self.resolve(path);
        self.refuse_owned(&path, true)?;
        if fs::read(&path).is_ok_and(|existing| existing == content) {
            self.record(path, AccessKind::Write, None);
            return Ok(false);
        }
        self.create_parents(&path)?;
        let written = fs::write(&path, content);
        self.record(path.clone(), AccessKind::Write, written.as_ref().err());
        written.map_err(|error| FileError::io("cannot write", path.clone(), error))?;
        if is_device(path.as_path()) {
            return Ok(true);
        }
        self.changes.record(path, now_nanos());
        Ok(true)
    }

    /// Create the missing parent directories of `path`, recording a write of each,
    /// with the outcome of creating them; when that fails, `path` is recorded as
    /// written with the error.
    fn create_parents(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<(), FileError> {
        let Some(parent) = path.as_path().parent() else {
            return Ok(());
        };
        let missing: Vec<AbsolutePath> = parent
            .ancestors()
            .take_while(|dir| fs::symlink_metadata(dir).is_err())
            .filter_map(|dir| AbsolutePath::new(dir).ok())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for dir in &missing {
            self.refuse_owned(dir, false)?;
        }
        let created = fs::create_dir_all(parent);
        for dir in missing {
            self.record(dir, AccessKind::Write, created.as_ref().err());
        }
        if let Err(error) = created {
            self.record(path.clone(), AccessKind::Write, Some(&error));
            return Err(FileError::io(
                "cannot create the parent directories of",
                path.clone(),
                error,
            ));
        }
        Ok(())
    }

    /// Create the directory `dir` and its missing parents, recording a write of each
    /// directory it created, and return them, outermost first.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when a directory cannot be created.
    pub fn create_dir_all(
        &mut self,
        dir: &AbsolutePath,
    ) -> Result<Vec<AbsolutePath>, FileError> {
        let mut missing: Vec<AbsolutePath> = dir
            .as_path()
            .ancestors()
            .take_while(|ancestor| fs::symlink_metadata(ancestor).is_err())
            .filter_map(|ancestor| AbsolutePath::new(ancestor).ok())
            .collect();
        if missing.is_empty() {
            return Ok(missing);
        }
        for created_dir in &missing {
            self.refuse_owned(created_dir, false)?;
        }
        let created = fs::create_dir_all(dir);
        for created_dir in &missing {
            self.record(
                created_dir.clone(),
                AccessKind::Write,
                created.as_ref().err(),
            );
        }
        created
            .map_err(|error| FileError::io("cannot create the directory", dir.clone(), error))?;
        missing.reverse();
        Ok(missing)
    }

    /// Remove the file or symbolic link at `path`, which is a change: a `write` of
    /// `path` is recorded, and the removal is noted as a change. A path that is
    /// already missing is not a change. Returns whether something was removed.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file cannot be removed.
    pub fn remove_file(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<bool, FileError> {
        self.refuse_owned(path, false)?;
        match fs::remove_file(path) {
            Ok(()) => {
                self.record(path.clone(), AccessKind::Write, None);
                self.changes.record(path.clone(), now_nanos());
                Ok(true)
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => {
                self.record(path.clone(), AccessKind::Write, Some(&error));
                Err(FileError::io("cannot remove", path.clone(), error))
            },
        }
    }

    /// Remove the directory `dir` when it is empty, recording a `write` of it.
    /// Returns whether it was removed; a directory that holds something, or that is
    /// missing, is left alone and not recorded.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the directory cannot be removed for another
    /// reason.
    pub fn remove_empty_dir(
        &mut self,
        dir: &AbsolutePath,
    ) -> Result<bool, FileError> {
        self.refuse_owned(dir, false)?;
        match fs::remove_dir(dir) {
            Ok(()) => {
                self.record(dir.clone(), AccessKind::Write, None);
                Ok(true)
            },
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty | ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            },
            Err(error) => {
                self.record(dir.clone(), AccessKind::Write, Some(&error));
                Err(FileError::io(
                    "cannot remove the directory",
                    dir.clone(),
                    error,
                ))
            },
        }
    }

    /// Write the file of the fetch store `stored` to `path`, with the rules of
    /// [`Files::write_bytes`]: unless the file already holds its content, compared
    /// by size and BLAKE3 hash while the file is read in parts, the content that
    /// `open` gives is copied in parts of [`COPY_BUFFER`] bytes into a new file
    /// beside `path`, which is renamed over it; parent directories are created and
    /// recorded, a `write` of `path` is recorded either way, and a written file is
    /// noted as changed. The executable bit of `stored` is applied: a file that holds
    /// the content with the other bit gets the bit, which is a change too. Returns
    /// whether the file changed. `open` is called only when the content is copied.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when a directory cannot be created, or the content
    /// cannot be read, copied, or renamed into place; `path` is then as it was.
    pub fn write_stored<R: Read>(
        &mut self,
        path: &AbsolutePath,
        stored: &StoredFile,
        open: impl FnOnce() -> io::Result<R>,
    ) -> Result<bool, FileError> {
        self.refuse_owned(path, true)?;
        match holds(path.as_path(), stored) {
            Holds::Same => {
                self.record(path.clone(), AccessKind::Write, None);
                return Ok(false);
            },
            Holds::OtherMode => {
                let changed = fs::metadata(path).and_then(|metadata| {
                    let mode = with_executable(metadata.permissions().mode(), stored.executable);
                    fs::set_permissions(path, fs::Permissions::from_mode(mode))
                });
                self.record(path.clone(), AccessKind::Write, changed.as_ref().err());
                changed.map_err(|error| {
                    FileError::io("cannot change the mode of", path.clone(), error)
                })?;
                self.changes.record(path.clone(), now_nanos());
                return Ok(true);
            },
            Holds::Other => {},
        }
        self.create_parents(path)?;
        let written = copy_into(path.as_path(), stored, open);
        self.record(path.clone(), AccessKind::Write, written.as_ref().err());
        written.map_err(|error| FileError::io("cannot write", path.clone(), error))?;
        self.changes.record(path.clone(), now_nanos());
        Ok(true)
    }

    /// Read the file at `path` as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file is missing, cannot be read, or is not
    /// valid JSON.
    pub fn read_json(
        &mut self,
        path: &str,
    ) -> Result<serde_json::Value, FileError> {
        let path = self.resolve(path);
        let bytes = self.read_bytes(&path)?;
        serde_json::from_slice(&bytes).map_err(|source| FileError::InvalidJson { path, source })
    }

    /// Write `value` to the file at `path` as stable JSON with `indent` spaces per
    /// level and a trailing newline, unless the file already holds exactly that
    /// text. Returns whether the file was written.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the file cannot be written.
    pub fn write_json(
        &mut self,
        path: &str,
        value: &serde_json::Value,
        indent: usize,
    ) -> Result<bool, FileError> {
        let text = stable_json(value, indent).map_err(|error| {
            FileError::NotJson {
                path: self.resolve(path),
                message: error.to_string(),
            }
        })?;
        self.write_bytes(path, text.as_bytes())
    }

    /// Whether `path` exists, following symbolic links; the path is recorded as
    /// probed.
    pub fn exists(
        &mut self,
        path: &str,
    ) -> bool {
        let path = self.resolve(path);
        let found = fs::metadata(&path);
        self.record(path, AccessKind::Probe, found.as_ref().err());
        found.is_ok()
    }

    /// Whether `path`, following symbolic links, is a regular file that may be
    /// executed: one with an execute bit on Unix, any regular file elsewhere; the
    /// path is recorded as probed. A missing path, a directory and a dangling link
    /// are not.
    pub fn executable(
        &mut self,
        path: &str,
    ) -> bool {
        let path = self.resolve(path);
        let found = fs::metadata(&path);
        self.record(path, AccessKind::Probe, found.as_ref().err());
        found.is_ok_and(|metadata| metadata.is_file() && has_execute_bit(&metadata))
    }

    /// The names of the entries of the directory at `path`, sorted, with bytes
    /// that are not valid UTF-8 replaced.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the directory is missing or cannot be read.
    pub fn list(
        &mut self,
        path: &str,
    ) -> Result<Vec<String>, FileError> {
        let path = self.resolve(path);
        self.list_dir(&path)?
            .ok_or_else(|| FileError::io("cannot list", path, io::Error::from(ErrorKind::NotFound)))
            .map(|entries| entries.into_iter().map(|(name, _)| name).collect())
    }

    /// The sorted entries of the directory at `path`, each with whether it is a
    /// directory, following symbolic links; `None` when the directory is missing.
    fn list_dir(
        &mut self,
        path: &AbsolutePath,
    ) -> Result<Option<Vec<(String, bool)>>, FileError> {
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if is_missing(&error) => {
                self.record(path.clone(), AccessKind::Probe, Some(&error));
                return Ok(None);
            },
            Err(error) => {
                self.record(path.clone(), AccessKind::List, Some(&error));
                return Err(FileError::io("cannot list", path.clone(), error));
            },
        };
        self.record(path.clone(), AccessKind::List, None);
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| FileError::io("cannot list", path.clone(), error))?;
            let is_dir = fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir());
            names.push((entry.file_name().to_string_lossy().into_owned(), is_dir));
        }
        names.sort();
        Ok(Some(names))
    }

    /// The paths that match the glob `pattern`, sorted.
    ///
    /// The pattern is split at its first component with a glob character: the
    /// components before it name the directory the search starts in, relative to
    /// the task directory unless absolute, and the rest is matched against paths
    /// below it. `*`, `?`, `[...]`, and `{a,b}` stay within one component, and `**`
    /// matches any number of components. Names that start with `.` match like any
    /// other. Each match is the starting directory as written, joined with the
    /// matching path. Every directory read is recorded as listed, and a missing one
    /// as probed; a pattern without glob characters probes its one path.
    ///
    /// # Errors
    ///
    /// Returns [`FileError`] when the pattern is not valid or a directory cannot be
    /// read.
    pub fn glob(
        &mut self,
        pattern: &str,
    ) -> Result<Vec<String>, FileError> {
        let invalid = |message: String| {
            FileError::Pattern {
                pattern: pattern.to_owned(),
                message,
            }
        };
        if pattern.is_empty() {
            return Err(invalid("the pattern is empty".to_owned()));
        }
        let components: Vec<&str> = pattern.split('/').collect();
        let split = components
            .iter()
            .position(|component| component.contains(['*', '?', '[', ']', '{', '}', '\\']))
            .unwrap_or(components.len());
        // `split` is at most the number of components, and `get` turns an index past
        // the end into empty parts, where `split_at` would panic.
        let literal = components.get(..split).unwrap_or_default();
        let globbed = components.get(split..).unwrap_or_default();
        let joined = literal.join("/");
        let start = if joined.is_empty() && pattern.starts_with('/') {
            "/".to_owned()
        } else {
            joined
        };
        if globbed.is_empty() {
            return Ok(if self.exists(pattern) {
                vec![pattern.to_owned()]
            } else {
                Vec::new()
            });
        }
        let rest = globbed.join("/");
        let matcher = GlobBuilder::new(&rest)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map_err(|error| invalid(error.kind().to_string()))?
            .compile_matcher();
        let depth = if rest.contains("**") {
            None
        } else {
            Some(globbed.len())
        };
        let mut search = GlobSearch {
            matcher,
            depth,
            found: Vec::new(),
            visiting: BTreeSet::new(),
        };
        let base = self.resolve(if start.is_empty() { "." } else { &start });
        self.glob_dir(&mut search, &base, Path::new(""), 1)?;
        let start = Path::new(&start);
        let mut found: Vec<String> = search
            .found
            .iter()
            .map(|relative| start.join(relative).to_string_lossy().into_owned())
            .collect();
        found.sort();
        Ok(found)
    }

    /// Search the directory `dir`, at `relative` below the starting directory and
    /// `level` components deep, for matches of `search`.
    fn glob_dir(
        &mut self,
        search: &mut GlobSearch,
        dir: &AbsolutePath,
        relative: &Path,
        level: usize,
    ) -> Result<(), FileError> {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.as_path().to_path_buf());
        if !search.visiting.insert(canonical.clone()) {
            return Ok(());
        }
        let Some(entries) = self.list_dir(dir)? else {
            return Ok(());
        };
        for (name, is_dir) in entries {
            let path = relative.join(&name);
            if search.matcher.is_match(&path) {
                search.found.push(path.clone());
            }
            if is_dir && search.depth.is_none_or(|depth| level < depth) {
                let next = level.saturating_add(1);
                self.glob_dir(search, &dir.join(&name), &path, next)?;
            }
        }
        search.visiting.remove(&canonical);
        Ok(())
    }
}

/// The state of one `fs.glob` search.
struct GlobSearch {
    /// Matches paths below the starting directory.
    matcher: GlobMatcher,
    /// How many components deep a match can be, or `None` for any depth.
    depth: Option<usize>,
    /// The matching paths, relative to the starting directory.
    found: Vec<PathBuf>,
    /// The canonical paths of the directories being searched, outermost first, so
    /// a symbolic link back to one of them is not followed again.
    visiting: BTreeSet<PathBuf>,
}

/// `value` as stable JSON: object keys sorted by their UTF-8 bytes, each element
/// and member on its own line indented by `indent` spaces per level, `": "`
/// between a key and its value, empty arrays and objects as `[]` and `{}`, and a
/// trailing newline.
///
/// # Errors
///
/// Returns [`serde_json::Error`] when a value cannot be written, or when the
/// indentation of a line cannot be allocated, such as for an indent too large for
/// memory, where `str::repeat` would panic.
pub fn stable_json(
    value: &serde_json::Value,
    indent: usize,
) -> Result<String, serde_json::Error> {
    let mut text = String::new();
    write_json_value(&mut text, value, &repeated(" ", indent)?, 0)?;
    text.push('\n');
    Ok(text)
}

/// `unit` repeated `count` times, or an error when its length cannot be
/// allocated: the length is reserved first with `String::try_reserve_exact`, which
/// returns an error where `str::repeat` panics, so the pushes that follow fit.
///
/// # Errors
///
/// Returns [`serde_json::Error`] when the length overflows or cannot be allocated.
fn repeated(
    unit: &str,
    count: usize,
) -> Result<String, serde_json::Error> {
    let mut text = String::new();
    text.try_reserve_exact(unit.len().saturating_mul(count))
        .map_err(|error| {
            serde_json::Error::custom(format_args!(
                "cannot indent by {count} times {} bytes: {error}",
                unit.len()
            ))
        })?;
    for _ in 0..count {
        text.push_str(unit);
    }
    Ok(text)
}

/// Append `value`, nested `level` deep, to `text` as stable JSON.
fn write_json_value(
    text: &mut String,
    value: &serde_json::Value,
    indent: &str,
    level: usize,
) -> Result<(), serde_json::Error> {
    let inner = level.saturating_add(1);
    match value {
        serde_json::Value::Array(items) if !items.is_empty() => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                text.push_str(if index == 0 { "\n" } else { ",\n" });
                text.push_str(&repeated(indent, inner)?);
                write_json_value(text, item, indent, inner)?;
            }
            text.push('\n');
            text.push_str(&repeated(indent, level)?);
            text.push(']');
        },
        serde_json::Value::Object(map) if !map.is_empty() => {
            let mut members: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            members.sort_by(|a, b| a.0.cmp(b.0));
            text.push('{');
            for (index, (key, member)) in members.into_iter().enumerate() {
                text.push_str(if index == 0 { "\n" } else { ",\n" });
                text.push_str(&repeated(indent, inner)?);
                text.push_str(&serde_json::to_string(key)?);
                text.push_str(": ");
                write_json_value(text, member, indent, inner)?;
            }
            text.push('\n');
            text.push_str(&repeated(indent, level)?);
            text.push('}');
        },
        other => text.push_str(&serde_json::to_string(other)?),
    }
    Ok(())
}

/// Unit tests for the file operations.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        io::{self, Read},
        os::unix::fs::PermissionsExt as _,
        path::Path,
    };

    use kizz_trace::{AbsolutePath, AccessKind, Accesses};
    use serde_json::json;

    use super::{
        AccessOutcomes, COPY_BUFFER, FileChanges, FileError, Files, StoredFile, repeated,
        stable_json,
    };

    /// The stored form of `content`, executable or not.
    fn stored(
        content: &[u8],
        executable: bool,
    ) -> StoredFile {
        StoredFile {
            size: u64::try_from(content.len()).unwrap(),
            blake3: *blake3::hash(content).as_bytes(),
            executable,
        }
    }

    /// A reader of `content` that notes the largest buffer it was asked to fill in
    /// `largest`, and fails once `fail_after` bytes were read, if given.
    struct PartReader<'c> {
        /// The content and how much of it was read.
        content: io::Cursor<Vec<u8>>,
        /// The largest buffer asked for so far.
        largest: &'c Cell<usize>,
        /// Fail once this many bytes were read.
        fail_after: Option<u64>,
    }

    impl Read for PartReader<'_> {
        fn read(
            &mut self,
            buffer: &mut [u8],
        ) -> io::Result<usize> {
            self.largest.set(self.largest.get().max(buffer.len()));
            if self
                .fail_after
                .is_some_and(|after| self.content.position() >= after)
            {
                return Err(io::Error::other("the store went away"));
            }
            self.content.read(buffer)
        }
    }

    /// A stored file is written with its parents, recorded and noted as changed; a
    /// destination that holds it is not touched and its content is never read from
    /// the store; an edited or deleted destination is written again; and the
    /// executable bit is applied, alone when only the bit differs.
    #[test]
    fn stored_files_are_written_only_when_the_destination_differs() {
        let root = tempfile::tempdir().unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let path = dir.join("a/b/tool");
        let content = b"#!/bin/sh\necho hi\n";
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        let open = || io::Result::Ok(io::Cursor::new(content.to_vec()));
        let never = || -> io::Result<io::Cursor<Vec<u8>>> { panic!("the store was read") };

        assert!(
            files
                .write_stored(&path, &stored(content, true), open)
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o100, 0o100, "{mode:o}");
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            !files
                .write_stored(&path, &stored(content, true), never)
                .unwrap()
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), written);

        assert!(
            files
                .write_stored(&path, &stored(content, false), never)
                .unwrap()
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0, "{mode:o}");

        fs::write(&path, "edited").unwrap();
        assert!(
            files
                .write_stored(&path, &stored(content, false), open)
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        fs::remove_file(&path).unwrap();
        assert!(
            files
                .write_stored(&path, &stored(content, false), open)
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        assert_eq!(shown(root.path(), &accesses), [
            ("a".to_owned(), "write".to_owned()),
            ("a/b".to_owned(), "write".to_owned()),
            ("a/b/tool".to_owned(), "write".to_owned()),
        ]);
        assert_eq!(changes.paths(), [path]);
        assert_eq!(fs::read_dir(root.path().join("a/b")).unwrap().count(), 1);
    }

    /// A file larger than the copy buffer goes through a reader in parts of at
    /// most [`COPY_BUFFER`] bytes, so memory stays bounded; a reader that fails
    /// part way leaves the destination as it was and no temporary file behind.
    #[test]
    fn a_large_stored_file_is_copied_in_bounded_parts() {
        let root = tempfile::tempdir().unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let path = dir.join("big.bin");
        let content: Vec<u8> = (0..=u8::MAX)
            .cycle()
            .take(COPY_BUFFER.saturating_mul(5).saturating_add(7))
            .collect();
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        let largest = Cell::new(0);
        let open = |fail_after: Option<u64>| {
            let largest = &largest;
            let content = content.clone();
            move || {
                io::Result::Ok(PartReader {
                    content: io::Cursor::new(content),
                    largest,
                    fail_after,
                })
            }
        };
        fs::write(&path, "old").unwrap();
        let half = u64::try_from(COPY_BUFFER).unwrap().saturating_mul(2);
        let error = files
            .write_stored(&path, &stored(&content, false), open(Some(half)))
            .unwrap_err();
        assert!(error.to_string().contains("the store went away"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);

        assert!(
            files
                .write_stored(&path, &stored(&content, false), open(None))
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        assert!(largest.get() > 0);
        assert!(largest.get() <= COPY_BUFFER, "{}", largest.get());
    }

    /// A destination that is a symbolic link is written through the link, as
    /// `fs.write` writes: the link stays, its target (also through a chain of links
    /// and a relative link) gets the content, and no temporary file is left beside
    /// either; a dangling link whose target can be created gets it, and one whose
    /// target's directory is missing fails, as `fs.write` does.
    #[test]
    fn a_stored_file_is_written_through_a_symbolic_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        fs::create_dir(root.path().join("real")).unwrap();
        fs::write(root.path().join("real/target.txt"), "old").unwrap();
        std::os::unix::fs::symlink("real/target.txt", root.path().join("middle")).unwrap();
        std::os::unix::fs::symlink("middle", root.path().join("link")).unwrap();
        std::os::unix::fs::symlink("real/new.txt", root.path().join("dangling")).unwrap();
        std::os::unix::fs::symlink("gone/new.txt", root.path().join("broken")).unwrap();
        let content = b"fetched";
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        let open = || io::Result::Ok(io::Cursor::new(content.to_vec()));

        assert!(
            files
                .write_stored(&dir.join("link"), &stored(content, false), open)
                .unwrap()
        );
        assert!(
            fs::symlink_metadata(root.path().join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(root.path().join("real/target.txt")).unwrap(),
            content
        );
        assert_eq!(fs::read_dir(root.path().join("real")).unwrap().count(), 1);

        assert!(
            files
                .write_stored(&dir.join("dangling"), &stored(content, false), open)
                .unwrap()
        );
        assert_eq!(fs::read(root.path().join("real/new.txt")).unwrap(), content);

        let error = files
            .write_stored(&dir.join("broken"), &stored(content, false), open)
            .unwrap_err();
        assert!(error.to_string().contains("broken"), "{error}");
        assert!(!root.path().join("gone").exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 5);
    }

    /// The observations of `outcomes`, with `ENOENT` for the error number 2, as
    /// `(path relative to root, "KIND OUTCOMES; ...")` pairs.
    fn noted(
        root: &Path,
        outcomes: &AccessOutcomes,
    ) -> Vec<(String, String)> {
        let names = |errno: i32| {
            if errno == 2 {
                "ENOENT".to_owned()
            } else {
                format!("errno {errno}")
            }
        };
        outcomes
            .observations(names)
            .iter()
            .map(|(path, kinds)| {
                let relative = path.as_path().strip_prefix(root).unwrap_or(path.as_path());
                let kinds: Vec<String> = kinds
                    .iter()
                    .map(|(kind, outcomes)| {
                        let outcomes: Vec<String> =
                            outcomes.iter().map(ToString::to_string).collect();
                        format!("{} {}", kind.name(), outcomes.join(","))
                    })
                    .collect();
                (relative.display().to_string(), kinds.join("; "))
            })
            .collect()
    }

    /// With noting, each access has its outcome: a read, a listing and the writes
    /// that succeed are `ok`, whether a write changes the file or not and for the
    /// parent it creates; a missing file's probe, a missing path's existence check
    /// and a missing directory's probe carry the system's error, `ENOENT`; and the
    /// noted paths and kinds are exactly the recorded accesses.
    #[test]
    fn noted_accesses_carry_their_outcomes() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("in.txt"), "in").unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        fs::write(root.path().join("sub/a.txt"), "a").unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut outcomes = AccessOutcomes::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes).noting(Some(&mut outcomes));
        assert_eq!(files.read_text("in.txt").unwrap(), "in");
        assert!(files.read_text("missing.txt").is_err());
        assert!(!files.exists("gone"));
        assert!(files.list("nowhere").is_err());
        assert_eq!(files.list("sub").unwrap(), ["a.txt"]);
        assert!(files.write_bytes("out/new.txt", b"new").unwrap());
        assert!(!files.write_bytes("in.txt", b"in").unwrap());
        assert_eq!(noted(root.path(), &outcomes), [
            ("gone".to_owned(), "probe ENOENT".to_owned()),
            ("in.txt".to_owned(), "read ok; write ok".to_owned()),
            ("missing.txt".to_owned(), "probe ENOENT".to_owned()),
            ("nowhere".to_owned(), "probe ENOENT".to_owned()),
            ("out".to_owned(), "write ok".to_owned()),
            ("out/new.txt".to_owned(), "write ok".to_owned()),
            ("sub".to_owned(), "list ok".to_owned()),
        ]);
        assert_eq!(
            outcomes.observations(|errno| errno.to_string()).accesses(),
            accesses
        );
    }

    /// An error without a number is `unknown`; merging keeps every outcome of a
    /// kind once; and nothing noted is empty.
    #[test]
    fn outcomes_merge_and_name_errors_without_numbers_unknown() {
        let path = AbsolutePath::new("/w/f").unwrap();
        let mut outcomes = AccessOutcomes::new();
        assert!(outcomes.is_empty());
        outcomes.note(path.clone(), AccessKind::Read, None);
        let mut other = AccessOutcomes::new();
        other.note(
            path.clone(),
            AccessKind::Read,
            Some(&io::Error::other("no number")),
        );
        other.note(path.clone(), AccessKind::Read, None);
        other.note(
            path,
            AccessKind::Probe,
            Some(&io::Error::from_raw_os_error(13)),
        );
        outcomes.merge(other);
        assert!(!outcomes.is_empty());
        assert_eq!(noted(Path::new("/w"), &outcomes), [(
            "f".to_owned(),
            "read ok,unknown; probe errno 13".to_owned()
        )]);
    }

    /// The accesses as `(path relative to root, kinds)` pairs.
    fn shown(
        root: &Path,
        accesses: &Accesses,
    ) -> Vec<(String, String)> {
        accesses
            .iter()
            .map(|(path, kinds)| {
                let relative = path.as_path().strip_prefix(root).unwrap_or(path.as_path());
                (relative.display().to_string(), kinds.to_string())
            })
            .collect()
    }

    /// Make `link` a symbolic link to the directory `target`.
    #[cfg(unix)]
    fn link_dir(
        target: &Path,
        link: &Path,
    ) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    /// Make `link` a symbolic link to the directory `target`.
    #[cfg(windows)]
    fn link_dir(
        target: &Path,
        link: &Path,
    ) -> io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    /// Stable JSON sorts keys at every level, indents, and ends with a newline.
    #[test]
    fn stable_json_sorts_keys_and_ends_with_a_newline() {
        let value = json!({"b": [1, {"z": true, "a": null}], "a": "x", "B": 2.5, "e": {}, "l": []});
        assert_eq!(
            stable_json(&value, 2).unwrap(),
            "{\n  \"B\": 2.5,\n  \"a\": \"x\",\n  \"b\": [\n    1,\n    {\n      \"a\": null,\n      \
             \"z\": true\n    }\n  ],\n  \"e\": {},\n  \"l\": []\n}\n"
        );
        assert_eq!(
            stable_json(&json!({"k": [1]}), 4).unwrap(),
            "{\n    \"k\": [\n        1\n    ]\n}\n"
        );
        assert_eq!(
            stable_json(&json!({"k": [1]}), 0).unwrap(),
            "{\n\"k\": [\n1\n]\n}\n"
        );
        assert_eq!(stable_json(&json!("s"), 2).unwrap(), "\"s\"\n");
    }

    /// An indentation whose length cannot be reserved is an error of the write,
    /// where `str::repeat` would panic: a count of `usize::MAX` overflows the
    /// largest length a `String` can reserve, so the reservation fails at once,
    /// without allocating, for one byte and, through the saturating product, for
    /// two bytes per level; a length that fits is built in full.
    #[test]
    fn an_indentation_that_cannot_be_reserved_is_an_error() {
        let error = stable_json(&json!({"k": [1]}), usize::MAX).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with(&format!("cannot indent by {} times 1 bytes: ", usize::MAX)),
            "{error}"
        );
        let error = repeated("  ", usize::MAX).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with(&format!("cannot indent by {} times 2 bytes: ", usize::MAX)),
            "{error}"
        );
        assert_eq!(repeated("ab ", 2).unwrap(), "ab ab ");
        assert_eq!(repeated("ab", 0).unwrap(), "");
    }

    /// A write creates parent directories and records them, and a write with
    /// unchanged content does not touch the file; only the writes that changed the
    /// file are changes, noted once, in order.
    #[test]
    fn writes_create_parents_and_skip_unchanged_content() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("same.txt"), "same").unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        assert!(files.write_bytes("a/b/c.txt", b"one").unwrap());
        assert!(!files.write_bytes("a/b/c.txt", b"one").unwrap());
        assert!(!files.write_bytes("same.txt", b"same").unwrap());
        assert!(files.write_bytes("d.txt", b"d").unwrap());
        assert!(files.write_bytes("a/b/c.txt", b"two").unwrap());
        assert_eq!(fs::read(root.path().join("a/b/c.txt")).unwrap(), b"two");
        assert_eq!(shown(root.path(), &accesses), [
            ("a".to_owned(), "write".to_owned()),
            ("a/b".to_owned(), "write".to_owned()),
            ("a/b/c.txt".to_owned(), "write".to_owned()),
            ("d.txt".to_owned(), "write".to_owned()),
            ("same.txt".to_owned(), "write".to_owned()),
        ]);
        assert_eq!(changes.paths(), [dir.join("a/b/c.txt"), dir.join("d.txt")]);
        let [first, second] = changes.files() else {
            panic!("{changes:?}");
        };
        // The file changed twice keeps its first place and takes its last time.
        assert!(first.at_nanos >= second.at_nanos, "{changes:?}");
    }

    /// Merged changes keep the order of first change, without repeats, and the
    /// later time of a file changed in both.
    #[test]
    fn changes_merge_in_order_without_repeats() {
        let path = |name: &str| AbsolutePath::new(format!("/w/{name}")).unwrap();
        let mut changes = FileChanges::new();
        assert!(changes.is_empty());
        changes.record(path("a"), 5);
        changes.record(path("b"), 6);
        let mut later = FileChanges::new();
        later.record(path("c"), 7);
        later.record(path("a"), 8);
        changes.merge(later);
        assert!(!changes.is_empty());
        assert_eq!(changes.paths(), [path("a"), path("b"), path("c")]);
        let times: Vec<u64> = changes.files().iter().map(|file| file.at_nanos).collect();
        assert_eq!(times, [8, 6, 7]);
    }

    /// Text reads replace bytes that are not valid UTF-8.
    #[test]
    fn text_reads_replace_invalid_utf8() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("bytes"), b"ok \xff end").unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        assert_eq!(
            files.read_text("bytes").unwrap(),
            format!("ok {} end", char::REPLACEMENT_CHARACTER)
        );
    }

    /// Glob patterns split at their first glob component, `*` stays within one
    /// component, `**` crosses any number, and a link back to a searched
    /// directory is not followed again.
    #[test]
    fn glob_patterns() {
        let root = tempfile::tempdir().unwrap();
        for file in [
            "a.txt",
            "b.md",
            ".hidden.txt",
            "src/x.txt",
            "src/deep/y.txt",
            "src/deep/z.md",
        ] {
            let path = root.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        link_dir(&root.path().join("src"), &root.path().join("src/deep/loop")).unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes);
        assert_eq!(files.glob("*.txt").unwrap(), [".hidden.txt", "a.txt"]);
        assert_eq!(files.glob("src/*.txt").unwrap(), ["src/x.txt"]);
        assert_eq!(files.glob("*/*.txt").unwrap(), ["src/x.txt"]);
        assert_eq!(files.glob("src/**/*.txt").unwrap(), [
            "src/deep/y.txt",
            "src/x.txt"
        ]);
        assert_eq!(files.glob("**/loop").unwrap(), ["src/deep/loop"]);
        assert_eq!(files.glob("{a,b}.*").unwrap(), ["a.txt", "b.md"]);
        assert_eq!(files.glob("b.md").unwrap(), ["b.md"]);
        assert_eq!(files.glob("nope/*.txt").unwrap(), Vec::<String>::new());
        let absolute = format!("{}/src/*.txt", root.path().display());
        assert_eq!(files.glob(&absolute).unwrap(), [format!(
            "{}/src/x.txt",
            root.path().display()
        )]);
        assert!(files.glob("[").is_err());
        assert!(files.glob("").is_err());
    }

    /// The entries of `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Every operation that would write, create or remove the file that kizz owns
    /// fails with `KizzOwned` before it touches anything, by every spelling of the
    /// path and through a symbolic link, also when the file already holds the
    /// content; nothing is recorded or changed, and a `.kizz.json` elsewhere is
    /// written normally.
    #[test]
    fn the_owned_file_is_never_written() {
        let root = tempfile::tempdir().unwrap();
        let dir = AbsolutePath::new(root.path()).unwrap();
        let owned = dir.join(".kizz.json");
        fs::create_dir(root.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(".kizz.json", root.path().join("link")).unwrap();
        let absolute = owned.to_string();
        let spellings = [
            ".kizz.json",
            "./.kizz.json",
            "sub/../.kizz.json",
            absolute.as_str(),
            "link",
        ];
        let is_owned = |error: &FileError| matches!(error, FileError::KizzOwned { .. });
        let mut accesses = Accesses::new();
        let mut changes = FileChanges::new();
        let mut files = Files::new(&dir, &mut accesses, &mut changes).owning(Some(&owned));

        for present in [false, true] {
            if present {
                fs::write(owned.as_path(), "{}\n").unwrap();
            }
            let before = entries(root.path());
            for spelling in spellings {
                assert!(is_owned(&files.write_bytes(spelling, b"x").unwrap_err()));
                assert!(is_owned(&files.write_bytes(spelling, b"{}\n").unwrap_err()));
                assert!(is_owned(
                    &files.write_json(spelling, &json!({}), 2).unwrap_err()
                ));
                assert!(is_owned(
                    &files
                        .write_stored(&dir.join(spelling), &stored(b"x", false), || {
                            io::Result::Ok(io::Cursor::new(b"x".to_vec()))
                        })
                        .unwrap_err()
                ));
            }
            assert!(is_owned(&files.remove_file(&owned).unwrap_err()));
            assert!(is_owned(
                &files
                    .remove_file(&dir.join("sub/../.kizz.json"))
                    .unwrap_err()
            ));
            assert_eq!(entries(root.path()), before);
            if present {
                assert_eq!(fs::read(owned.as_path()).unwrap(), b"{}\n");
            }
        }
        fs::remove_file(owned.as_path()).unwrap();
        assert!(is_owned(
            &files.write_bytes(".kizz.json/inner", b"x").unwrap_err()
        ));
        assert!(is_owned(
            &files
                .create_dir_all(&dir.join(".kizz.json/inner"))
                .unwrap_err()
        ));
        fs::create_dir(owned.as_path()).unwrap();
        assert!(is_owned(&files.remove_empty_dir(&owned).unwrap_err()));
        fs::remove_dir(owned.as_path()).unwrap();
        assert_eq!(entries(root.path()), ["link", "sub"]);

        assert!(files.write_bytes("sub/.kizz.json", b"x").unwrap());
        assert!(files.write_json("sub/.kizz.json", &json!({}), 2).unwrap());
        assert!(files.remove_file(&dir.join("sub/.kizz.json")).unwrap());
        assert!(!accesses.iter().any(|(path, _)| path == &owned));
        assert_eq!(changes.paths(), [dir.join("sub/.kizz.json")]);
        let message = FileError::KizzOwned {
            path: owned.clone(),
        }
        .to_string();
        assert!(message.contains(&absolute) && message.contains("kizz owns this file"));
    }
}
