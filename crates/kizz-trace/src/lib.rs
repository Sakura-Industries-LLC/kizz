// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz tracer interface.
//!
//! The build engine does not spawn processes directly or handle Linux system calls.
//! Instead, it describes a command in a [`RunRequest`] (program, arguments,
//! environment, working directory, `stdin`, capture mode, and live echoing). A
//! [`Tracer`] executes the command and returns a [`RunResult`] containing its exit
//! status, raw captured output, every path touched by its process tree with
//! combined [`AccessKinds`], [`FirstReads`] for race detection, unknown system
//! call numbers, observed [`Connection`]s, and any incomplete-trace diagnostics.
//!
//! The first reads hold, for each path whose first read or run of a regular file
//! came before any write of that path in the run, the file's [`FileMetadata`] at
//! that moment, and for such a path that the command then wrote, the file's
//! metadata and content hash at the entry of its first write ([`BeforeWrite`]).
//! The engine compares them with the final state of each path: a file that
//! something else changed while the command ran keeps the result out of the
//! cache, and a file that the command rewrote itself is compared by content.
//!
//! A system call that the tracer does not know is not a reason for an incomplete
//! trace: the tracer reports its number in [`RunResult::unknown_system_calls`], and
//! the engine decides whether such a run is cached.
//!
//! A connection to an IPv4 or IPv6 address, or to a Unix socket by path or abstract
//! name, is an input that the tracer cannot see: the tracer reports it in
//! [`RunResult::connections`], and the engine records it, shows it in `kizz why`
//! and still caches the result. Which Unix sockets a command may connect to is
//! the request's [`RunRequest::sockets`].
//!
//! [`RunRequest::network`] controls which IPv4 and IPv6 network calls a command
//! may make: none ([`NetworkAccess::Deny`]), an explicit allow-list
//! ([`NetworkAccess::Allow`]), or unrestricted ([`NetworkAccess::AllowAll`]),
//! which still records connections. When a call is denied, the tracer blocks it,
//! terminates the command's process tree, and reports a [`NetworkDenial`] in
//! [`RunResult::denial`].
//!
//! A request can also ask, with [`RunRequest::tree`], for the [`ProcessTree`] of the
//! run, which the result then holds besides the combined accesses: each traced
//! process, a thread group whose threads fold into it, with its number, its process
//! ID, the number of the process that created it, the programs it ran and the
//! status it ended with. Each [`Program`] holds what the tracer attributes to it:
//! its [`Observations`], each path with its access kinds and each kind with its
//! [`Outcome`]s, `ok`, the name of an error such as `ENOENT`, or `unknown`, and its
//! connections, unknown system calls and every reason that the trace is incomplete.
//! That path's kinds in the combined accesses match the union across all programs
//! in the tree. Tree collection is disabled by default so regular builds pay no
//! extra overhead, and a failed start attaches the tree to [`TraceError`] only
//! when requested.
//!
//! A request runs in one of two ways. A command of a build runs in a process
//! group of its own, with pipes or `/dev/null` as its standard streams, so its
//! output is captured and a terminal's Ctrl-C reaches only kizz, which interrupts
//! the command exactly once through [`Cancellation`]. A command that keeps the
//! terminal, which a request asks for with [`RunRequest::terminal`], as
//! `kizz execute` does, uses the standard input, output and error of the process
//! that runs the tracer, and stays in that process's process group and session, so
//! a terminal's input and signals reach it as they would without kizz; nothing of
//! its output is captured. In both ways the command starts with an empty signal
//! mask and the default action for `SIGPIPE`, and every other disposition is
//! inherited, except that a command of a build, which kizz interrupts with
//! `SIGINT`, also starts with `SIGINT` at its default action. So a signal that
//! kizz ignores stays ignored in the command, except `SIGINT` in a build.
//!
//! The caller can forward a termination [`Signal`] to a running request with
//! [`Cancellation::forward`], which the tracer delivers once: to the command's first
//! process while it lives, and afterwards to each live process of the tree. A
//! signal sent to the whole process group of a command that keeps the terminal
//! reaches it directly, and once more if the caller forwards it, since the caller
//! cannot tell it from a signal sent to the caller alone.
//!
//! A tracer may not keep a traced process stopped: the Linux tracer resumes a
//! process that a stop signal stopped, because with `PTRACE_TRACEME` it cannot learn
//! when `SIGCONT` would end the stop. A terminal's Ctrl-Z therefore stops kizz
//! itself, which keeps the default action of `SIGTSTP`, `SIGTTIN` and `SIGTTOU`,
//! and each traced process then waits at its next traced system call or signal
//! until kizz goes on; a stop signal sent to one traced process alone does not keep
//! it stopped.
//!
//! Through the same interface, the engine reads what the standard library cannot:
//! the extended attributes of a path, with [`Tracer::extended_attributes`], the
//! [`MachineState`] that a command starts with, with [`Tracer::machine_state`], and
//! the name of an error number, with [`Tracer::error_name`], whose default answer
//! is `errno` and the number, [`unnamed_error`].
//!
//! Version 1 has one tracer, for Linux, in `kizz_trace_linux`; tests of the engine
//! implement [`Tracer`] with a fake, which notes first reads with
//! [`FirstReads::note_at`] as it reads or runs files, and the state before a write
//! with [`FirstReads::note_before_write_at`] as it writes them, as the Linux tracer
//! does,
//! answers the attribute query from attributes that the test sets and the machine
//! query with a state that the test scripts, and builds the tree of one process
//! that a request asks for with [`ProcessTree::of_request`]. A fake whose run a
//! test builds an observation report from builds the tree of each of its results
//! with [`ProcessTree::of_run`] instead, which also puts the run's reason, unknown
//! system calls and connections on the one program, as the Linux tracer puts them
//! on the program that made them, so the report says what the run reported.
//! Nothing in the engine changes when the tracer does.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map},
    ffi::OsString,
    fmt, fs,
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    ops::{BitOr, BitOrAssign},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

/// One way a command touched a path.
///
/// A path touched in several ways has every one of them recorded, combined in
/// [`AccessKinds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AccessKind {
    /// The path's content was read.
    Read,
    /// The path's existence or metadata was checked, including a lookup that found
    /// nothing (`ENOENT`).
    Probe,
    /// The entries of a directory were read.
    List,
    /// The path was created, modified, renamed, removed, or had its metadata
    /// changed.
    Write,
    /// The path was run as a program.
    Exec,
    /// The path's extended attributes were read or listed, including a read that
    /// found no such attribute (`ENODATA`), a buffer too small for the answer
    /// (`ERANGE`), or a file system without attributes (`EOPNOTSUPP`).
    Xattr,
}

impl AccessKind {
    /// Every access kind, in the order [`AccessKinds`] lists them.
    pub const ALL: [Self; 6] = [
        Self::Read,
        Self::Probe,
        Self::List,
        Self::Write,
        Self::Exec,
        Self::Xattr,
    ];

    /// The bit that represents this kind in [`AccessKinds`].
    const fn bit(self) -> u8 {
        match self {
            Self::Read => 0b0000_0001,
            Self::Probe => 0b0000_0010,
            Self::List => 0b0000_0100,
            Self::Write => 0b0000_1000,
            Self::Exec => 0b0001_0000,
            Self::Xattr => 0b0010_0000,
        }
    }

    /// The lowercase name of this kind, as explanations show it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Probe => "probe",
            Self::List => "list",
            Self::Write => "write",
            Self::Exec => "exec",
            Self::Xattr => "xattr",
        }
    }
}

impl fmt::Display for AccessKind {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The combined access kinds of one path.
///
/// Combining is a set union: recording the same kind twice changes nothing, and
/// the order in which kinds are recorded does not matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct AccessKinds {
    /// One bit per [`AccessKind`], as [`AccessKind::bit`] assigns them.
    bits: u8,
}

impl AccessKinds {
    /// No access kinds.
    pub const EMPTY: Self = Self { bits: 0 };

    /// The set that holds only `kind`.
    #[must_use]
    pub const fn only(kind: AccessKind) -> Self {
        Self { bits: kind.bit() }
    }

    /// Whether the set holds `kind`.
    #[must_use]
    pub const fn contains(
        self,
        kind: AccessKind,
    ) -> bool {
        self.bits & kind.bit() != 0
    }

    /// Whether the set holds no kind.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// Add `kind` to the set.
    pub const fn insert(
        &mut self,
        kind: AccessKind,
    ) {
        self.bits |= kind.bit();
    }

    /// The set with `kind` added.
    #[must_use]
    pub const fn with(
        self,
        kind: AccessKind,
    ) -> Self {
        Self {
            bits: self.bits | kind.bit(),
        }
    }

    /// The union of both sets.
    #[must_use]
    pub const fn union(
        self,
        other: Self,
    ) -> Self {
        Self {
            bits: self.bits | other.bits,
        }
    }

    /// The kinds in the set, in the order of [`AccessKind::ALL`].
    pub fn iter(self) -> impl Iterator<Item = AccessKind> {
        AccessKind::ALL
            .into_iter()
            .filter(move |kind| self.contains(*kind))
    }
}

impl From<AccessKind> for AccessKinds {
    fn from(kind: AccessKind) -> Self {
        Self::only(kind)
    }
}

impl FromIterator<AccessKind> for AccessKinds {
    fn from_iter<I: IntoIterator<Item = AccessKind>>(kinds: I) -> Self {
        kinds.into_iter().fold(Self::EMPTY, Self::with)
    }
}

impl BitOr for AccessKinds {
    type Output = Self;

    fn bitor(
        self,
        other: Self,
    ) -> Self {
        self.union(other)
    }
}

impl BitOr<AccessKind> for AccessKinds {
    type Output = Self;

    fn bitor(
        self,
        kind: AccessKind,
    ) -> Self {
        self.with(kind)
    }
}

impl BitOrAssign for AccessKinds {
    fn bitor_assign(
        &mut self,
        other: Self,
    ) {
        *self = self.union(other);
    }
}

impl BitOrAssign<AccessKind> for AccessKinds {
    fn bitor_assign(
        &mut self,
        kind: AccessKind,
    ) {
        self.insert(kind);
    }
}

impl fmt::Display for AccessKinds {
    /// Lists the kinds joined with `+`, such as `read+probe`, or `none`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        for (position, kind) in self.iter().enumerate() {
            if position != 0 {
                f.write_str("+")?;
            }
            f.write_str(kind.name())?;
        }
        Ok(())
    }
}

/// The error for a path that must be absolute but is not.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("path is not absolute: {}", .path.display())]
pub struct NotAbsoluteError {
    /// The path that was given.
    pub path: PathBuf,
}

/// An absolute path, normalized as the tracer reports touched paths.
///
/// Normalizing removes `.` components, repeated separators, and a trailing
/// separator. It keeps `..` components, because collapsing them is wrong when an
/// earlier component is a symbolic link. The path is never resolved against the
/// file system.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AbsolutePath {
    /// The normalized absolute path.
    path: PathBuf,
}

impl AbsolutePath {
    /// Normalize an absolute path.
    ///
    /// # Errors
    ///
    /// Returns [`NotAbsoluteError`] when `path` is relative.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, NotAbsoluteError> {
        let path = path.as_ref();
        if path.is_absolute() {
            Ok(Self {
                path: path.components().collect(),
            })
        } else {
            Err(NotAbsoluteError {
                path: path.to_path_buf(),
            })
        }
    }

    /// Resolve `path` against this path, as a relative path resolves against a
    /// working directory or a directory descriptor, and normalize the result.
    ///
    /// An absolute `path` replaces this path.
    #[must_use]
    pub fn join(
        &self,
        path: impl AsRef<Path>,
    ) -> Self {
        Self {
            path: self.path.join(path).components().collect(),
        }
    }

    /// The path as a [`Path`].
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    /// The path as a [`PathBuf`].
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }
}

impl AsRef<Path> for AbsolutePath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl TryFrom<PathBuf> for AbsolutePath {
    type Error = NotAbsoluteError;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

impl fmt::Display for AbsolutePath {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        self.path.display().fmt(f)
    }
}

/// Every path a command's process tree touched, each with its combined access
/// kinds, in sorted path order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Accesses {
    /// The combined access kinds of each touched path.
    paths: BTreeMap<AbsolutePath, AccessKinds>,
}

impl Accesses {
    /// No accesses.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one access, combining it with earlier accesses to the same path.
    pub fn record(
        &mut self,
        path: AbsolutePath,
        kind: AccessKind,
    ) {
        self.record_kinds(path, AccessKinds::only(kind));
    }

    /// Record several kinds of access to one path, combining them with earlier
    /// accesses to the same path.
    pub fn record_kinds(
        &mut self,
        path: AbsolutePath,
        kinds: AccessKinds,
    ) {
        *self.paths.entry(path).or_default() |= kinds;
    }

    /// Combine every access of `other` into this set.
    pub fn merge(
        &mut self,
        other: Self,
    ) {
        for (path, kinds) in other.paths {
            self.record_kinds(path, kinds);
        }
    }

    /// The combined access kinds of `path`, if it was touched.
    #[must_use]
    pub fn get(
        &self,
        path: &AbsolutePath,
    ) -> Option<AccessKinds> {
        self.paths.get(path).copied()
    }

    /// The number of touched paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Whether no path was touched.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The touched paths with their combined access kinds, in sorted path order.
    pub fn iter(&self) -> btree_map::Iter<'_, AbsolutePath, AccessKinds> {
        self.paths.iter()
    }
}

impl<'a> IntoIterator for &'a Accesses {
    type IntoIter = btree_map::Iter<'a, AbsolutePath, AccessKinds>;
    type Item = (&'a AbsolutePath, &'a AccessKinds);

    fn into_iter(self) -> Self::IntoIter {
        self.paths.iter()
    }
}

impl IntoIterator for Accesses {
    type IntoIter = btree_map::IntoIter<AbsolutePath, AccessKinds>;
    type Item = (AbsolutePath, AccessKinds);

    fn into_iter(self) -> Self::IntoIter {
        self.paths.into_iter()
    }
}

impl FromIterator<(AbsolutePath, AccessKind)> for Accesses {
    fn from_iter<I: IntoIterator<Item = (AbsolutePath, AccessKind)>>(accesses: I) -> Self {
        let mut combined = Self::new();
        for (path, kind) in accesses {
            combined.record(path, kind);
        }
        combined
    }
}

/// Nanoseconds in a second.
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// A time in nanoseconds since the Unix epoch from its seconds and nanoseconds.
const fn nanos(
    seconds: i64,
    nanoseconds: i64,
) -> i64 {
    seconds
        .saturating_mul(NANOS_PER_SECOND)
        .saturating_add(nanoseconds)
}

/// The metadata of a regular file at one moment, as a tracer notes it when a
/// command first reads or runs the file.
///
/// It holds what a change to the file changes: the device and inode that identify
/// it, its size, its modification and change times, its mode, and its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileMetadata {
    /// The device that holds the file.
    pub device: u64,
    /// The file's inode number on its device.
    pub inode: u64,
    /// The size in bytes.
    pub size: u64,
    /// The modification time, in nanoseconds since the Unix epoch.
    pub mtime_nanos: i64,
    /// The change time, in nanoseconds since the Unix epoch.
    pub ctime_nanos: i64,
    /// The mode: the file type and the permission bits.
    pub mode: u32,
    /// The user number of the owner.
    pub uid: u32,
    /// The group number of the owner.
    pub gid: u32,
}

impl FileMetadata {
    /// The metadata that `metadata` describes, or `None` when it does not describe
    /// a regular file.
    #[must_use]
    pub fn of(metadata: &fs::Metadata) -> Option<Self> {
        metadata.file_type().is_file().then(|| {
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                size: metadata.size(),
                mtime_nanos: nanos(metadata.mtime(), metadata.mtime_nsec()),
                ctime_nanos: nanos(metadata.ctime(), metadata.ctime_nsec()),
                mode: metadata.mode(),
                uid: metadata.uid(),
                gid: metadata.gid(),
            }
        })
    }

    /// The metadata of the regular file at `path` now, following symbolic links, or
    /// `None` when `path` names no regular file or its metadata cannot be read.
    #[must_use]
    pub fn at(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().as_ref().and_then(Self::of)
    }
}

/// The state of a file at the entry of the command's first write of it: its
/// [`FileMetadata`] and the BLAKE3 hash of its content at that moment, which is
/// the content before the write. Either is `None` when the path named no regular
/// file then, or the file could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BeforeWrite {
    /// The metadata of the regular file at the path.
    pub metadata: Option<FileMetadata>,
    /// The BLAKE3 hash of its content, as kizz hashes the content of a file it
    /// records.
    pub hash: Option<[u8; 32]>,
}

impl BeforeWrite {
    /// The state of the regular file at `path` now, following symbolic links: its
    /// metadata and the hash of its content, both read through one open file.
    /// Nothing is known when `path` names no regular file or cannot be opened, and
    /// no hash when its content cannot be read.
    #[must_use]
    pub fn at(path: &Path) -> Self {
        let Ok(mut file) = fs::File::open(path) else {
            return Self::default();
        };
        let Some(metadata) = file.metadata().ok().as_ref().and_then(FileMetadata::of) else {
            return Self::default();
        };
        let mut hasher = blake3::Hasher::new();
        let hash = io::copy(&mut file, &mut hasher)
            .ok()
            .map(|_| *hasher.finalize().as_bytes());
        Self {
            metadata: Some(metadata),
            hash,
        }
    }
}

/// The first reads of a run: for each path whose first read or run of a regular
/// file came before any write of that path in the run, the file's
/// [`FileMetadata`] at that moment, in sorted path order; and for each such path
/// that the command then wrote, the [`BeforeWrite`] state of the file at the entry
/// of its first write.
///
/// A tracer notes a file when the command opens it for reading or runs it, and the
/// kernel's loads of interpreters and loaders count as runs. It notes nothing for
/// a path that the command wrote earlier in the run, for a path it already noted,
/// and for a call that created or truncated the file, which writes it first.
///
/// For a noted path, a tracer also notes the state before the first write, once:
/// at the entry of the first call that writes the path, by whatever the tracer
/// counts as a write of it, such as an open for writing, a truncation, a rename
/// onto it or a removal; or, for a call that both reads the file first and opens
/// it for writing, at that call's exit, before the command can write through it.
/// The engine compares that state with the first read and with the final state, so
/// it tells a change by something else from the command's own rewrite, and a
/// rewrite with other content from one with the same bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FirstReads {
    /// The first-read metadata of each noted path.
    files: BTreeMap<AbsolutePath, FileMetadata>,
    /// The state before the first write of each noted path that was written.
    before_writes: BTreeMap<AbsolutePath, BeforeWrite>,
}

impl FirstReads {
    /// No first reads.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a read or run of `path` now would be its first read: the path has
    /// no note yet, and `accesses`, every access recorded earlier in the run, shows
    /// no write of it.
    #[must_use]
    pub fn is_first(
        &self,
        path: &AbsolutePath,
        accesses: &Accesses,
    ) -> bool {
        !self.files.contains_key(path)
            && !accesses
                .get(path)
                .is_some_and(|kinds| kinds.contains(AccessKind::Write))
    }

    /// Note `metadata` as the first-read metadata of `path`, which the command is
    /// reading or running now, when that is its first read by
    /// [`FirstReads::is_first`]; return whether it was noted.
    pub fn note(
        &mut self,
        path: &AbsolutePath,
        metadata: FileMetadata,
        accesses: &Accesses,
    ) -> bool {
        if !self.is_first(path, accesses) {
            return false;
        }
        self.files.insert(path.clone(), metadata);
        true
    }

    /// Note the metadata of the regular file at `path`, read now with
    /// [`FileMetadata::at`], under the rules of [`FirstReads::note`]; nothing is
    /// noted when `path` names no regular file. Return whether it was noted.
    ///
    /// A tracer calls it when the command reads or runs `path`, before it records
    /// that access in `accesses`.
    pub fn note_at(
        &mut self,
        path: &AbsolutePath,
        accesses: &Accesses,
    ) -> bool {
        if !self.is_first(path, accesses) {
            return false;
        }
        FileMetadata::at(path.as_path()).is_some_and(|metadata| self.note(path, metadata, accesses))
    }

    /// Whether a write of `path` now would be the first write after its first
    /// read: the path has a first read and no state before a write yet.
    #[must_use]
    pub fn wants_before_write(
        &self,
        path: &AbsolutePath,
    ) -> bool {
        self.files.contains_key(path) && !self.before_writes.contains_key(path)
    }

    /// Note `state` as the state of `path` before the command's first write of
    /// it, when [`FirstReads::wants_before_write`] says so; return whether it was
    /// noted.
    pub fn note_before_write(
        &mut self,
        path: &AbsolutePath,
        state: BeforeWrite,
    ) -> bool {
        if !self.wants_before_write(path) {
            return false;
        }
        self.before_writes.insert(path.clone(), state);
        true
    }

    /// Note the state of the file at `path` now, read with [`BeforeWrite::at`],
    /// under the rules of [`FirstReads::note_before_write`]; the file is read only
    /// when the note is wanted. Return whether it was noted.
    ///
    /// A tracer calls it at the entry of a call that writes `path`, before the
    /// call changes anything.
    pub fn note_before_write_at(
        &mut self,
        path: &AbsolutePath,
    ) -> bool {
        if !self.wants_before_write(path) {
            return false;
        }
        self.note_before_write(path, BeforeWrite::at(path.as_path()))
    }

    /// The first-read metadata of `path`, if it was noted.
    #[must_use]
    pub fn get(
        &self,
        path: &AbsolutePath,
    ) -> Option<&FileMetadata> {
        self.files.get(path)
    }

    /// The state of `path` before the command's first write of it, if it was
    /// noted.
    #[must_use]
    pub fn before_write(
        &self,
        path: &AbsolutePath,
    ) -> Option<&BeforeWrite> {
        self.before_writes.get(path)
    }

    /// The number of noted paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether no path was noted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The noted paths with their first-read metadata, in sorted path order.
    pub fn iter(&self) -> btree_map::Iter<'_, AbsolutePath, FileMetadata> {
        self.files.iter()
    }
}

impl<'a> IntoIterator for &'a FirstReads {
    type IntoIter = btree_map::Iter<'a, AbsolutePath, FileMetadata>;
    type Item = (&'a AbsolutePath, &'a FileMetadata);

    fn into_iter(self) -> Self::IntoIter {
        self.files.iter()
    }
}

/// How a command's standard output and standard error are captured.
///
/// Output is always captured for a request that does not keep the terminal; the
/// mode only decides how. A request that keeps the terminal
/// ([`RunRequest::terminal`]) captures nothing, and its output is only the empty
/// output in the shape of the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CaptureMode {
    /// Standard output and standard error are captured separately.
    #[default]
    Split,
    /// Both streams go through one pipe, so their order is exact.
    Merged,
}

/// What a command reads on its standard input.
///
/// A request that keeps the terminal ([`RunRequest::terminal`]) ignores it: its
/// command reads the standard input of the process that runs the tracer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Stdin {
    /// `/dev/null`: the command reads end of file at once.
    #[default]
    Null,
    /// The bytes that a thread of the tracer writes through a pipe, so a program
    /// that writes before it reads never blocks the tracer.
    Bytes(Vec<u8>),
    /// The regular file at the path, which the tracer opens read-only before the
    /// command starts and makes its descriptor 0; nothing of it is read into the
    /// tracer's memory. A path that cannot be opened, or that names no regular
    /// file, fails the start with [`TraceError::StartFailed`], whose message names
    /// the path and the reason, and no process runs. A traced run lists the file
    /// among its [`RunResult::accesses`] as a read, and in its
    /// [`RunResult::first_reads`] with its metadata at the open, whether or not
    /// the command reads it, like a file that the command opened itself.
    File(AbsolutePath),
}

impl Stdin {
    /// The bytes of [`Stdin::Bytes`], or `None` for the other kinds.
    #[must_use]
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Null | Self::File(_) => None,
        }
    }
}

/// One command for a [`Tracer`] to run.
///
/// The request is exact: the tracer adds nothing to it and looks nothing up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    /// The exact path of the program to run. The engine has already resolved a
    /// bare program name through the task's `PATH`.
    pub program: AbsolutePath,
    /// The argument vector the program receives, starting with its `argv[0]`.
    pub args: Vec<OsString>,
    /// The exact environment of the process; nothing else is inherited.
    pub env: BTreeMap<OsString, OsString>,
    /// The absolute working directory of the process.
    pub cwd: AbsolutePath,
    /// What the command reads on its standard input, as [`Stdin`] describes; a
    /// request that keeps the terminal ([`RunRequest::terminal`]) connects
    /// nothing, and its command reads the standard input of the process that runs
    /// the tracer.
    pub stdin: Stdin,
    /// How standard output and standard error are captured.
    pub capture: CaptureMode,
    /// Whether output is also echoed live, through the [`EchoSink`] given to
    /// [`Tracer::run`], while it is captured.
    pub echo: bool,
    /// Whether the result also holds the [`ProcessTree`] of the run, and a failed
    /// start the tree of its one process. Off unless set: builds never set it, so the
    /// tracer does not read the arguments of `exec` calls or keep each program's
    /// observations for them.
    pub tree: bool,
    /// Whether the command keeps the terminal: it uses the standard input, output
    /// and error of the process that runs the tracer, and stays in that process's
    /// process group and session, so a terminal's input and signals reach it as they
    /// would without kizz. Nothing is captured or echoed, the result's output is
    /// empty, and [`RunRequest::stdin`], [`RunRequest::capture`] and
    /// [`RunRequest::echo`] mean nothing: the output stays in the empty shape of the
    /// capture mode. Off unless set: builds never set it, so a command of a build
    /// runs in a process group of its own, with pipes or `/dev/null` as its
    /// standard streams, and a terminal's Ctrl-C reaches only kizz.
    pub terminal: bool,
    /// Which IPv4 and IPv6 network calls the command may make, as
    /// [`NetworkAccess`] describes.
    pub network: NetworkAccess,
    /// Where the tracer redirects the command's DNS calls to port 53, as
    /// [`DnsRedirect`] describes, or `None` for no redirect, so that such a call
    /// is checked like any other. With a redirect, the tracer also refuses
    /// softly, in every mode, a UDP or TCP call to port 853, of encrypted DNS
    /// ([`RefusalKind::EncryptedDns`]), before any allow-list check, so that the
    /// command falls back to plain DNS. It serves the interception of the
    /// command's DNS queries; it is never stored or hashed into a step key or
    /// the cache check, and two requests compare it by identity.
    pub dns: Option<Arc<dyn DnsRedirect>>,
    /// The absolute paths of the Unix sockets to which the tracer refuses a
    /// `connect` softly ([`RefusalKind::ResolverSocket`]), such as the sockets of
    /// `systemd-resolved` and `nscd`, so that name lookups fall back to the DNS
    /// calls that the tracer redirects. Only `kizz execute` fills it; a build and
    /// `kizz run` leave it empty, and their steps' [`SocketAccess`] decides
    /// instead. It is never stored or hashed into a step key or the cache check.
    pub refused_sockets: BTreeSet<AbsolutePath>,
    /// Which Unix sockets the command may connect and send to, as
    /// [`SocketAccess`] describes. It is never stored or hashed into a step key
    /// or the cache check, and two requests compare an
    /// [`SocketAccess::Allow`] by identity.
    pub sockets: SocketAccess,
}

/// The stream a chunk of live output came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    /// Standard output, with [`CaptureMode::Split`].
    Stdout,
    /// Standard error, with [`CaptureMode::Split`].
    Stderr,
    /// The one interleaved stream of [`CaptureMode::Merged`].
    Merged,
}

/// Where live output goes when a request asks for echo.
///
/// The tracer calls [`EchoSink::echo`] with each chunk as it arrives, in order,
/// and only when [`RunRequest::echo`] is set. Tests observe echo by implementing
/// this trait.
pub trait EchoSink: Send + Sync {
    /// Echo one chunk of output.
    ///
    /// # Errors
    ///
    /// Returns the error of the underlying write. A failed echo never fails the
    /// run, and the captured output stays complete.
    fn echo(
        &self,
        stream: OutputStream,
        bytes: &[u8],
    ) -> io::Result<()>;
}

/// Echoes live output to the terminal: standard error to standard error, and
/// everything else to standard output.
///
/// It writes with `Write::write_all` and `Write::flush` on the locked stream, which
/// return the error of a write that fails, such as one to a closed pipe, where the
/// `print!` macros would panic ("Kizz never panics"); the tracer drops that error,
/// so the run goes on and its captured output stays complete.
#[derive(Debug, Clone, Copy, Default)]
pub struct StdioEcho;

impl EchoSink for StdioEcho {
    fn echo(
        &self,
        stream: OutputStream,
        bytes: &[u8],
    ) -> io::Result<()> {
        match stream {
            OutputStream::Stderr => {
                let mut stderr = io::stderr().lock();
                stderr.write_all(bytes)?;
                stderr.flush()
            },
            OutputStream::Stdout | OutputStream::Merged => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(bytes)?;
                stdout.flush()
            },
        }
    }
}

/// A termination signal that the caller can forward to a running request, with
/// [`Cancellation::forward`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Signal {
    /// The hangup signal, `SIGHUP`.
    Hangup,
    /// The termination signal, `SIGTERM`.
    Terminate,
}

impl Signal {
    /// Every signal that can be forwarded, in the order the tracer delivers those
    /// that are pending together.
    pub const ALL: [Self; 2] = [Self::Hangup, Self::Terminate];

    /// The bit of the signal in the pending set of a [`Cancellation`].
    const fn bit(self) -> u8 {
        match self {
            Self::Hangup => 0b01,
            Self::Terminate => 0b10,
        }
    }
}

impl fmt::Display for Signal {
    /// The signal's name, `SIGHUP` or `SIGTERM`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Hangup => "SIGHUP",
            Self::Terminate => "SIGTERM",
        })
    }
}

/// A shared handle that cancels a running request, or forwards signals to it.
///
/// Clones share the handle, so the engine keeps one clone and hands another to the
/// tracer. When the flag is set, the tracer interrupts the request's process tree,
/// kills whatever remains of it after a grace period, and returns its result once
/// the whole tree has exited. The result reports how the command ended: by a
/// signal, or with an exit code that the command chose after it handled the
/// interrupt.
///
/// The caller can also forward a [`Signal`] with [`Cancellation::forward`], as
/// `kizz execute` forwards the `SIGTERM` and `SIGHUP` that kizz receives. A tracer
/// takes each forwarded signal with [`Cancellation::take_forwarded`] while the
/// request runs, and delivers it once: to the command's first process while that
/// process lives, and afterwards to each live process of the tree. A signal that
/// is forwarded again before the tracer takes it is delivered once, as a pending
/// signal of the operating system is, and one forwarded while no request runs
/// waits for the next request that holds a clone. Once the request is cancelled,
/// the tracer forwards nothing more. Builds never forward a signal.
///
/// A signal sent to the whole process group of a command that keeps the terminal
/// ([`RunRequest::terminal`]) reaches the command directly, and once more when the
/// caller, which received it too, forwards it: neither the caller nor the tracer can
/// tell such a signal from one sent to the caller alone.
///
/// The handle uses only atomic operations, so the caller can forward a signal
/// from anywhere, a signal handler included.
#[derive(Debug, Clone, Default)]
pub struct Cancellation {
    /// Whether cancellation was requested.
    cancelled: Arc<AtomicBool>,
    /// The forwarded signals that the tracer has not taken yet, one bit for each
    /// [`Signal`], as `Signal::bit` assigns them.
    forwarded: Arc<AtomicU8>,
}

impl Cancellation {
    /// A flag that is not set, with no signal forwarded.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation of every request that holds a clone of this flag.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Forward `signal` to the request that holds a clone of this handle, for its
    /// tracer to deliver once, as the type's documentation says.
    pub fn forward(
        &self,
        signal: Signal,
    ) {
        self.forwarded.fetch_or(signal.bit(), Ordering::SeqCst);
    }

    /// Take every signal forwarded since the last call, in the order of
    /// [`Signal::ALL`], so each one is delivered once.
    #[must_use]
    pub fn take_forwarded(&self) -> Vec<Signal> {
        let pending = self.forwarded.swap(0, Ordering::SeqCst);
        Signal::ALL
            .into_iter()
            .filter(|signal| pending & signal.bit() != 0)
            .collect()
    }
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Termination {
    /// The command exited with this exit code.
    Exited(i32),
    /// A signal with this number killed the command.
    Signaled(i32),
}

impl Termination {
    /// The exit code, or `None` when a signal killed the command.
    #[must_use]
    pub const fn code(self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(code),
            Self::Signaled(_) => None,
        }
    }

    /// The terminating signal, or `None` when the command exited.
    #[must_use]
    pub const fn signal(self) -> Option<i32> {
        match self {
            Self::Exited(_) => None,
            Self::Signaled(signal) => Some(signal),
        }
    }
}

impl fmt::Display for Termination {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Exited(code) => write!(f, "exit code {code}"),
            Self::Signaled(signal) => write!(f, "killed by signal {signal}"),
        }
    }
}

/// A command's raw captured output, exactly as the process wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedOutput {
    /// Output captured with [`CaptureMode::Split`].
    Split {
        /// The bytes written to standard output.
        stdout: Vec<u8>,
        /// The bytes written to standard error.
        stderr: Vec<u8>,
    },
    /// Output captured with [`CaptureMode::Merged`]: both streams, in exact order.
    Merged {
        /// The bytes written to either stream.
        output: Vec<u8>,
    },
}

impl CapturedOutput {
    /// No output yet, in the shape of `mode`.
    #[must_use]
    pub const fn empty(mode: CaptureMode) -> Self {
        match mode {
            CaptureMode::Split => {
                Self::Split {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                }
            },
            CaptureMode::Merged => Self::Merged { output: Vec::new() },
        }
    }

    /// The capture mode this output was captured with.
    #[must_use]
    pub const fn mode(&self) -> CaptureMode {
        match self {
            Self::Split { .. } => CaptureMode::Split,
            Self::Merged { .. } => CaptureMode::Merged,
        }
    }
}

/// Why a run was traced incompletely.
///
/// An incompletely traced run is never cached, and kizz warns loudly about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IncompleteReason {
    /// A process made a system call through a non-native interface, such as the
    /// 32-bit `int 0x80` interface or x32, which the tracer does not decode.
    NonNativeSystemCall {
        /// A description of the interface and the call.
        detail: String,
    },
    /// A process made a system call that can change what a path means, such as
    /// `chroot`, `mount` or a change of mount namespace, or that uses a path in a way
    /// the tracer does not record, such as `uselib` or `swapon`.
    UntraceableSystemCall {
        /// The process and the call, named in backticks.
        detail: String,
    },
    /// Any other reason the tracer could not observe every access.
    Other {
        /// A description of what the tracer could not observe.
        detail: String,
    },
}

impl fmt::Display for IncompleteReason {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::NonNativeSystemCall { detail } => {
                write!(f, "a system call used a non-native interface: {detail}")
            },
            Self::UntraceableSystemCall { detail } => {
                write!(f, "a system call that kizz cannot trace: {detail}")
            },
            Self::Other { detail } => f.write_str(detail),
        }
    }
}

/// A connection that a process of the run made to a service outside the trace,
/// whose answer is an input that the tracer cannot see.
///
/// Connections are ordered by their kind, then by address or path, then by
/// protocol, so a set of them is sorted and without repeats.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Connection {
    /// An IPv4 or IPv6 address and port, and the protocol of the socket when the
    /// tracer learned it, which it does only when it checks the call against an
    /// allow-list ([`NetworkAccess::Allow`]). An IPv6 address keeps its scope,
    /// and its flow information is zero, because it does not name a destination.
    /// The protocol is live data: it is reported, never stored.
    Ip(SocketAddr, Option<Protocol>),
    /// A Unix socket by its path, absolute and normalized like every recorded
    /// path, as the command gave it; then, when the tracer resolved it under a
    /// [`SocketAccess::Allow`] and the result differs, the path that it reached
    /// inside the thread's root, with every `..` and symbolic link resolved,
    /// which the policy judged; otherwise `None`.
    UnixPath(AbsolutePath, Option<AbsolutePath>),
    /// A Unix socket in the abstract namespace, by its name without the zero byte
    /// that starts it; the name may hold more zero bytes.
    UnixAbstract(Vec<u8>),
}

impl fmt::Display for Connection {
    /// An IP address with its port, such as `127.0.0.1:80` or `[fe80::1%2]:80`;
    /// `Unix socket /path`, followed by ` (resolved to /other)` when it was
    /// resolved to another path; or `abstract Unix socket @name`, with each byte
    /// of the name that is not printable ASCII escaped, such as `\x00`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Ip(address, _) => write!(f, "{address}"),
            Self::UnixPath(path, None) => write!(f, "Unix socket {path}"),
            Self::UnixPath(path, Some(resolved)) => {
                write!(f, "Unix socket {path} (resolved to {resolved})")
            },
            Self::UnixAbstract(name) => {
                write!(f, "abstract Unix socket @{}", name.escape_ascii())
            },
        }
    }
}

/// The transport protocol of a socket, as the kernel names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Protocol {
    /// TCP, and MPTCP, which counts as TCP.
    Tcp,
    /// UDP.
    Udp,
    /// Any other protocol, by its kernel number.
    Other(i32),
}

impl Protocol {
    /// The kernel's number for MPTCP, `IPPROTO_MPTCP`.
    const MPTCP: i32 = 262;
    /// The kernel's number for TCP, `IPPROTO_TCP`.
    const TCP: i32 = 6;
    /// The kernel's number for UDP, `IPPROTO_UDP`.
    const UDP: i32 = 17;

    /// The protocol of the kernel's protocol number, such as `SO_PROTOCOL`
    /// returns: 6 is TCP, 17 is UDP, MPTCP (262) counts as TCP, and any other
    /// number is [`Protocol::Other`].
    #[must_use]
    pub const fn from_number(number: i32) -> Self {
        match number {
            Self::TCP | Self::MPTCP => Self::Tcp,
            Self::UDP => Self::Udp,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for Protocol {
    /// `TCP`, `UDP`, or `protocol` and the number, such as `protocol 132`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Tcp => write!(f, "TCP"),
            Self::Udp => write!(f, "UDP"),
            Self::Other(number) => write!(f, "protocol {number}"),
        }
    }
}

/// Which IPv4 and IPv6 network calls the command of a request may make.
///
/// It governs only `connect`, and `sendto`, `sendmsg` and `sendmmsg` with an
/// address, to an IPv4 or IPv6 destination; Unix sockets are governed by
/// [`SocketAccess`] instead, in every mode. The engine asks for
/// [`NetworkAccess::Deny`] for a step without
/// `network`, for [`NetworkAccess::AllowAll`] for a step with `network=True`, and
/// for [`NetworkAccess::Allow`] with the step's own [`LiveAllowList`] for a step
/// with a list of rules. A command run without a trace, an `untraced` one, is
/// never checked.
///
/// Two accesses are equal when their modes are, and, for
/// [`NetworkAccess::Allow`], when their lists have the same contents now
/// ([`LiveAllowList::entries`]). It has no hash, since a live list changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkAccess {
    /// Every governed call is denied: the tracer skips it, kills the command's
    /// process tree, and reports the [`NetworkDenial`] in
    /// [`RunResult::denial`].
    Deny,
    /// Every call is allowed and only recorded in [`RunResult::connections`], with
    /// no check: the tracer's behavior without a network policy.
    AllowAll,
    /// Only the calls that the live allow-list allows at the time of each call
    /// ([`LiveAllowList::allows`]); any other governed call is denied as with
    /// [`NetworkAccess::Deny`]. The list belongs to one command: grants added to
    /// it while the command runs are honored by its next call.
    Allow(Arc<LiveAllowList>),
}

/// The protocols that an [`AllowEntry`] allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AllowedProtocol {
    /// TCP only, MPTCP included.
    Tcp,
    /// UDP only.
    Udp,
    /// Every protocol.
    Any,
}

impl AllowedProtocol {
    /// Whether a socket of `protocol`, or of a protocol that the tracer did not
    /// learn (`None`), is allowed: `Tcp` allows TCP (and MPTCP, which
    /// [`Protocol::Tcp`] includes), `Udp` allows UDP, `Any` allows every protocol,
    /// and any other protocol or an unknown one is allowed by `Any` only.
    #[must_use]
    pub const fn allows(
        self,
        protocol: Option<Protocol>,
    ) -> bool {
        matches!(
            (self, protocol),
            (Self::Any, _) | (Self::Tcp, Some(Protocol::Tcp)) | (Self::Udp, Some(Protocol::Udp))
        )
    }
}

impl fmt::Display for AllowedProtocol {
    /// `TCP`, `UDP` or `ANY`, as a rule writes it.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Any => "ANY",
        })
    }
}

/// One destination of an [`AllowList`]: an address or a block of addresses, and a
/// port, for the protocols of a rule. A block is written in CIDR form, an address
/// and a prefix length; one address is a block whose prefix is the full length of
/// its family, 32 or 128 ([`AllowEntry::host`]). Entries sort by address, then
/// prefix, then port, then protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllowEntry {
    /// The address, or the network address of the block. An IPv4-mapped IPv6
    /// address, or a block inside `::ffff:0:0/96`, is kept as IPv4.
    pub address: IpAddr,
    /// The prefix length of the block: 32 or 128 for one address. An
    /// [`AllowList`] clears the address bits after it, and caps it at the full
    /// length.
    pub prefix: u8,
    /// The port.
    pub port: u16,
    /// The protocols allowed.
    pub protocol: AllowedProtocol,
}

/// The full prefix length of the family of `address`: 32 or 128.
#[must_use]
pub const fn full_prefix(address: IpAddr) -> u8 {
    match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// `address` with every bit after the first `prefix` bits cleared: the network
/// address of its block of `prefix`. A prefix past the full length keeps every bit.
#[must_use]
pub fn network_address(
    address: IpAddr,
    prefix: u8,
) -> IpAddr {
    match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX
                .checked_shl(32_u32.saturating_sub(u32::from(prefix)))
                .unwrap_or(0);
            IpAddr::V4((u32::from(v4) & mask).into())
        },
        IpAddr::V6(v6) => {
            let mask = u128::MAX
                .checked_shl(128_u32.saturating_sub(u32::from(prefix)))
                .unwrap_or(0);
            IpAddr::V6((u128::from(v6) & mask).into())
        },
    }
}

impl AllowEntry {
    /// The entry of the one address `address`, with `port` and `protocol`.
    #[must_use]
    pub const fn host(
        address: IpAddr,
        port: u16,
        protocol: AllowedProtocol,
    ) -> Self {
        Self {
            address,
            prefix: full_prefix(address),
            port,
            protocol,
        }
    }

    /// Whether the entry is a block of more than one address.
    #[must_use]
    pub const fn is_block(&self) -> bool {
        self.prefix < full_prefix(self.address)
    }

    /// Whether the entry's address or block holds `address`, which must already be
    /// canonical ([`IpAddr::to_canonical`]): an IPv4 block holds IPv4 addresses
    /// only, and an IPv6 block IPv6 addresses only.
    #[must_use]
    pub fn covers(
        &self,
        address: IpAddr,
    ) -> bool {
        self.address.is_ipv4() == address.is_ipv4()
            && network_address(address, self.prefix) == self.address
    }

    /// The entry as an [`AllowList`] keeps it: an IPv4-mapped address or block as
    /// IPv4, the prefix capped at the full length, and the bits after it cleared.
    fn canonical(self) -> Self {
        let (address, prefix) = match self.address {
            IpAddr::V6(v6) if self.prefix >= 96 => {
                v6.to_ipv4_mapped()
                    .map_or((self.address, self.prefix), |v4| {
                        (IpAddr::V4(v4), self.prefix.saturating_sub(96))
                    })
            },
            address => (address, self.prefix),
        };
        let prefix = prefix.min(full_prefix(address));
        Self {
            address: network_address(address, prefix),
            prefix,
            ..self
        }
    }
}

impl fmt::Display for AllowEntry {
    /// `PROTO:ADDRESS:PORT`, with an IPv6 address in brackets, such as
    /// `TCP:[2001:db8::1]:22`; a block shows its prefix, inside the brackets for
    /// IPv6, such as `TCP:140.82.112.0/20:22` and `UDP:[2a0a:a440::/29]:443`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let protocol = self.protocol;
        let port = self.port;
        match (self.address, self.is_block()) {
            (IpAddr::V4(address), false) => write!(f, "{protocol}:{address}:{port}"),
            (IpAddr::V4(address), true) => {
                write!(f, "{protocol}:{address}/{}:{port}", self.prefix)
            },
            (IpAddr::V6(address), false) => write!(f, "{protocol}:[{address}]:{port}"),
            (IpAddr::V6(address), true) => {
                write!(f, "{protocol}:[{address}/{}]:{port}", self.prefix)
            },
        }
    }
}

/// The kind of a governed network call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallKind {
    /// A `connect`.
    Connect,
    /// A `sendto`, `sendmsg` or `sendmmsg` with an address.
    Send,
}

/// The destinations that one command may reach: the addresses of its own rules,
/// each with its rule's protocol and port. It is built for one run and grants
/// nothing beyond its entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AllowList {
    /// The entries, sorted and without repeats.
    entries: BTreeSet<AllowEntry>,
}

impl AllowList {
    /// The list of `entries`; an IPv4-mapped IPv6 address, or a block of them,
    /// becomes IPv4, and the address of a block becomes its network address.
    #[must_use]
    pub fn new(entries: impl IntoIterator<Item = AllowEntry>) -> Self {
        Self {
            entries: entries.into_iter().map(AllowEntry::canonical).collect(),
        }
    }

    /// The entries, sorted.
    pub fn entries(&self) -> impl Iterator<Item = &AllowEntry> {
        self.entries.iter()
    }

    /// Whether the list has no entry, so it allows nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether a call of kind `call` on a socket of `protocol` (`None` when the
    /// tracer did not learn it) may reach `destination`; see [`Self::matches`].
    #[must_use]
    pub fn allows(
        &self,
        call: CallKind,
        protocol: Option<Protocol>,
        destination: SocketAddr,
    ) -> bool {
        self.matches(call, protocol, destination).is_some()
    }

    /// How a call of kind `call` on a socket of `protocol` (`None` when the
    /// tracer did not learn it) to `destination` matches the list, or `None`
    /// when it may not reach it.
    ///
    /// [`AllowMatch::Exact`]: some entry has the destination's address, or a block
    /// that holds it, and its port, and allows the protocol
    /// ([`AllowedProtocol::allows`]). An IPv4-mapped IPv6 destination matches as
    /// its IPv4 address, and the scope of an IPv6 destination is ignored.
    ///
    /// [`AllowMatch::Probe`]: a UDP `connect` that no entry matches exactly is
    /// matched more loosely, for the route-lookup probe that glibc's
    /// `getaddrinfo` makes to sort addresses (RFC 6724). Port 0 is allowed for
    /// any destination address, and a non-zero port is allowed when some entry
    /// of any protocol covers the address and port. A send, or a `connect` of
    /// any other protocol, always requires an exact match. A socket connected
    /// only as a probe must never send data: the tracer shuts it down for
    /// writing before `connect` runs.
    #[must_use]
    pub fn matches(
        &self,
        call: CallKind,
        protocol: Option<Protocol>,
        destination: SocketAddr,
    ) -> Option<AllowMatch> {
        let address = destination.ip().to_canonical();
        let port = destination.port();
        if self.entries.iter().any(|entry| {
            entry.covers(address) && entry.port == port && entry.protocol.allows(protocol)
        }) {
            return Some(AllowMatch::Exact);
        }
        let probe = call == CallKind::Connect && protocol == Some(Protocol::Udp);
        (probe
            && (port == 0
                || self
                    .entries
                    .iter()
                    .any(|entry| entry.covers(address) && entry.port == port)))
        .then_some(AllowMatch::Probe)
    }
}

/// How an allowed call matched an [`AllowList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AllowMatch {
    /// An entry has the destination's address and port and allows the protocol.
    Exact,
    /// A UDP `connect` allowed only as glibc's `getaddrinfo` probe; its socket
    /// must not send.
    Probe,
}

impl fmt::Display for AllowList {
    /// The entries, separated by `, `, such as `ANY:192.0.2.1:443,
    /// TCP:10.0.0.1:22`, or `nothing` for an empty list.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        if self.entries.is_empty() {
            return f.write_str("nothing");
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{entry}")?;
        }
        Ok(())
    }
}

/// One grant of a [`LiveAllowList`] for an address: a protocol and a port, and the
/// name whose lookup gave the address. Grants sort by protocol, then port, then
/// name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllowGrant {
    /// The protocols allowed.
    pub protocol: AllowedProtocol,
    /// The port.
    pub port: u16,
    /// The name whose lookup gave the address, such as `github.com`.
    pub name: Arc<str>,
}

/// The live allow-list of one command: the fixed entries of its IP and block
/// rules, as an [`AllowList`], and the grants of single addresses that the names
/// of its rules gave, which can be added while the command runs
/// ([`Self::allow`]) and are read by the tracer at each check. Nothing is ever
/// removed. Each command has its own list, so a grant to one is not visible to
/// another.
///
/// Two lists are equal when their contents are now the same
/// ([`Self::entries`]), whatever part holds an entry and whatever names the
/// grants have; their miss hooks are not compared.
#[derive(Default)]
pub struct LiveAllowList {
    /// The entries of the IP and block rules, and any other fixed entry.
    fixed: AllowList,
    /// The grants of each canonical address ([`IpAddr::to_canonical`]).
    grants: dashmap::DashMap<IpAddr, BTreeSet<AllowGrant>>,
    /// The hook that a check which finds nothing calls once, if any
    /// ([`Self::set_miss`]).
    miss: OnceLock<AllowMiss>,
}

/// The miss hook of a [`LiveAllowList`]: called with the list when a check finds
/// nothing, it may add grants ([`LiveAllowList::allow`]) before the list matches
/// again. It is called on the tracer's thread, so it must not wait: the engine's
/// hook only re-reads its warm name cache.
pub type AllowMiss = Box<dyn Fn(&LiveAllowList) + Send + Sync>;

impl LiveAllowList {
    /// The list of the fixed entries `fixed`, with no grant yet.
    #[must_use]
    pub fn new(fixed: AllowList) -> Self {
        Self {
            fixed,
            grants: dashmap::DashMap::new(),
            miss: OnceLock::new(),
        }
    }

    /// Sets the hook that a check which finds nothing calls once before it
    /// matches again ([`Self::matches`]). A list has one hook at most: a second
    /// call leaves the first in place and returns `false`.
    pub fn set_miss(
        &self,
        hook: AllowMiss,
    ) -> bool {
        self.miss.set(hook).is_ok()
    }

    /// The fixed entries.
    #[must_use]
    pub const fn fixed(&self) -> &AllowList {
        &self.fixed
    }

    /// Grants `address`, on `port` for `protocol`, as an answer for `name`. An
    /// IPv4-mapped IPv6 address is granted as its IPv4 address, and the scope of
    /// an IPv6 address is not kept. It takes a shared reference, so the DNS
    /// endpoint of a command can add grants while the tracer reads the list.
    pub fn allow(
        &self,
        address: IpAddr,
        protocol: AllowedProtocol,
        port: u16,
        name: &str,
    ) {
        self.grants
            .entry(address.to_canonical())
            .or_default()
            .insert(AllowGrant {
                protocol,
                port,
                name: Arc::from(name),
            });
    }

    /// The names whose lookups gave `address`, sorted and without repeats; none
    /// when only a fixed entry, or nothing, allows it. An IPv4-mapped IPv6
    /// address is looked up as its IPv4 address.
    #[must_use]
    pub fn names(
        &self,
        address: IpAddr,
    ) -> Vec<Arc<str>> {
        let names: BTreeSet<Arc<str>> = self
            .grants
            .get(&address.to_canonical())
            .map_or_default(|grants| grants.iter().map(|grant| Arc::clone(&grant.name)).collect());
        names.into_iter().collect()
    }

    /// The contents of the list now: its fixed entries, and one host entry
    /// ([`AllowEntry::host`]) for each grant, without its name, sorted and
    /// without repeats.
    #[must_use]
    pub fn entries(&self) -> BTreeSet<AllowEntry> {
        let mut entries: BTreeSet<AllowEntry> = self.fixed.entries().copied().collect();
        for grants in &self.grants {
            let address = *grants.key();
            entries.extend(
                grants
                    .value()
                    .iter()
                    .map(|grant| AllowEntry::host(address, grant.port, grant.protocol)),
            );
        }
        entries
    }

    /// Whether the list allows nothing now.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fixed.is_empty() && self.grants.is_empty()
    }

    /// Whether a call of kind `call` on a socket of `protocol` (`None` when the
    /// tracer did not learn it) may reach `destination` now; see
    /// [`Self::matches`].
    #[must_use]
    pub fn allows(
        &self,
        call: CallKind,
        protocol: Option<Protocol>,
        destination: SocketAddr,
    ) -> bool {
        self.matches(call, protocol, destination).is_some()
    }

    /// How a call of kind `call` on a socket of `protocol` to `destination`
    /// matches the list now, or `None` when it may not reach it, with the
    /// semantics of [`AllowList::matches`] over the fixed entries and the grants
    /// together: a grant counts as the host entry of its address, port and
    /// protocol, for the exact match and for the probe rule alike.
    ///
    /// When nothing matches and the list has a miss hook ([`Self::set_miss`]),
    /// the hook is called once, for this check, and the list matches again. A
    /// check that matches calls no hook.
    #[must_use]
    pub fn matches(
        &self,
        call: CallKind,
        protocol: Option<Protocol>,
        destination: SocketAddr,
    ) -> Option<AllowMatch> {
        let found = self.matches_now(call, protocol, destination);
        if found.is_some() {
            return found;
        }
        let hook = self.miss.get()?;
        hook(self);
        self.matches_now(call, protocol, destination)
    }

    /// [`Self::matches`] without the miss hook.
    fn matches_now(
        &self,
        call: CallKind,
        protocol: Option<Protocol>,
        destination: SocketAddr,
    ) -> Option<AllowMatch> {
        let fixed = self.fixed.matches(call, protocol, destination);
        if fixed == Some(AllowMatch::Exact) {
            return fixed;
        }
        let port = destination.port();
        let (exact, probe) =
            self.grants
                .get(&destination.ip().to_canonical())
                .map_or((false, false), |grants| {
                    let same_port = || grants.iter().filter(|grant| grant.port == port);
                    (
                        same_port().any(|grant| grant.protocol.allows(protocol)),
                        same_port().next().is_some(),
                    )
                });
        if exact {
            return Some(AllowMatch::Exact);
        }
        if fixed.is_some() {
            return fixed;
        }
        (call == CallKind::Connect && protocol == Some(Protocol::Udp) && probe)
            .then_some(AllowMatch::Probe)
    }
}

impl From<AllowList> for LiveAllowList {
    fn from(fixed: AllowList) -> Self {
        Self::new(fixed)
    }
}

impl PartialEq for LiveAllowList {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        self.entries() == other.entries()
    }
}

impl Eq for LiveAllowList {}

impl fmt::Debug for LiveAllowList {
    /// The fixed entries and the grants of each address, sorted, and whether
    /// the list has a miss hook.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let grants: BTreeMap<IpAddr, BTreeSet<AllowGrant>> = self
            .grants
            .iter()
            .map(|grants| (*grants.key(), grants.value().clone()))
            .collect();
        f.debug_struct("LiveAllowList")
            .field("fixed", &self.fixed)
            .field("grants", &grants)
            .field("miss", &self.miss.get().map(|_| "hook"))
            .finish()
    }
}

impl fmt::Display for LiveAllowList {
    /// The entries now ([`Self::entries`]), as [`AllowList`] shows them.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        AllowList::new(self.entries()).fmt(f)
    }
}

/// Whether `peer`, the peer that a socket reached after an allowed `connect`,
/// is `approved`, the destination that the tracer allowed: the same address and
/// port. An IPv4-mapped IPv6 address compares as its IPv4 address, and the scope
/// and flow information of an IPv6 address are ignored, as
/// [`AllowList::allows`] ignores them.
#[must_use]
pub fn same_peer(
    approved: SocketAddr,
    peer: SocketAddr,
) -> bool {
    approved.ip().to_canonical() == peer.ip().to_canonical() && approved.port() == peer.port()
}

/// Where the tracer redirects the DNS calls of a command: a call to port 53 of
/// an original server goes to a loopback endpoint of kizz instead, which answers
/// for that server, so that every query of the command is seen and attributed to
/// it.
///
/// The engine gives one to a request in [`RunRequest::dns`]; the tracer asks it,
/// for each call to port 53, which address to write in place of the server's.
/// It serves the redirect of DNS calls and the rewrite of the reply's source
/// address back to the original server. Nothing of it is stored, and nothing of
/// it is hashed into a step key or the cache check.
///
/// Two redirects are equal only when they are the same object.
pub trait DnsRedirect: Send + Sync + fmt::Debug {
    /// The loopback address, of `server`'s family, to which a call of
    /// `protocol` to the original `server` is redirected, or `None` when there
    /// is none: as for an IPv6 server when `::1` is not available, or when the
    /// command already has the most endpoints it may have. The tracer refuses a
    /// call without an endpoint softly ([`RefusalKind::NoEndpoint`]).
    fn endpoint(
        &self,
        protocol: Protocol,
        server: SocketAddr,
    ) -> Option<SocketAddr>;
}

impl PartialEq for dyn DnsRedirect {
    /// Whether both are the same object.
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        std::ptr::addr_eq(self, other)
    }
}

impl Eq for dyn DnsRedirect {}

/// The policy of a [`SocketAccess::Allow`]: which Unix sockets, by path or
/// abstract name, a command may connect and send to.
///
/// The engine implements it with the patterns of a step's `sockets`; tests
/// implement it with fixed answers. Nothing of it is stored, and nothing of it
/// is hashed into a step key or the cache check.
///
/// Two policies are equal only when they are the same object.
pub trait SocketPolicy: Send + Sync + fmt::Debug {
    /// Whether the command may connect or send to `socket`, a
    /// [`Connection::UnixPath`] or [`Connection::UnixAbstract`]. The tracer never
    /// asks about a [`Connection::Ip`]. A path is the one that the kernel will
    /// reach, which the tracer resolved within the thread's root, with every
    /// `..` and symbolic link resolved, never the path as the command gave it;
    /// the tracer asks about no path that it could not resolve.
    fn allows(
        &self,
        socket: &Connection,
    ) -> bool;
}

impl PartialEq for dyn SocketPolicy {
    /// Whether both are the same object.
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        std::ptr::addr_eq(self, other)
    }
}

impl Eq for dyn SocketPolicy {}

/// Which Unix sockets the command of a request may connect and send to.
///
/// It governs `connect`, and `sendto`, `sendmsg` and `sendmmsg` with an
/// address, to a Unix socket, by path or abstract name, in every
/// [`NetworkAccess`] mode. A call to a socket that it does not allow is refused
/// softly ([`RefusalKind::UnixSocket`]): skipped with `ECONNREFUSED`, with no
/// denial and no kill, and recorded as no connection. A socket that a process
/// of the command's own tree bound, and that is still the same file, is always
/// allowed. `bind` and `listen`, `socketpair`, and sockets inherited already
/// connected are not governed. A command run without a trace is never checked.
///
/// Two accesses are equal when their modes are, and, for
/// [`SocketAccess::Allow`], when their policies are the same object.
#[derive(Debug, Clone, Default)]
pub enum SocketAccess {
    /// Every governed call is refused softly, except to the command's own
    /// sockets.
    #[default]
    Deny,
    /// Every call is allowed and only recorded in [`RunResult::connections`],
    /// with no check and no extra system call.
    AllowAll,
    /// Only the calls to sockets that the policy allows, and to the command's
    /// own sockets; any other governed call is refused softly as with
    /// [`SocketAccess::Deny`].
    Allow(Arc<dyn SocketPolicy>),
}

impl PartialEq for SocketAccess {
    /// Whether both have the same mode and, for [`SocketAccess::Allow`], the
    /// same policy object.
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        match (self, other) {
            (Self::Deny, Self::Deny) | (Self::AllowAll, Self::AllowAll) => true,
            (Self::Allow(left), Self::Allow(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for SocketAccess {}

impl SocketAccess {
    /// Whether `socket`, a Unix socket, is allowed without regard to the
    /// command's own sockets: always with [`SocketAccess::AllowAll`], never with
    /// [`SocketAccess::Deny`], and as the policy says with
    /// [`SocketAccess::Allow`].
    #[must_use]
    pub fn allows(
        &self,
        socket: &Connection,
    ) -> bool {
        match self {
            Self::Deny => false,
            Self::AllowAll => true,
            Self::Allow(policy) => policy.allows(socket),
        }
    }
}

/// Why the tracer refused a call softly: it skipped the call with
/// `ECONNREFUSED`, so that the command moves on, as a resolver moves to its next
/// server or to plain DNS, and neither denied the call nor stopped the command.
///
/// A kind is live data, for the report: never hashed into a step key or the
/// cache check, and never stored, except that the engine keeps the targets of
/// [`RefusalKind::UnixSocket`] in the step record.
///
/// Kinds sort in the order below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefusalKind {
    /// A `connect` to a Unix socket of a resolver service, such as
    /// `systemd-resolved` or `nscd`, which would look names up outside the
    /// redirect of DNS calls ([`RunRequest::refused_sockets`]). Only `kizz
    /// execute` refuses with this kind; a build refuses with
    /// [`RefusalKind::UnixSocket`].
    ResolverSocket,
    /// A `connect` or send to a Unix socket, by path or abstract name, that the
    /// request's [`SocketAccess`] does not allow and that is not one of the
    /// command's own sockets ([`RunRequest::sockets`]).
    UnixSocket,
    /// A call to port 853, of encrypted DNS (DNS over TLS or QUIC), so that the
    /// command falls back to plain DNS, which the tracer redirects.
    EncryptedDns,
    /// A call to port 53 for which the [`DnsRedirect`] gave no endpoint.
    NoEndpoint,
    /// A call to port 53 whose destination the tracer could not rewrite in the
    /// command's memory, so that it never runs without its redirect.
    MemoryNotWritten,
}

impl fmt::Display for RefusalKind {
    /// `resolver socket`, `Unix socket not allowed`, `encrypted DNS`, `no DNS
    /// endpoint` or `memory not written`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::ResolverSocket => write!(f, "resolver socket"),
            Self::UnixSocket => write!(f, "Unix socket not allowed"),
            Self::EncryptedDns => write!(f, "encrypted DNS"),
            Self::NoEndpoint => write!(f, "no DNS endpoint"),
            Self::MemoryNotWritten => write!(f, "memory not written"),
        }
    }
}

/// A call that the tracer refused softly, by its kind and its target: the
/// address or Unix socket that the call named.
///
/// Refusals sort by kind, then by target, so a set of them is sorted and
/// without repeats. They are live data, for the report and the verbose output:
/// never hashed into a step key or the cache check, and never stored, except
/// that the engine keeps the targets of [`RefusalKind::UnixSocket`] refusals in
/// the step record, which `kizz why` lists.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SoftRefusal {
    /// Why the call was refused.
    pub kind: RefusalKind,
    /// What the call named, as [`Connection`] describes it.
    pub target: Connection,
}

impl fmt::Display for SoftRefusal {
    /// The target, then the kind, such as `Unix socket /run/nscd/socket refused
    /// softly: resolver socket` or `192.0.2.1:853 refused softly: encrypted DNS`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{} refused softly: {}", self.target, self.kind)
    }
}

/// Why the tracer denied a network call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DenialReason {
    /// The destination is not allowed.
    NotAllowed,
    /// The call was made through a non-native system call interface, such as
    /// `int 0x80` or x32, which the tracer does not check while checks are on.
    NonNativeCall {
        /// What the call was, such as the interface and its number.
        detail: String,
    },
    /// The tracer could not read the destination of a call that may be a
    /// governed one, such as a socket address in memory that it could not read,
    /// or the registers of a thread at a system call: the call is denied because
    /// it may name a destination that is not allowed.
    UnreadDestination {
        /// What could not be read, and why.
        detail: String,
    },
    /// A send call named a socket address of the unspecified family
    /// (`AF_UNSPEC`), long enough for an IP socket, which the kernel sends to as
    /// an IPv4 address on an IPv4 UDP or raw socket and as an IPv6 address on an
    /// IPv6 raw socket: the tracer does not know the socket's family, so it
    /// denies the call with no destination rather than make one up.
    UnspecifiedFamily,
    /// The tracer could not inspect the socket of the call, to learn its
    /// protocol: it could not copy the descriptor, the copy was not the calling
    /// thread's own descriptor, or it could not read the socket's protocol. The
    /// call is denied because it may reach a destination that is not allowed.
    UninspectableSocket {
        /// What could not be done, and why.
        detail: String,
    },
    /// After an allowed `connect` returned, the socket's peer was not the
    /// destination that the tracer allowed, as when another thread rewrote the
    /// address between the tracer's check and the kernel's read of it. The
    /// denial names both: the destination, and the peer that the socket reached.
    PeerMismatch,
    /// At the exit of a call whose destination the tracer redirected to a DNS
    /// endpoint ([`RunRequest::dns`]), the destination in the command's memory
    /// was no longer the endpoint address that the tracer wrote, as when another
    /// thread rewrote it during the call. Under a list of rules or without
    /// network access the call is denied; with every call allowed the address is
    /// only left as the command wrote it. The denial is live data, like every
    /// denial: never stored or hashed.
    RedirectChanged,
}

impl fmt::Display for DenialReason {
    /// `not allowed`, `non-native call` and its detail, `destination not read`
    /// and its detail, `unspecified address family`, `socket not inspected` and
    /// its detail, `peer not the allowed destination`, or `redirected destination
    /// changed during the call`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::NotAllowed => write!(f, "not allowed"),
            Self::NonNativeCall { detail } => write!(f, "non-native call ({detail})"),
            Self::UnreadDestination { detail } => write!(f, "destination not read ({detail})"),
            Self::UnspecifiedFamily => write!(f, "unspecified address family"),
            Self::UninspectableSocket { detail } => write!(f, "socket not inspected ({detail})"),
            Self::PeerMismatch => write!(f, "peer not the allowed destination"),
            Self::RedirectChanged => write!(f, "redirected destination changed during the call"),
        }
    }
}

/// A network call that the tracer denied: it skipped the call, killed the
/// command's process tree and reports it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NetworkDenial {
    /// The name of the system call, such as `connect`.
    pub system_call: String,
    /// The protocol of the socket, or `None` when the tracer did not learn it.
    pub protocol: Option<Protocol>,
    /// The destination of the call, or `None` when the tracer does not know it:
    /// for a non-native call, whose arguments it does not read, and for a
    /// destination that it could not read. It never makes one up.
    pub destination: Option<SocketAddr>,
    /// The peer that the socket reached instead of the approved destination, or
    /// `None` when there is no such mismatch.
    pub peer: Option<SocketAddr>,
    /// The program that made the call, or `None` when the tracer could not tell.
    pub program: Option<AbsolutePath>,
    /// The process ID of the process that made the call.
    pub pid: u32,
    /// Why the call was denied.
    pub reason: DenialReason,
}

impl fmt::Display for NetworkDenial {
    /// One line, such as `connect to TCP 192.0.2.1:443 by /usr/bin/curl (process
    /// 42): not allowed`; the protocol, the peer and the program appear only when
    /// known, and a destination that the tracer does not know reads `an unknown
    /// destination`, as in `connect to an unknown destination (process 42):
    /// non-native call (…)`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{} to ", self.system_call)?;
        match (self.protocol, self.destination) {
            (Some(protocol), Some(destination)) => write!(f, "{protocol} {destination}")?,
            (None, Some(destination)) => write!(f, "{destination}")?,
            (Some(protocol), None) => write!(f, "an unknown {protocol} destination")?,
            (None, None) => write!(f, "an unknown destination")?,
        }
        if let Some(peer) = self.peer {
            write!(f, " (reached {peer})")?;
        }
        if let Some(program) = &self.program {
            write!(f, " by {program}")?;
        }
        write!(f, " (process {}): {}", self.pid, self.reason)
    }
}

/// The answer of [`Tracer::error_name`] for an error number that has no name, and
/// its default answer for every number: `errno` and the number, such as
/// `errno 200`.
#[must_use]
pub fn unnamed_error(errno: i32) -> String {
    format!("errno {errno}")
}

/// How the calls that touched a path in one way ended.
///
/// Outcomes sort with [`Outcome::Ok`] first, then the errors in the byte order of
/// their names, then [`Outcome::Unknown`], so a set of them lists them in that
/// order, each once.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcome {
    /// The call succeeded.
    Ok,
    /// The call failed with the error of this name, such as `ENOENT`, or with an
    /// error without a name, written as [`unnamed_error`] writes it.
    Error(String),
    /// The tracer never saw the call's result, because its thread was killed during
    /// the call.
    Unknown,
}

impl fmt::Display for Outcome {
    /// `ok`, the error's name, or `unknown`.
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Ok => f.write_str("ok"),
            Self::Error(name) => f.write_str(name),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// The outcomes of one access kind of one path, in the order of [`Outcome`].
pub type Outcomes = BTreeSet<Outcome>;

/// The access kinds of one observed path, each with its outcomes, in the order of
/// [`AccessKind::ALL`].
pub type KindOutcomes = BTreeMap<AccessKind, Outcomes>;

/// The paths that a program touched, each with its access kinds and each kind with
/// its outcomes, in sorted path order.
///
/// Recording and merging are set unions: a path keeps every kind recorded for it,
/// and a kind every outcome, each once, whatever the order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Observations {
    /// The kinds and outcomes of each observed path.
    paths: BTreeMap<AbsolutePath, KindOutcomes>,
}

impl Observations {
    /// No observations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The observations of every path of `accesses`, each of its kinds with
    /// `outcome` alone.
    #[must_use]
    pub fn from_accesses(
        accesses: &Accesses,
        outcome: &Outcome,
    ) -> Self {
        let mut observations = Self::new();
        for (path, kinds) in accesses {
            observations.record_kinds(path.clone(), *kinds, outcome);
        }
        observations
    }

    /// Record that a call with `outcome` touched `path` in the way `kind` names.
    pub fn record(
        &mut self,
        path: AbsolutePath,
        kind: AccessKind,
        outcome: Outcome,
    ) {
        self.paths
            .entry(path)
            .or_default()
            .entry(kind)
            .or_default()
            .insert(outcome);
    }

    /// Record that a call with `outcome` touched `path` in every way of `kinds`.
    /// The path is observed even when `kinds` is empty, as [`Accesses::record_kinds`]
    /// records it.
    pub fn record_kinds(
        &mut self,
        path: AbsolutePath,
        kinds: AccessKinds,
        outcome: &Outcome,
    ) {
        let entry = self.paths.entry(path).or_default();
        for kind in kinds.iter() {
            entry.entry(kind).or_default().insert(outcome.clone());
        }
    }

    /// Combine every observation of `other` into these.
    pub fn merge(
        &mut self,
        other: &Self,
    ) {
        for (path, kinds) in &other.paths {
            let entry = self.paths.entry(path.clone()).or_default();
            for (kind, outcomes) in kinds {
                entry
                    .entry(*kind)
                    .or_default()
                    .extend(outcomes.iter().cloned());
            }
        }
    }

    /// The kinds of `path`, each with its outcomes, if it was observed.
    #[must_use]
    pub fn get(
        &self,
        path: &AbsolutePath,
    ) -> Option<&KindOutcomes> {
        self.paths.get(path)
    }

    /// The combined access kinds of `path`, if it was observed.
    #[must_use]
    pub fn kinds(
        &self,
        path: &AbsolutePath,
    ) -> Option<AccessKinds> {
        self.paths
            .get(path)
            .map(|kinds| kinds.keys().copied().collect())
    }

    /// The number of observed paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Whether no path was observed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The observed paths with their kinds and outcomes, in sorted path order.
    pub fn iter(&self) -> btree_map::Iter<'_, AbsolutePath, KindOutcomes> {
        self.paths.iter()
    }

    /// Every observed path with its combined access kinds, without the outcomes.
    #[must_use]
    pub fn accesses(&self) -> Accesses {
        let mut accesses = Accesses::new();
        for (path, kinds) in &self.paths {
            accesses.record_kinds(path.clone(), kinds.keys().copied().collect());
        }
        accesses
    }
}

impl<'a> IntoIterator for &'a Observations {
    type IntoIter = btree_map::Iter<'a, AbsolutePath, KindOutcomes>;
    type Item = (&'a AbsolutePath, &'a KindOutcomes);

    fn into_iter(self) -> Self::IntoIter {
        self.paths.iter()
    }
}

/// One program that a traced process ran, with everything the tracer attributes to
/// it.
///
/// A program is the path that an `exec` call named, resolved as its observation is,
/// with the arguments that the call passed; a process that a fork, a vfork or a
/// clone created first runs its creator's program, which it lists as inherited.
/// Everything the process does while it runs the program belongs to the program,
/// and so does a successful `exec` that starts it: its own path, its interpreters
/// and its ELF loader. A failed `exec` belongs to the program that made the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// The path of the program.
    pub path: AbsolutePath,
    /// The argument vector that the program received, starting with its
    /// `argv[0]`, or empty when the tracer could not read it.
    pub args: Vec<OsString>,
    /// Whether the process runs the program because its creator ran it, rather than
    /// through an `exec` of its own.
    pub inherited: bool,
    /// The paths that the program touched, with their kinds and outcomes.
    pub observations: Observations,
    /// The connections that the program made.
    pub connections: BTreeSet<Connection>,
    /// The calls of the program that the tracer refused softly, as
    /// [`RunResult::refusals`] describes them: live data, never stored or
    /// hashed.
    pub refusals: BTreeSet<SoftRefusal>,
    /// The native numbers of the system calls that the program made and that the
    /// tracer does not know.
    pub unknown_system_calls: BTreeSet<u32>,
    /// Every reason that the program made the trace incomplete, in the order the
    /// tracer found them.
    pub incomplete: Vec<IncompleteReason>,
    /// The network call of the program that the tracer denied, or `None`.
    pub denial: Option<NetworkDenial>,
}

impl Program {
    /// The program at `path` with `args`, inherited or not, to which nothing is
    /// attributed yet.
    #[must_use]
    pub const fn new(
        path: AbsolutePath,
        args: Vec<OsString>,
        inherited: bool,
    ) -> Self {
        Self {
            path,
            args,
            inherited,
            observations: Observations {
                paths: BTreeMap::new(),
            },
            connections: BTreeSet::new(),
            refusals: BTreeSet::new(),
            unknown_system_calls: BTreeSet::new(),
            incomplete: Vec::new(),
            denial: None,
        }
    }

    /// Whether nothing is attributed to the program: no observation, connection,
    /// soft refusal, unknown system call, incomplete reason or denial.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.observations.is_empty()
            && self.connections.is_empty()
            && self.refusals.is_empty()
            && self.unknown_system_calls.is_empty()
            && self.incomplete.is_empty()
            && self.denial.is_none()
    }
}

/// One traced process: a thread group, whose threads fold into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    /// The number of the process, unique within the run: processes are numbered
    /// from 1 in the order the tracer saw them start, and process 1 is the command.
    pub number: u32,
    /// The process ID that the system gave it, or `None` when none is known, as
    /// for a fake tracer or a command whose process never started.
    pub pid: Option<u32>,
    /// The number of the process that created it, or `None` for the command and
    /// for a process whose creation the tracer never saw.
    pub parent: Option<u32>,
    /// The programs it ran, in order.
    pub programs: Vec<Program>,
    /// How it ended, or `None` when the tracer did not see it end, or the command
    /// could not start.
    pub status: Option<Termination>,
}

/// The processes of a run, in the order the tracer saw them start, each with its
/// programs and their observations.
///
/// A process ID that the system gives to a new process within the run starts a new
/// process, so two processes never merge. The kinds of each path, combined over
/// every program, are exactly its kinds in the run's combined accesses.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessTree {
    /// The processes, numbered from 1, in order.
    pub processes: Vec<Process>,
}

impl ProcessTree {
    /// The tree of one process, the command of `request`, without a process ID,
    /// whose one program is the request's program with its arguments, which
    /// touched every path of `accesses` with its kinds, each with the outcome
    /// `ok`, and which ended as `status` says. Fake tracers build their trees
    /// with it.
    #[must_use]
    pub fn of_request(
        request: &RunRequest,
        accesses: &Accesses,
        status: Option<Termination>,
    ) -> Self {
        let mut program = Program::new(request.program.clone(), request.args.clone(), false);
        program.observations = Observations::from_accesses(accesses, &Outcome::Ok);
        Self {
            processes: vec![Process {
                number: 1,
                pid: None,
                parent: None,
                programs: vec![program],
                status,
            }],
        }
    }

    /// The tree of one process, the command of `request`, built from the run's
    /// whole `result`, as [`ProcessTree::of_request`] builds it from the result's
    /// accesses and termination, with the result's reason that the trace is
    /// incomplete, when it has one, its unknown system calls, its connections, its
    /// soft refusals and its network denial on the one program, where the Linux
    /// tracer puts them: on
    /// the program that made them. So the tree carries everything that the run
    /// reports, and a report
    /// built from it says what the run says. Fake tracers whose runs a test builds a
    /// report from build their trees with it; the tree of a failed start, which
    /// reports none of these, keeps the shape that `of_request` gives it.
    #[must_use]
    pub fn of_run(
        request: &RunRequest,
        result: &RunResult,
    ) -> Self {
        let mut tree = Self::of_request(request, &result.accesses, Some(result.termination));
        for process in &mut tree.processes {
            for program in &mut process.programs {
                program.incomplete.extend(result.incomplete.iter().cloned());
                program
                    .unknown_system_calls
                    .extend(result.unknown_system_calls.iter().copied());
                program
                    .connections
                    .extend(result.connections.iter().cloned());
                program.refusals.extend(result.refusals.iter().cloned());
                program.denial.clone_from(&result.denial);
            }
        }
        tree
    }

    /// The process numbered `number`, if there is one.
    #[must_use]
    pub fn process(
        &self,
        number: u32,
    ) -> Option<&Process> {
        self.processes
            .iter()
            .find(|process| process.number == number)
    }

    /// Every program of every process, with its process, in order.
    pub fn programs(&self) -> impl Iterator<Item = (&Process, &Program)> {
        self.processes.iter().flat_map(|process| {
            process
                .programs
                .iter()
                .map(move |program| (process, program))
        })
    }

    /// The observations of every program, combined.
    #[must_use]
    pub fn observations(&self) -> Observations {
        let mut combined = Observations::new();
        for (_, program) in self.programs() {
            combined.merge(&program.observations);
        }
        combined
    }

    /// The access kinds of every path of every program, combined, without the
    /// outcomes.
    #[must_use]
    pub fn accesses(&self) -> Accesses {
        self.observations().accesses()
    }

    /// The connections of every program, combined.
    #[must_use]
    pub fn connections(&self) -> BTreeSet<Connection> {
        self.programs()
            .flat_map(|(_, program)| program.connections.iter().cloned())
            .collect()
    }

    /// The unknown system calls of every program, combined.
    #[must_use]
    pub fn unknown_system_calls(&self) -> BTreeSet<u32> {
        self.programs()
            .flat_map(|(_, program)| program.unknown_system_calls.iter().copied())
            .collect()
    }
}

/// The result of a request that started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    /// How the command ended.
    pub termination: Termination,
    /// The raw captured output, in the shape of the request's capture mode.
    pub output: CapturedOutput,
    /// Every path the process tree touched, absolute and normalized, with its
    /// combined access kinds.
    pub accesses: Accesses,
    /// Why the trace is incomplete, or `None` when every access was observed.
    pub incomplete: Option<IncompleteReason>,
    /// The first-read metadata of the regular files the process tree read or ran
    /// before it wrote them, as [`FirstReads`] describes.
    pub first_reads: FirstReads,
    /// The native numbers of the system calls that the tracer does not know, as
    /// the filter saw them, which a process of the tree made, sorted and without
    /// repeats. They do not make the trace incomplete: the engine decides whether a
    /// run that made any is cached.
    pub unknown_system_calls: BTreeSet<u32>,
    /// The connections that a process of the tree made, sorted and without
    /// repeats, as [`Connection`] describes them. They do not make the trace
    /// incomplete: the engine records them and warns about them.
    pub connections: BTreeSet<Connection>,
    /// The process tree of the run when the request asked for it with
    /// [`RunRequest::tree`], and `None` otherwise.
    pub tree: Option<ProcessTree>,
    /// The first network call that the tracer denied in the run, or `None` when it
    /// denied none.
    pub denial: Option<NetworkDenial>,
    /// The calls that a process of the tree made and that the tracer refused
    /// softly, sorted and without repeats, as [`SoftRefusal`] describes them.
    /// They do not make the trace incomplete and do not stop the command. They
    /// are live data, for the report: never stored, and never hashed into a step
    /// key or the cache check.
    pub refusals: BTreeSet<SoftRefusal>,
}

impl RunResult {
    /// Whether the tracer observed every access of the run.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.incomplete.is_none()
    }
}

/// A request that did not produce a [`RunResult`].
///
/// The variants keep three cases apart, because the engine treats them
/// differently: a missing or non-executable program fails its task and is recorded
/// like any other failure; another failure to start is not cached; and a failure
/// of the tracer itself is neither the command's fault nor cached.
#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    /// The program does not exist.
    #[error("program not found: {program}")]
    ProgramNotFound {
        /// The program of the request.
        program: AbsolutePath,
        /// The paths touched while trying to start the program.
        accesses: Accesses,
        /// The tree of the one process that tried to start the program, when the
        /// request asked for it with [`RunRequest::tree`].
        tree: Option<ProcessTree>,
    },
    /// The program exists but cannot be executed.
    #[error("program is not executable: {program}: {source}")]
    ProgramNotExecutable {
        /// The program of the request.
        program: AbsolutePath,
        /// The error that starting the program reported.
        source: io::Error,
        /// The paths touched while trying to start the program.
        accesses: Accesses,
        /// The tree of the one process that tried to start the program, when the
        /// request asked for it with [`RunRequest::tree`].
        tree: Option<ProcessTree>,
    },
    /// The command could not start for a reason other than a missing or
    /// non-executable program.
    #[error("could not start {program}: {source}")]
    StartFailed {
        /// The program of the request.
        program: AbsolutePath,
        /// The error that starting the program reported.
        source: io::Error,
        /// The paths touched while trying to start the program.
        accesses: Accesses,
        /// The tree of the one process that tried to start the program, when the
        /// request asked for it with [`RunRequest::tree`].
        tree: Option<ProcessTree>,
    },
    /// The tracer itself failed, independently of the command.
    #[error("tracer failure: {message}")]
    Tracer {
        /// What the tracer was doing when it failed.
        message: String,
        /// The underlying error, if there is one.
        source: Option<io::Error>,
    },
}

impl TraceError {
    /// Whether the program is missing or not executable, the one failure to start
    /// that is recorded like any other task failure.
    #[must_use]
    pub const fn is_missing_program(&self) -> bool {
        matches!(
            self,
            Self::ProgramNotFound { .. } | Self::ProgramNotExecutable { .. }
        )
    }

    /// Whether the tracer itself failed, rather than the command.
    #[must_use]
    pub const fn is_tracer_failure(&self) -> bool {
        matches!(self, Self::Tracer { .. })
    }

    /// The paths touched while trying to start the program, if the error is a
    /// failure to start.
    #[must_use]
    pub const fn accesses(&self) -> Option<&Accesses> {
        match self {
            Self::ProgramNotFound { accesses, .. }
            | Self::ProgramNotExecutable { accesses, .. }
            | Self::StartFailed { accesses, .. } => Some(accesses),
            Self::Tracer { .. } => None,
        }
    }

    /// The tree of the one process that tried to start the program, if the error is
    /// a failure to start and the request asked for the tree.
    #[must_use]
    pub const fn tree(&self) -> Option<&ProcessTree> {
        match self {
            Self::ProgramNotFound { tree, .. }
            | Self::ProgramNotExecutable { tree, .. }
            | Self::StartFailed { tree, .. } => tree.as_ref(),
            Self::Tracer { .. } => None,
        }
    }
}

/// The kernel that runs a command, as `uname` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Kernel {
    /// The kernel release, such as `6.12.0`.
    pub release: String,
    /// The kernel version, such as `#1 SMP PREEMPT_DYNAMIC`.
    pub version: String,
}

/// One resource limit of a process, soft and hard.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceLimit {
    /// The resource, as `prlimit` names it, such as `nofile`.
    pub resource: String,
    /// The soft limit, or `None` when it is unlimited.
    pub soft: Option<u64>,
    /// The hard limit, or `None` when it is unlimited.
    pub hard: Option<u64>,
}

/// The memory of the machine, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Memory {
    /// The total memory.
    pub total: u64,
    /// The memory available to start new work without swapping.
    pub available: u64,
}

/// The file system that holds a working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileSystem {
    /// The type of the file system, as the platform numbers it.
    pub kind: u64,
    /// The mount flags, as the platform numbers them.
    pub flags: u64,
}

/// The size and free space of the file system that holds a working directory, in
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Disk {
    /// The size of the file system.
    pub size: u64,
    /// The free space that a process without privileges may use.
    pub free: u64,
}

/// The machine and process state that a command inherits when it starts, in six
/// parts. A part that could not be read is `None`.
///
/// Kizz records it with every step that runs, and compares only the parts that a
/// step names with `run(..., machine = [...])`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct MachineState {
    /// `kernel`: the kernel release and version.
    pub kernel: Option<Kernel>,
    /// `limits`: every resource limit, soft and hard, in the platform's order.
    pub limits: Option<Vec<ResourceLimit>>,
    /// `affinity`: the CPUs the command may run on, by number, sorted.
    pub affinity: Option<Vec<u32>>,
    /// `memory`: the total and the available memory.
    pub memory: Option<Memory>,
    /// `filesystem`: the type and mount flags of the file system that holds the
    /// working directory.
    pub filesystem: Option<FileSystem>,
    /// `disk`: the size and free space of that file system.
    pub disk: Option<Disk>,
}

/// The extended attributes of one path: each name with its value, as bytes, sorted
/// by name.
pub type ExtendedAttributes = BTreeMap<Vec<u8>, Vec<u8>>;

/// Runs and traces commands, and answers the platform queries of the core.
///
/// The Linux tracer implements it with `ptrace` and seccomp, and tests implement it
/// with a fake that performs scripted file operations and reports them, and that
/// answers the queries from values the test sets.
pub trait Tracer: Send + Sync {
    /// Run one command, wait for its whole process tree to finish, and report what
    /// it did.
    ///
    /// When [`RunRequest::echo`] is set, output also goes to `echo` live. When
    /// `cancel` is set while the command runs, the tracer interrupts the whole
    /// process tree, kills whatever remains of it after a grace period, and returns
    /// the result once the tree has exited; the command may then have ended by a
    /// signal or with an exit code. A signal that the caller forwards through
    /// `cancel` with [`Cancellation::forward`] while the command runs goes once to
    /// the command's first process while it lives, and afterwards to each live
    /// process of the tree; a fake tracer may ignore it. When
    /// [`RunRequest::terminal`] is set, the command keeps the terminal and the
    /// result's output is empty.
    ///
    /// # Errors
    ///
    /// Returns a [`TraceError`] when the command could not start or the tracer
    /// failed.
    fn run(
        &self,
        request: &RunRequest,
        echo: &dyn EchoSink,
        cancel: &Cancellation,
    ) -> Result<RunResult, TraceError>;

    /// Run a command without tracing its dependencies. The engine never reuses its
    /// result. Implementations must preserve the request's environment, streams and
    /// cancellation. The result must mark observation incomplete, including any
    /// forced stream closure, and must not claim unobserved dependencies.
    ///
    /// # Errors
    ///
    /// Returns an error when untraced execution is unsupported or the command cannot
    /// start.
    fn run_untraced(
        &self,
        _request: &RunRequest,
        _echo: &dyn EchoSink,
        _cancel: &Cancellation,
    ) -> Result<RunResult, TraceError> {
        Err(TraceError::Tracer {
            message: "this runner does not support untraced execution".to_owned(),
            source: None,
        })
    }

    /// The extended attributes of `path`, each name with its value, sorted by name,
    /// following a final symbolic link when `follow` is set, or not when it is not.
    /// A file system that keeps no extended attributes has none.
    ///
    /// The core reads extended attributes only through this query, because the
    /// standard library cannot read them.
    ///
    /// # Errors
    ///
    /// Returns the error of reading the attributes, such as
    /// [`io::ErrorKind::NotFound`] when nothing is at the path.
    fn extended_attributes(
        &self,
        path: &Path,
        follow: bool,
    ) -> io::Result<ExtendedAttributes>;

    /// The machine and process state that a command started in `cwd` inherits: the
    /// kernel, the resource limits, the CPUs it may run on, the memory, and the file
    /// system that holds `cwd`, with its size and free space. A part that cannot be
    /// read is `None`.
    ///
    /// The core reads machine state only through this query, because the standard
    /// library cannot read it.
    fn machine_state(
        &self,
        cwd: &Path,
    ) -> MachineState;

    /// The name of the error number `errno` on the platform, such as `ENOENT`, which
    /// the core uses to report a failed check of its own as the tracer reports a
    /// failed call.
    ///
    /// The default answer is [`unnamed_error`], `errno` and the number, so a tracer
    /// that knows no names, such as a fake, needs no implementation.
    fn error_name(
        &self,
        errno: i32,
    ) -> String {
        unnamed_error(errno)
    }
}

/// Unit tests for the logic of the tracer interface.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::OsString,
        fs, io,
        path::Path,
        sync::Arc,
    };

    use super::{
        AbsolutePath, AccessKind, AccessKinds, Accesses, AllowEntry, AllowList, AllowMatch,
        AllowedProtocol, BeforeWrite, CallKind, Cancellation, CaptureMode, CapturedOutput,
        Connection, DenialReason, DnsRedirect, EchoSink, ExtendedAttributes, FileMetadata,
        FirstReads, IncompleteReason, LiveAllowList, MachineState, NetworkAccess, NetworkDenial,
        NotAbsoluteError, Observations, Outcome, Process, ProcessTree, Program, Protocol,
        RefusalKind, RunRequest, RunResult, Signal, SocketAccess, SocketPolicy, SoftRefusal, Stdin,
        Termination, TraceError, Tracer, same_peer, unnamed_error,
    };

    /// Build an absolute path for a test.
    fn path(text: &str) -> AbsolutePath {
        AbsolutePath::new(text).unwrap()
    }

    /// A request reads `/dev/null` unless it says otherwise, and only
    /// [`Stdin::Bytes`] has bytes for the tracer to feed.
    #[test]
    fn stdin_is_null_by_default_and_only_bytes_have_bytes() {
        assert_eq!(Stdin::default(), Stdin::Null);
        assert_eq!(Stdin::Null.bytes(), None);
        assert_eq!(Stdin::Bytes(b"in".to_vec()).bytes(), Some(b"in".as_slice()));
        assert_eq!(Stdin::Bytes(Vec::new()).bytes(), Some(b"".as_slice()));
        assert_eq!(Stdin::File(path("/in")).bytes(), None);
    }

    /// Combining kinds is a set union that ignores order and repetition.
    #[test]
    fn access_kinds_combine_as_a_set() {
        let mut kinds = AccessKinds::EMPTY;
        assert!(kinds.is_empty() && kinds.iter().next().is_none());
        kinds.insert(AccessKind::Write);
        kinds |= AccessKind::Read;
        kinds |= AccessKind::Write;
        assert!(kinds.contains(AccessKind::Read));
        assert!(kinds.contains(AccessKind::Write));
        assert!(!kinds.contains(AccessKind::Probe));
        assert_eq!(kinds.iter().collect::<Vec<_>>(), vec![
            AccessKind::Read,
            AccessKind::Write
        ]);

        let reversed: AccessKinds = [AccessKind::Write, AccessKind::Read, AccessKind::Read]
            .into_iter()
            .collect();
        assert_eq!(kinds, reversed);
        assert_eq!(
            AccessKinds::only(AccessKind::Read) | AccessKinds::only(AccessKind::Write),
            kinds
        );
        assert_eq!(kinds.union(AccessKinds::EMPTY), kinds);
        assert_eq!(
            AccessKinds::from(AccessKind::Exec),
            AccessKinds::only(AccessKind::Exec)
        );
    }

    /// Every kind has its own bit, so the full set holds all six.
    #[test]
    fn every_access_kind_is_distinct() {
        let all: AccessKinds = AccessKind::ALL.into_iter().collect();
        assert_eq!(all.iter().collect::<Vec<_>>(), AccessKind::ALL.to_vec());
        for kind in AccessKind::ALL {
            assert_eq!(AccessKinds::only(kind).iter().collect::<Vec<_>>(), vec![
                kind
            ]);
        }
    }

    /// Kinds display by name, joined with `+`.
    #[test]
    fn access_kinds_display() {
        assert_eq!(AccessKinds::EMPTY.to_string(), "none");
        assert_eq!(AccessKind::List.to_string(), "list");
        let kinds = AccessKinds::only(AccessKind::Exec)
            .with(AccessKind::Probe)
            .with(AccessKind::Read);
        assert_eq!(kinds.to_string(), "read+probe+exec");
    }

    /// The extended-attribute kind is named `xattr`, comes after `exec`, and has its
    /// own bit.
    #[test]
    fn the_xattr_kind_follows_exec() {
        assert_eq!(AccessKind::Xattr.to_string(), "xattr");
        assert_eq!(AccessKind::ALL.last(), Some(&AccessKind::Xattr));
        let kinds = AccessKinds::only(AccessKind::Xattr).with(AccessKind::Exec);
        assert_eq!(kinds.to_string(), "exec+xattr");
        assert!(!AccessKinds::only(AccessKind::Exec).contains(AccessKind::Xattr));
    }

    /// Accesses to the same path combine into one entry, in sorted path order.
    #[test]
    fn accesses_combine_per_path() {
        let mut accesses = Accesses::new();
        assert!(accesses.is_empty() && accesses.iter().next().is_none());
        accesses.record(path("/b"), AccessKind::Read);
        accesses.record(path("/a"), AccessKind::Probe);
        accesses.record(path("/b/"), AccessKind::Write);
        accesses.record(path("/a"), AccessKind::Probe);
        assert_eq!(accesses.len(), 2);
        assert_eq!(
            accesses.get(&path("/b")),
            Some(AccessKinds::only(AccessKind::Read).with(AccessKind::Write))
        );
        assert_eq!(accesses.get(&path("/c")), None);
        let order: Vec<String> = accesses.iter().map(|(path, _)| path.to_string()).collect();
        assert_eq!(order, vec!["/a", "/b"]);

        let mut other = Accesses::new();
        other.record(path("/a"), AccessKind::List);
        other.record(path("/c"), AccessKind::Exec);
        accesses.merge(other);
        assert_eq!(accesses.len(), 3);
        assert_eq!(
            accesses.get(&path("/a")),
            Some(AccessKinds::only(AccessKind::Probe).with(AccessKind::List))
        );

        let collected: Accesses = [
            (path("/x"), AccessKind::Read),
            (path("/x"), AccessKind::Exec),
        ]
        .into_iter()
        .collect();
        let owned: Vec<_> = collected.into_iter().collect();
        assert_eq!(owned, vec![(
            path("/x"),
            AccessKinds::only(AccessKind::Read).with(AccessKind::Exec)
        )]);
    }

    /// Normalizing removes `.` and repeated separators and keeps `..`.
    #[test]
    fn absolute_paths_normalize() {
        assert_eq!(path("/a/./b//c/").as_path(), Path::new("/a/b/c"));
        assert_eq!(path("/a/../b").as_path(), Path::new("/a/../b"));
        assert_eq!(path("//a").to_string(), "/a");
        assert_eq!(path("/").as_path(), Path::new("/"));
        assert_eq!(
            AbsolutePath::new("a/b"),
            Err(NotAbsoluteError { path: "a/b".into() })
        );
        assert_eq!(
            AbsolutePath::try_from(std::path::PathBuf::from("/x/."))
                .map(AbsolutePath::into_path_buf),
            Ok("/x".into())
        );
    }

    /// Relative paths resolve against a base, and absolute ones replace it.
    #[test]
    fn absolute_paths_join() {
        let base = path("/work/dir");
        assert_eq!(
            base.join("./src//main.rs").as_path(),
            Path::new("/work/dir/src/main.rs")
        );
        assert_eq!(base.join("../up").as_path(), Path::new("/work/dir/../up"));
        assert_eq!(
            base.join("/etc/./passwd").as_path(),
            Path::new("/etc/passwd")
        );
        assert_eq!(base.join("").as_path(), Path::new("/work/dir"));
    }

    /// Clones of a cancellation flag share it.
    #[test]
    fn cancellation_is_shared() {
        let cancel = Cancellation::new();
        let clone = cancel.clone();
        assert!(!clone.is_cancelled());
        cancel.cancel();
        assert!(clone.is_cancelled());
    }

    /// A forwarded signal is taken once, through any clone, and a signal forwarded
    /// twice before it is taken is taken once, in the order of `Signal::ALL`.
    #[test]
    fn forwarded_signals_are_taken_once() {
        let cancel = Cancellation::new();
        let tracer = cancel.clone();
        assert_eq!(tracer.take_forwarded(), Vec::new());
        cancel.forward(Signal::Terminate);
        assert_eq!(tracer.take_forwarded(), vec![Signal::Terminate]);
        assert_eq!(tracer.take_forwarded(), Vec::new());
        cancel.forward(Signal::Terminate);
        cancel.forward(Signal::Hangup);
        cancel.forward(Signal::Terminate);
        assert_eq!(tracer.take_forwarded(), vec![
            Signal::Hangup,
            Signal::Terminate
        ]);
        assert_eq!(cancel.take_forwarded(), Vec::new());
    }

    /// Forwarding a signal does not cancel, and cancelling forwards no signal.
    #[test]
    fn forwarding_and_cancellation_are_apart() {
        let cancel = Cancellation::new();
        cancel.forward(Signal::Hangup);
        assert!(!cancel.is_cancelled());
        assert_eq!(cancel.take_forwarded(), vec![Signal::Hangup]);
        cancel.cancel();
        assert_eq!(cancel.take_forwarded(), Vec::new());
    }

    /// A forwarded signal is named as the operating system names it.
    #[test]
    fn signals_are_named() {
        assert_eq!(Signal::Hangup.to_string(), "SIGHUP");
        assert_eq!(Signal::Terminate.to_string(), "SIGTERM");
    }

    /// A termination reports either an exit code or a signal.
    #[test]
    fn termination_reports_code_or_signal() {
        assert_eq!(Termination::Exited(3).code(), Some(3));
        assert_eq!(Termination::Exited(3).signal(), None);
        assert_eq!(Termination::Signaled(9).code(), None);
        assert_eq!(Termination::Signaled(9).signal(), Some(9));
        assert_eq!(Termination::Exited(0).to_string(), "exit code 0");
        assert_eq!(Termination::Signaled(2).to_string(), "killed by signal 2");
    }

    /// Captured output keeps the shape of its capture mode.
    #[test]
    fn captured_output_matches_mode() {
        for mode in [CaptureMode::Split, CaptureMode::Merged] {
            assert_eq!(CapturedOutput::empty(mode).mode(), mode);
        }
        assert_eq!(CaptureMode::default(), CaptureMode::Split);
    }

    /// The metadata of a regular file holds what `stat` reports, and nothing else
    /// has metadata.
    #[test]
    fn file_metadata_describes_only_regular_files() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let metadata = FileMetadata::at(&manifest).unwrap();
        let stat = fs::metadata(&manifest).unwrap();
        assert_eq!(FileMetadata::of(&stat), Some(metadata));
        assert_eq!(metadata.size, stat.len());
        assert!(metadata.mtime_nanos > 0 && metadata.ctime_nanos > 0);
        assert_eq!(metadata.mode & 0o170_000, 0o100_000);
        assert_eq!(
            FileMetadata::at(Path::new(env!("CARGO_MANIFEST_DIR"))),
            None
        );
        assert_eq!(
            FileMetadata::at(&Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-file")),
            None
        );
    }

    /// A first read is noted once, and never after a write of the same path;
    /// a write of another path does not matter.
    #[test]
    fn first_reads_are_noted_before_any_write() {
        let metadata = |inode| {
            FileMetadata {
                device: 1,
                inode,
                size: 2,
                mtime_nanos: 3,
                ctime_nanos: 4,
                mode: 0o100_644,
                uid: 5,
                gid: 6,
            }
        };
        let mut accesses = Accesses::new();
        let mut reads = FirstReads::new();
        assert!(reads.is_empty());
        accesses.record(path("/other"), AccessKind::Write);
        assert!(reads.note(&path("/in"), metadata(1), &accesses));
        accesses.record(path("/in"), AccessKind::Read);
        // A later read keeps the first note, even after a write.
        accesses.record(path("/in"), AccessKind::Write);
        assert!(!reads.note(&path("/in"), metadata(2), &accesses));
        assert_eq!(reads.get(&path("/in")), Some(&metadata(1)));
        // A path written before its first read is never noted.
        accesses.record(path("/out"), AccessKind::Write);
        assert!(!reads.is_first(&path("/out"), &accesses));
        assert!(!reads.note(&path("/out"), metadata(3), &accesses));
        assert!(!reads.note_at(&path("/out"), &accesses));
        assert_eq!(reads.len(), 1);
        let noted: Vec<String> = reads.iter().map(|(path, _)| path.to_string()).collect();
        assert_eq!(noted, ["/in"]);
        assert_eq!((&reads).into_iter().count(), 1);
    }

    /// Noting a path reads its metadata now, following links, and notes nothing for
    /// a path that names no regular file.
    #[test]
    fn first_reads_read_the_metadata_of_regular_files() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let file = AbsolutePath::new(&manifest).unwrap();
        let directory = AbsolutePath::new(env!("CARGO_MANIFEST_DIR")).unwrap();
        let missing = directory.join("no-such-file");
        let accesses = Accesses::new();
        let mut reads = FirstReads::new();
        assert!(reads.note_at(&file, &accesses));
        assert!(!reads.note_at(&directory, &accesses));
        assert!(!reads.note_at(&missing, &accesses));
        assert_eq!(reads.get(&file).copied(), FileMetadata::at(&manifest));
        assert_eq!(reads.len(), 1);
    }

    /// The state before a write is noted once, only for a path with a first read,
    /// and holds the metadata and the BLAKE3 hash of the file's content then; a
    /// path that names no regular file gives neither.
    #[test]
    fn the_state_before_the_first_write_is_noted_once_after_a_first_read() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let file = AbsolutePath::new(&manifest).unwrap();
        let directory = AbsolutePath::new(env!("CARGO_MANIFEST_DIR")).unwrap();
        let accesses = Accesses::new();
        let mut reads = FirstReads::new();
        // Without a first read, nothing is wanted or noted.
        assert!(!reads.wants_before_write(&file));
        assert!(!reads.note_before_write_at(&file));
        assert_eq!(reads.before_write(&file), None);
        assert!(reads.note_at(&file, &accesses));
        assert!(reads.wants_before_write(&file));
        assert!(reads.note_before_write_at(&file));
        let content = fs::read(&manifest).unwrap();
        let expected = BeforeWrite {
            metadata: FileMetadata::at(&manifest),
            hash: Some(*blake3::hash(&content).as_bytes()),
        };
        assert_eq!(reads.before_write(&file), Some(&expected));
        // A later write keeps the first note.
        assert!(!reads.wants_before_write(&file));
        assert!(!reads.note_before_write(&file, BeforeWrite::default()));
        assert_eq!(reads.before_write(&file), Some(&expected));
        assert_eq!(BeforeWrite::at(directory.as_path()), BeforeWrite::default());
        assert_eq!(
            BeforeWrite::at(directory.join("no-such-file").as_path()),
            BeforeWrite::default()
        );
    }

    /// A result is complete only without an incomplete-trace report.
    #[test]
    fn incomplete_results_are_reported() {
        let mut result = RunResult {
            termination: Termination::Exited(0),
            output: CapturedOutput::empty(CaptureMode::Merged),
            accesses: Accesses::new(),
            incomplete: None,
            first_reads: FirstReads::new(),
            unknown_system_calls: BTreeSet::new(),
            connections: BTreeSet::new(),
            tree: None,
            denial: None,
            refusals: BTreeSet::new(),
        };
        assert!(result.is_complete());
        result.incomplete = Some(IncompleteReason::NonNativeSystemCall {
            detail: "int 0x80 open".to_owned(),
        });
        assert!(!result.is_complete());
        assert_eq!(
            result.incomplete.as_ref().map(ToString::to_string),
            Some("a system call used a non-native interface: int 0x80 open".to_owned())
        );
        assert_eq!(
            IncompleteReason::Other {
                detail: "lost a process".to_owned()
            }
            .to_string(),
            "lost a process"
        );
        assert_eq!(
            IncompleteReason::UntraceableSystemCall {
                detail: "process 7 made `chroot`".to_owned()
            }
            .to_string(),
            "a system call that kizz cannot trace: process 7 made `chroot`"
        );
        // Unknown system calls alone leave the trace complete.
        result.incomplete = None;
        result.unknown_system_calls = BTreeSet::from([400, 1_000_000]);
        assert!(result.is_complete());
        // Connections alone leave the trace complete too.
        result.connections = BTreeSet::from([Connection::UnixAbstract(b"kizz".to_vec())]);
        assert!(result.is_complete());
    }

    /// Connections read as an address and port, whatever their protocol, or as a
    /// Unix socket by path or abstract name with its unprintable bytes escaped,
    /// and sort by kind, then by address, path or name, then by protocol, without
    /// repeats.
    #[test]
    fn connections_display_and_sort() {
        let v4 = Connection::Ip("127.0.0.1:80".parse().unwrap(), None);
        let v4_tcp = Connection::Ip("127.0.0.1:80".parse().unwrap(), Some(Protocol::Tcp));
        let v6 = Connection::Ip(
            std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                443,
                0,
                2,
            )),
            Some(Protocol::Udp),
        );
        let unix = Connection::UnixPath(path("/run/kizz.sock"), None);
        let abstract_name = Connection::UnixAbstract(b"kizz\0x".to_vec());
        assert_eq!(v4.to_string(), "127.0.0.1:80");
        assert_eq!(v4_tcp.to_string(), "127.0.0.1:80");
        assert_eq!(v6.to_string(), "[fe80::1%2]:443");
        assert_eq!(unix.to_string(), "Unix socket /run/kizz.sock");
        let linked = Connection::UnixPath(path("/tmp/link.sock"), Some(path("/run/kizz.sock")));
        assert_eq!(
            linked.to_string(),
            "Unix socket /tmp/link.sock (resolved to /run/kizz.sock)"
        );
        assert_eq!(
            abstract_name.to_string(),
            "abstract Unix socket @kizz\\x00x"
        );
        let set = BTreeSet::from([
            abstract_name.clone(),
            unix.clone(),
            v6.clone(),
            v4_tcp.clone(),
            v4.clone(),
            v4.clone(),
        ]);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), [
            v4,
            v4_tcp,
            v6,
            unix,
            abstract_name
        ]);
    }

    /// Errors tell a missing program, another failure to start, and a tracer
    /// failure apart.
    #[test]
    fn trace_errors_are_classified() {
        let program = path("/bin/missing");
        let mut accesses = Accesses::new();
        accesses.record(program.clone(), AccessKind::Exec);

        let not_found = TraceError::ProgramNotFound {
            program: program.clone(),
            accesses: accesses.clone(),
            tree: None,
        };
        assert!(not_found.is_missing_program());
        assert!(!not_found.is_tracer_failure());
        assert_eq!(not_found.accesses(), Some(&accesses));
        assert_eq!(not_found.to_string(), "program not found: /bin/missing");

        let not_executable = TraceError::ProgramNotExecutable {
            program: program.clone(),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
            accesses: accesses.clone(),
            tree: None,
        };
        assert!(not_executable.is_missing_program());
        assert!(!not_executable.is_tracer_failure());

        let start_failed = TraceError::StartFailed {
            program,
            source: io::Error::from(io::ErrorKind::OutOfMemory),
            accesses,
            tree: None,
        };
        assert!(!start_failed.is_missing_program());
        assert!(!start_failed.is_tracer_failure());
        assert!(start_failed.accesses().is_some());

        let tracer = TraceError::Tracer {
            message: "seccomp filter rejected".to_owned(),
            source: None,
        };
        assert!(tracer.is_tracer_failure());
        assert!(!tracer.is_missing_program());
        assert_eq!(tracer.accesses(), None);
        assert_eq!(
            tracer.to_string(),
            "tracer failure: seccomp filter rejected"
        );
    }

    /// A request for `/bin/tool` with two arguments.
    fn tool_request() -> RunRequest {
        RunRequest {
            program: path("/bin/tool"),
            args: vec![OsString::from("tool"), OsString::from("--flag")],
            env: BTreeMap::new(),
            cwd: path("/work"),
            stdin: Stdin::Null,
            capture: CaptureMode::Split,
            echo: false,
            tree: true,
            terminal: false,
            network: NetworkAccess::AllowAll,
            dns: None,
            refused_sockets: BTreeSet::new(),
            sockets: SocketAccess::AllowAll,
        }
    }

    /// Outcomes sort with `ok` first, then the error names in byte order, then
    /// `unknown`, and a set keeps each once; they display by name.
    #[test]
    fn outcomes_sort_and_merge_as_sets() {
        let error = |name: &str| Outcome::Error(name.to_owned());
        let outcomes: BTreeSet<Outcome> = [
            Outcome::Unknown,
            error("errno 200"),
            error("ERESTART_RESTARTBLOCK"),
            error("ENOENT"),
            Outcome::Ok,
            error("ERESTARTSYS"),
            error("EACCES"),
            error("ENOENT"),
            Outcome::Ok,
        ]
        .into_iter()
        .collect();
        let names: Vec<String> = outcomes.iter().map(ToString::to_string).collect();
        assert_eq!(names, [
            "ok",
            "EACCES",
            "ENOENT",
            "ERESTARTSYS",
            "ERESTART_RESTARTBLOCK",
            "errno 200",
            "unknown"
        ]);

        let mut observations = Observations::new();
        assert!(observations.is_empty());
        observations.record(path("/a"), AccessKind::Probe, error("ENOENT"));
        observations.record(path("/a"), AccessKind::Probe, Outcome::Ok);
        observations.record(path("/a"), AccessKind::Probe, error("ENOENT"));
        observations.record_kinds(
            path("/a"),
            AccessKinds::only(AccessKind::Read).with(AccessKind::Probe),
            &Outcome::Unknown,
        );
        let mut other = Observations::new();
        other.record(path("/a"), AccessKind::Read, Outcome::Ok);
        other.record_kinds(path("/b"), AccessKinds::EMPTY, &Outcome::Ok);
        observations.merge(&other);
        let a = observations.get(&path("/a")).unwrap();
        assert_eq!(
            a.get(&AccessKind::Probe).unwrap(),
            &BTreeSet::from([Outcome::Ok, error("ENOENT"), Outcome::Unknown])
        );
        assert_eq!(
            a.get(&AccessKind::Read).unwrap(),
            &BTreeSet::from([Outcome::Ok, Outcome::Unknown])
        );
        assert_eq!(
            observations.kinds(&path("/a")),
            Some(AccessKinds::only(AccessKind::Read).with(AccessKind::Probe))
        );
        // A path recorded without kinds is observed, as the combined accesses
        // record it.
        assert_eq!(observations.kinds(&path("/b")), Some(AccessKinds::EMPTY));
        assert_eq!(observations.len(), 2);
        assert_eq!(
            observations.accesses().get(&path("/b")),
            Some(AccessKinds::EMPTY)
        );
        let order: Vec<String> = (&observations)
            .into_iter()
            .map(|(path, _)| path.to_string())
            .collect();
        assert_eq!(order, ["/a", "/b"]);
    }

    /// The observations of two programs combine into the union of their kinds and,
    /// for each kind, of their outcomes; so do their connections and unknown system
    /// calls.
    #[test]
    fn the_observations_of_two_programs_combine() {
        let mut shell = Program::new(path("/bin/sh"), vec![OsString::from("sh")], false);
        shell
            .observations
            .record(path("/in"), AccessKind::Read, Outcome::Ok);
        shell.observations.record(
            path("/missing"),
            AccessKind::Probe,
            Outcome::Error("ENOENT".to_owned()),
        );
        shell.unknown_system_calls.insert(400);
        let mut inherited = Program::new(path("/bin/sh"), vec![OsString::from("sh")], true);
        assert!(inherited.is_empty());
        inherited
            .observations
            .record(path("/in"), AccessKind::Write, Outcome::Ok);
        inherited
            .observations
            .record(path("/missing"), AccessKind::Probe, Outcome::Unknown);
        inherited
            .connections
            .insert(Connection::UnixAbstract(b"kizz".to_vec()));
        assert!(!inherited.is_empty());
        let mut cat = Program::new(path("/bin/cat"), vec![OsString::from("cat")], false);
        cat.observations
            .record(path("/other"), AccessKind::Read, Outcome::Ok);
        cat.incomplete.push(IncompleteReason::Other {
            detail: "lost".to_owned(),
        });
        let tree = ProcessTree {
            processes: vec![
                Process {
                    number: 1,
                    pid: Some(10),
                    parent: None,
                    programs: vec![shell],
                    status: Some(Termination::Exited(0)),
                },
                Process {
                    number: 2,
                    pid: Some(11),
                    parent: Some(1),
                    programs: vec![inherited, cat],
                    status: Some(Termination::Signaled(9)),
                },
            ],
        };
        let combined = tree.observations();
        assert_eq!(
            combined.kinds(&path("/in")),
            Some(AccessKinds::only(AccessKind::Read).with(AccessKind::Write))
        );
        assert_eq!(
            combined
                .get(&path("/missing"))
                .and_then(|kinds| kinds.get(&AccessKind::Probe)),
            Some(&BTreeSet::from([
                Outcome::Error("ENOENT".to_owned()),
                Outcome::Unknown
            ]))
        );
        assert_eq!(combined.len(), 3);
        let mut expected = Accesses::new();
        expected.record(path("/in"), AccessKind::Read);
        expected.record(path("/in"), AccessKind::Write);
        expected.record(path("/missing"), AccessKind::Probe);
        expected.record(path("/other"), AccessKind::Read);
        assert_eq!(tree.accesses(), expected);
        assert_eq!(tree.unknown_system_calls(), BTreeSet::from([400]));
        assert_eq!(
            tree.connections(),
            BTreeSet::from([Connection::UnixAbstract(b"kizz".to_vec())])
        );
        assert_eq!(tree.programs().count(), 3);
        assert_eq!(tree.process(2).map(|process| process.parent), Some(Some(1)));
        assert!(tree.process(3).is_none());
    }

    /// The helper's tree of one process combines to exactly the accesses it was
    /// given, each with `ok`, under the request's program and arguments.
    #[test]
    fn the_helper_tree_combines_to_its_accesses() {
        let request = tool_request();
        let mut accesses = Accesses::new();
        accesses.record(path("/bin/tool"), AccessKind::Exec);
        accesses.record(path("/work/in"), AccessKind::Read);
        accesses.record(path("/work/in"), AccessKind::Probe);
        accesses.record(path("/work/out"), AccessKind::Write);
        let tree = ProcessTree::of_request(&request, &accesses, Some(Termination::Exited(3)));
        assert_eq!(tree.accesses(), accesses);
        let [process] = tree.processes.as_slice() else {
            panic!("expected one process, got {tree:?}");
        };
        assert_eq!(
            (process.number, process.pid, process.parent, process.status),
            (1, None, None, Some(Termination::Exited(3)))
        );
        let [program] = process.programs.as_slice() else {
            panic!("expected one program, got {process:?}");
        };
        assert_eq!(program.path, request.program);
        assert_eq!(program.args, request.args);
        assert!(!program.inherited);
        for (_, kinds) in &program.observations {
            for outcomes in kinds.values() {
                assert_eq!(outcomes, &BTreeSet::from([Outcome::Ok]));
            }
        }
        let empty = ProcessTree::of_request(&request, &Accesses::new(), None);
        assert!(empty.accesses().is_empty());
        assert_eq!(empty.process(1).map(|process| process.status), Some(None));
    }

    /// The tree that the helper builds from a whole run holds the run's reason,
    /// unknown system calls and connections on its one program, so its unknown
    /// system calls and connections equal the run's, and its observations combine
    /// to the run's accesses, each with `ok`; a run without them gives the tree of
    /// `of_request`.
    #[test]
    fn the_helper_tree_of_a_run_holds_what_the_run_reports() {
        let request = tool_request();
        let mut accesses = Accesses::new();
        accesses.record(path("/bin/tool"), AccessKind::Exec);
        accesses.record(path("/work/in"), AccessKind::Read);
        accesses.record(path("/work/out"), AccessKind::Write);
        let reason = IncompleteReason::Other {
            detail: "the tracer lost a process".to_owned(),
        };
        let connections = BTreeSet::from([
            Connection::Ip("127.0.0.1:80".parse().unwrap(), None),
            Connection::UnixAbstract(b"kizz".to_vec()),
        ]);
        let denial = NetworkDenial {
            system_call: "connect".to_owned(),
            protocol: None,
            destination: Some("192.0.2.1:443".parse().unwrap()),
            peer: None,
            program: Some(path("/bin/tool")),
            pid: 42,
            reason: DenialReason::NotAllowed,
        };
        let result = RunResult {
            termination: Termination::Exited(4),
            output: CapturedOutput::empty(CaptureMode::Split),
            accesses: accesses.clone(),
            incomplete: Some(reason.clone()),
            first_reads: FirstReads::new(),
            unknown_system_calls: BTreeSet::from([400, 1_000_000]),
            connections: connections.clone(),
            tree: None,
            denial: Some(denial.clone()),
            refusals: BTreeSet::new(),
        };
        let tree = ProcessTree::of_run(&request, &result);
        assert_eq!(tree.accesses(), accesses);
        assert_eq!(tree.unknown_system_calls(), result.unknown_system_calls);
        assert_eq!(tree.connections(), connections);
        let [process] = tree.processes.as_slice() else {
            panic!("expected one process, got {tree:?}");
        };
        assert_eq!(
            (process.number, process.pid, process.parent, process.status),
            (1, None, None, Some(Termination::Exited(4)))
        );
        let [program] = process.programs.as_slice() else {
            panic!("expected one program, got {process:?}");
        };
        assert_eq!(program.incomplete, vec![reason]);
        assert_eq!(program.denial, Some(denial));
        for (_, kinds) in &program.observations {
            for outcomes in kinds.values() {
                assert_eq!(outcomes, &BTreeSet::from([Outcome::Ok]));
            }
        }
        let plain = RunResult {
            incomplete: None,
            unknown_system_calls: BTreeSet::new(),
            connections: BTreeSet::new(),
            denial: None,
            ..result
        };
        assert_eq!(
            ProcessTree::of_run(&request, &plain),
            ProcessTree::of_request(&request, &accesses, Some(Termination::Exited(4)))
        );
    }

    /// The kernel's protocol numbers map to TCP, UDP and MPTCP as TCP, and any
    /// other number stays as it is, each with its display.
    #[test]
    fn protocols_come_from_the_kernel_numbers() {
        assert_eq!(Protocol::from_number(6), Protocol::Tcp);
        assert_eq!(Protocol::from_number(17), Protocol::Udp);
        assert_eq!(Protocol::from_number(262), Protocol::Tcp);
        assert_eq!(Protocol::from_number(132), Protocol::Other(132));
        assert_eq!(Protocol::Tcp.to_string(), "TCP");
        assert_eq!(Protocol::Udp.to_string(), "UDP");
        assert_eq!(Protocol::Other(132).to_string(), "protocol 132");
    }

    /// The entry for `protocol`, `address` and `port`.
    fn entry(
        protocol: AllowedProtocol,
        address: &str,
        port: u16,
    ) -> AllowEntry {
        AllowEntry::host(address.parse().unwrap(), port, protocol)
    }

    /// The entry for `protocol`, the block `address/prefix` and `port`.
    fn block(
        protocol: AllowedProtocol,
        address: &str,
        prefix: u8,
        port: u16,
    ) -> AllowEntry {
        AllowEntry {
            address: address.parse().unwrap(),
            prefix,
            port,
            protocol,
        }
    }

    /// Whether `list` allows a connect on `protocol` to `destination`.
    fn connects(
        list: &AllowList,
        protocol: Option<Protocol>,
        destination: &str,
    ) -> bool {
        list.allows(CallKind::Connect, protocol, destination.parse().unwrap())
    }

    /// Whether `list` allows a send on `protocol` to `destination`.
    fn sends(
        list: &AllowList,
        protocol: Option<Protocol>,
        destination: &str,
    ) -> bool {
        list.allows(CallKind::Send, protocol, destination.parse().unwrap())
    }

    /// The live list of `fixed`, with each of `grants` added: an address, a
    /// protocol, a port and a name.
    fn live(
        fixed: impl IntoIterator<Item = AllowEntry>,
        grants: &[(&str, AllowedProtocol, u16, &str)],
    ) -> LiveAllowList {
        let list = LiveAllowList::new(AllowList::new(fixed));
        for &(address, protocol, port, name) in grants {
            list.allow(address.parse().unwrap(), protocol, port, name);
        }
        list
    }

    /// A grant allows its own protocol and port only, like an entry; an
    /// IPv4-mapped destination, or a mapped grant, matches as IPv4.
    #[test]
    fn a_grant_matches_its_protocol_and_port() {
        let list = live([], &[
            ("10.0.0.1", AllowedProtocol::Tcp, 443, "a.example"),
            ("::ffff:10.0.0.2", AllowedProtocol::Udp, 53, "b.example"),
            ("2001:db8::1", AllowedProtocol::Any, 22, "c.example"),
        ]);
        let at = |text: &str| text.parse().unwrap();
        assert!(list.allows(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.1:443")));
        assert!(list.allows(
            CallKind::Connect,
            Some(Protocol::Tcp),
            at("[::ffff:10.0.0.1]:443")
        ));
        assert!(!list.allows(CallKind::Send, Some(Protocol::Udp), at("10.0.0.1:443")));
        assert!(!list.allows(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.1:80")));
        assert!(!list.allows(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.3:443")));
        assert!(list.allows(CallKind::Send, Some(Protocol::Udp), at("10.0.0.2:53")));
        assert!(!list.allows(CallKind::Send, None, at("10.0.0.2:53")));
        assert!(list.allows(CallKind::Send, None, at("[2001:db8::1]:22")));
        assert_eq!(
            list.entries(),
            BTreeSet::from([
                entry(AllowedProtocol::Tcp, "10.0.0.1", 443),
                entry(AllowedProtocol::Udp, "10.0.0.2", 53),
                entry(AllowedProtocol::Any, "2001:db8::1", 22),
            ])
        );
    }

    /// The probe rule sees grants as it sees entries: a UDP `connect` reaches a
    /// granted address on the grant's port whatever its protocol, and port 0
    /// anywhere; a send never matches loosely.
    #[test]
    fn the_probe_rule_sees_grants() {
        let list = live([], &[("10.0.0.1", AllowedProtocol::Tcp, 443, "a.example")]);
        let at = |text: &str| text.parse().unwrap();
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Udp), at("10.0.0.1:443")),
            Some(AllowMatch::Probe)
        );
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Udp), at("10.0.0.9:0")),
            Some(AllowMatch::Probe)
        );
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Udp), at("10.0.0.1:80")),
            None
        );
        assert_eq!(
            list.matches(CallKind::Send, Some(Protocol::Udp), at("10.0.0.1:443")),
            None
        );
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.1:443")),
            Some(AllowMatch::Exact)
        );
        let both = live([block(AllowedProtocol::Tcp, "10.0.0.0", 24, 443)], &[(
            "10.0.0.1",
            AllowedProtocol::Udp,
            443,
            "a.example",
        )]);
        assert_eq!(
            both.matches(CallKind::Connect, Some(Protocol::Udp), at("10.0.0.1:443")),
            Some(AllowMatch::Exact)
        );
    }

    /// The names of an address are those of its grants, sorted and once each; a
    /// fixed entry has none.
    #[test]
    fn the_names_of_an_address_come_from_its_grants() {
        let list = live([entry(AllowedProtocol::Any, "10.0.0.9", 443)], &[
            ("10.0.0.1", AllowedProtocol::Tcp, 443, "b.example"),
            ("10.0.0.1", AllowedProtocol::Tcp, 22, "a.example"),
            ("::ffff:10.0.0.1", AllowedProtocol::Udp, 443, "b.example"),
        ]);
        let names = |text: &str| -> Vec<String> {
            list.names(text.parse().unwrap())
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(names("10.0.0.1"), ["a.example", "b.example"]);
        assert_eq!(names("::ffff:10.0.0.1"), ["a.example", "b.example"]);
        assert_eq!(names("10.0.0.9"), Vec::<String>::new());
        assert_eq!(names("10.0.0.2"), Vec::<String>::new());
    }

    /// Two lists are equal when their contents are, whichever part holds an
    /// entry; two lists share no grant; and an access compares its list's
    /// contents now.
    #[test]
    fn live_lists_compare_their_contents_and_share_nothing() {
        let fixed = live([entry(AllowedProtocol::Tcp, "10.0.0.1", 443)], &[]);
        let granted = live([], &[("10.0.0.1", AllowedProtocol::Tcp, 443, "a.example")]);
        assert_eq!(fixed, granted);
        let one = Arc::new(LiveAllowList::default());
        let other = Arc::new(LiveAllowList::default());
        let access = NetworkAccess::Allow(Arc::clone(&one));
        assert_eq!(access, NetworkAccess::Allow(Arc::clone(&other)));
        one.allow(
            "10.0.0.1".parse().unwrap(),
            AllowedProtocol::Any,
            443,
            "a.example",
        );
        assert!(other.is_empty());
        assert!(!one.is_empty());
        assert_ne!(access, NetworkAccess::Allow(other));
        assert_eq!(one.to_string(), "ANY:10.0.0.1:443");
    }

    /// Grants added from many threads while others read are all kept, and a
    /// reader sees each grant once it was added.
    #[test]
    fn grants_are_added_and_read_concurrently() {
        let list = LiveAllowList::default();
        std::thread::scope(|scope| {
            for thread in 0..4_u8 {
                let list = &list;
                scope.spawn(move || {
                    for port in 1..=50_u16 {
                        let address = std::net::IpAddr::from([10, 0, 0, thread]);
                        list.allow(address, AllowedProtocol::Tcp, port, "a.example");
                        assert!(list.allows(
                            CallKind::Connect,
                            Some(Protocol::Tcp),
                            std::net::SocketAddr::new(address, port)
                        ));
                        assert!(list.entries().len() >= usize::from(port));
                    }
                });
            }
        });
        assert_eq!(list.entries().len(), 200);
    }

    /// A check that finds nothing calls the miss hook once and matches again,
    /// so a grant that the hook adds allows the call; a check that the list
    /// answers calls no hook; and a list has one hook at most.
    #[test]
    fn a_miss_calls_the_hook_once_and_matches_again() {
        use std::sync::atomic::{AtomicU8, Ordering};
        let at = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        let calls = Arc::new(AtomicU8::new(0));
        let list = live([entry(AllowedProtocol::Tcp, "10.0.0.9", 443)], &[]);
        let counted = Arc::clone(&calls);
        assert!(list.set_miss(Box::new(move |list: &LiveAllowList| {
            counted.fetch_add(1, Ordering::SeqCst);
            list.allow(
                "10.0.0.1".parse().unwrap(),
                AllowedProtocol::Tcp,
                443,
                "a.example",
            );
        })));
        assert!(!list.set_miss(Box::new(|_: &LiveAllowList| {})));
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.9:443")),
            Some(AllowMatch::Exact)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.1:443")),
            Some(AllowMatch::Exact)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(list.names("10.0.0.1".parse().unwrap()).len(), 1);
        assert!(list.allows(CallKind::Send, Some(Protocol::Tcp), at("10.0.0.1:443")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            list.matches(CallKind::Connect, Some(Protocol::Tcp), at("10.0.0.2:443")),
            None
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!list.allows(CallKind::Send, Some(Protocol::Udp), at("10.0.0.2:53")));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A `Tcp` entry allows TCP (MPTCP included) and no other protocol, a `Udp`
    /// entry UDP only, and an `Any` entry every protocol, also one the tracer did not
    /// learn; another protocol or an unknown one matches `Any` only.
    #[test]
    fn the_allow_list_matches_the_protocol() {
        let list = AllowList::new([
            entry(AllowedProtocol::Tcp, "10.0.0.1", 22),
            entry(AllowedProtocol::Udp, "10.0.0.2", 53),
            entry(AllowedProtocol::Any, "10.0.0.3", 443),
        ]);
        assert!(connects(&list, Some(Protocol::Tcp), "10.0.0.1:22"));
        assert!(connects(
            &list,
            Some(Protocol::from_number(262)),
            "10.0.0.1:22"
        ));
        assert!(!sends(&list, Some(Protocol::Udp), "10.0.0.1:22"));
        assert!(!connects(&list, Some(Protocol::Other(132)), "10.0.0.1:22"));
        assert!(!connects(&list, None, "10.0.0.1:22"));
        assert!(connects(&list, Some(Protocol::Udp), "10.0.0.2:53"));
        assert!(!connects(&list, Some(Protocol::Tcp), "10.0.0.2:53"));
        assert!(!connects(&list, None, "10.0.0.2:53"));
        for protocol in [
            Some(Protocol::Tcp),
            Some(Protocol::Udp),
            Some(Protocol::Other(132)),
            None,
        ] {
            assert!(connects(&list, protocol, "10.0.0.3:443"), "{protocol:?}");
            assert!(
                list.allows(CallKind::Send, protocol, "10.0.0.3:443".parse().unwrap()),
                "{protocol:?}"
            );
        }
    }

    /// The port and the address must both match an entry.
    #[test]
    fn the_allow_list_matches_the_port_and_the_address() {
        let list = AllowList::new([entry(AllowedProtocol::Any, "10.0.0.1", 443)]);
        assert!(connects(&list, Some(Protocol::Tcp), "10.0.0.1:443"));
        assert!(!connects(&list, Some(Protocol::Tcp), "10.0.0.1:80"));
        assert!(!connects(&list, Some(Protocol::Tcp), "10.0.0.2:443"));
        assert!(!list.allows(
            CallKind::Send,
            Some(Protocol::Udp),
            "10.0.0.1:444".parse().unwrap()
        ));
    }

    /// An IPv4-mapped IPv6 destination matches an IPv4 entry, and a mapped entry
    /// is kept as IPv4; IPv6 entries match IPv6 destinations whatever their scope.
    #[test]
    fn the_allow_list_matches_mapped_and_ipv6_destinations() {
        let list = AllowList::new([
            entry(AllowedProtocol::Tcp, "192.0.2.1", 443),
            entry(AllowedProtocol::Udp, "::ffff:192.0.2.2", 53),
            entry(AllowedProtocol::Any, "fe80::1", 22),
            entry(AllowedProtocol::Tcp, "2001:db8::1", 22),
        ]);
        assert!(connects(
            &list,
            Some(Protocol::Tcp),
            "[::ffff:192.0.2.1]:443"
        ));
        assert!(!sends(&list, Some(Protocol::Udp), "[::ffff:192.0.2.1]:443"));
        assert!(connects(&list, Some(Protocol::Udp), "192.0.2.2:53"));
        assert!(connects(
            &list,
            Some(Protocol::Udp),
            "[::ffff:192.0.2.2]:53"
        ));
        assert!(connects(&list, Some(Protocol::Tcp), "[2001:db8::1]:22"));
        assert!(!connects(&list, Some(Protocol::Tcp), "[2001:db8::2]:22"));
        let scoped = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            22,
            0,
            2,
        ));
        assert!(list.allows(CallKind::Connect, Some(Protocol::Tcp), scoped));
        assert!(connects(&list, None, "[fe80::1]:22"));
        assert!(
            list.entries()
                .any(|entry| entry.address.is_ipv4() && entry.port == 53)
        );
        assert_eq!(
            list.to_string(),
            "TCP:192.0.2.1:443, UDP:192.0.2.2:53, TCP:[2001:db8::1]:22, ANY:[fe80::1]:22"
        );
    }

    /// A UDP `connect` sends nothing: it is allowed when an entry of any protocol
    /// has the address and the port is a port of any entry for that address, or
    /// 0 (glibc's `getaddrinfo` probe). Sends, and other connects, match exactly.
    #[test]
    fn a_udp_connect_is_matched_as_the_getaddrinfo_probe() {
        let list = AllowList::new([
            entry(AllowedProtocol::Tcp, "127.0.0.1", 8080),
            entry(AllowedProtocol::Udp, "127.0.0.1", 9090),
            entry(AllowedProtocol::Tcp, "::1", 22),
        ]);
        let udp = Some(Protocol::Udp);
        let tcp = Some(Protocol::Tcp);
        // The address allowed by another protocol's rule, at its own port.
        assert!(connects(&list, udp, "127.0.0.1:8080"));
        // The port of another rule for the same address.
        assert!(connects(&list, udp, "127.0.0.1:9090"));
        assert!(connects(&list, udp, "[::ffff:127.0.0.1]:8080"));
        // Port 0 is allowed as a probe for any address (the tracer shuts the
        // socket down for writing before `connect`).
        assert!(connects(&list, udp, "127.0.0.1:0"));
        assert!(connects(&list, udp, "[::1]:0"));
        assert!(connects(&list, udp, "127.0.0.2:0"));
        assert!(connects(&list, udp, "[::1]:22"));
        // A non-zero port no rule names.
        assert!(!connects(&list, udp, "127.0.0.1:7070"));
        assert!(!connects(&list, udp, "[::1]:23"));
        // An address no rule names, with a non-zero port.
        assert!(!connects(&list, udp, "127.0.0.2:8080"));
        // A TCP connect to port 0, or to the UDP rule's port.
        assert!(!connects(&list, tcp, "127.0.0.1:0"));
        assert!(!connects(&list, tcp, "127.0.0.1:9090"));
        assert!(connects(&list, tcp, "127.0.0.1:8080"));
        // Another or an unknown protocol gets no probe allowance.
        assert!(!connects(&list, None, "127.0.0.1:0"));
        assert!(!connects(&list, Some(Protocol::Other(132)), "127.0.0.1:0"));
        // Sends stay under the exact match.
        assert!(!sends(&list, udp, "127.0.0.1:8080"));
        assert!(!sends(&list, udp, "127.0.0.1:0"));
        assert!(!sends(&list, udp, "127.0.0.2:0"));
        assert!(sends(&list, udp, "127.0.0.1:9090"));
        // Only an exact match lets the socket send afterwards.
        let at = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        let connect = |protocol, text| list.matches(CallKind::Connect, protocol, at(text));
        assert_eq!(connect(udp, "127.0.0.1:9090"), Some(AllowMatch::Exact));
        assert_eq!(connect(udp, "127.0.0.1:8080"), Some(AllowMatch::Probe));
        assert_eq!(connect(udp, "127.0.0.1:0"), Some(AllowMatch::Probe));
        assert_eq!(connect(udp, "127.0.0.2:0"), Some(AllowMatch::Probe));
        assert_eq!(connect(tcp, "127.0.0.1:8080"), Some(AllowMatch::Exact));
        assert_eq!(connect(udp, "127.0.0.1:7070"), None);
    }

    /// A block allows every address in it, from the first to the last, with its
    /// protocol and port, and not the address just below or just above it.
    #[test]
    fn a_block_matches_every_address_in_it() {
        let list = AllowList::new([
            block(AllowedProtocol::Tcp, "140.82.112.0", 20, 22),
            block(AllowedProtocol::Udp, "2a0a:a440::", 29, 443),
        ]);
        let tcp = Some(Protocol::Tcp);
        let udp = Some(Protocol::Udp);
        for inside in ["140.82.112.0:22", "140.82.115.4:22", "140.82.127.255:22"] {
            assert!(connects(&list, tcp, inside), "{inside}");
        }
        assert!(!connects(&list, tcp, "140.82.111.255:22"));
        assert!(!connects(&list, tcp, "140.82.128.0:22"));
        // Another port, or another protocol.
        assert!(!connects(&list, tcp, "140.82.115.4:23"));
        assert!(!sends(&list, udp, "140.82.115.4:22"));
        assert!(!connects(&list, None, "140.82.115.4:22"));
        // An IPv4-mapped destination matches as IPv4.
        assert!(connects(&list, tcp, "[::ffff:140.82.115.4]:22"));
        // IPv6.
        for inside in [
            "[2a0a:a440::]:443",
            "[2a0a:a441::1]:443",
            "[2a0a:a447:ffff:ffff:ffff:ffff:ffff:ffff]:443",
        ] {
            assert!(sends(&list, udp, inside), "{inside}");
        }
        assert!(!sends(
            &list,
            udp,
            "[2a0a:a43f:ffff:ffff:ffff:ffff:ffff:ffff]:443"
        ));
        assert!(!sends(&list, udp, "[2a0a:a448::]:443"));
        assert!(!sends(&list, tcp, "[2a0a:a441::1]:443"));
        assert_eq!(
            list.to_string(),
            "TCP:140.82.112.0/20:22, UDP:[2a0a:a440::/29]:443"
        );
    }

    /// `/32` and `/128` are one address, `/0` is every address of its family only,
    /// a mapped block is kept as IPv4, and a block keeps only its network address.
    #[test]
    fn full_empty_and_mapped_prefixes() {
        let tcp = Some(Protocol::Tcp);
        let list = AllowList::new([
            block(AllowedProtocol::Tcp, "192.0.2.1", 32, 80),
            block(AllowedProtocol::Tcp, "2001:db8::1", 128, 80),
        ]);
        assert!(connects(&list, tcp, "192.0.2.1:80"));
        assert!(!connects(&list, tcp, "192.0.2.2:80"));
        assert!(!connects(&list, tcp, "192.0.2.0:80"));
        assert!(connects(&list, tcp, "[2001:db8::1]:80"));
        assert!(!connects(&list, tcp, "[2001:db8::2]:80"));
        assert_eq!(list.to_string(), "TCP:192.0.2.1:80, TCP:[2001:db8::1]:80");
        assert!(list.entries().all(|entry| !entry.is_block()));

        let v4 = AllowList::new([block(AllowedProtocol::Any, "0.0.0.0", 0, 443)]);
        assert!(connects(&v4, tcp, "0.0.0.0:443"));
        assert!(connects(&v4, tcp, "255.255.255.255:443"));
        assert!(connects(&v4, tcp, "[::ffff:10.1.2.3]:443"));
        assert!(!connects(&v4, tcp, "[::1]:443"));
        assert!(!connects(&v4, tcp, "10.1.2.3:444"));
        assert_eq!(v4.to_string(), "ANY:0.0.0.0/0:443");

        let v6 = AllowList::new([block(AllowedProtocol::Any, "::", 0, 443)]);
        assert!(connects(&v6, tcp, "[2001:db8::7]:443"));
        assert!(!connects(&v6, tcp, "10.1.2.3:443"));
        assert!(!connects(&v6, tcp, "[::ffff:10.1.2.3]:443"));

        let mapped = AllowList::new([
            block(AllowedProtocol::Tcp, "::ffff:10.0.0.0", 104, 22),
            block(AllowedProtocol::Tcp, "192.0.2.77", 24, 22),
        ]);
        assert_eq!(mapped.to_string(), "TCP:10.0.0.0/8:22, TCP:192.0.2.0/24:22");
        assert!(connects(&mapped, tcp, "10.255.0.1:22"));
        assert!(connects(&mapped, tcp, "192.0.2.200:22"));
    }

    /// The probe rule holds with blocks: a UDP `connect` to an address in a block
    /// of any protocol is allowed at port 0 and at the port of an entry that holds
    /// the address; a UDP send to port 0 stays denied.
    #[test]
    fn the_getaddrinfo_probe_matches_blocks() {
        let list = AllowList::new([
            block(AllowedProtocol::Tcp, "127.0.0.0", 8, 8080),
            block(AllowedProtocol::Tcp, "::", 0, 22),
        ]);
        let udp = Some(Protocol::Udp);
        let at = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        let connect = |text| list.matches(CallKind::Connect, udp, at(text));
        assert_eq!(connect("127.9.9.9:0"), Some(AllowMatch::Probe));
        assert_eq!(connect("127.9.9.9:8080"), Some(AllowMatch::Probe));
        assert_eq!(connect("[::ffff:127.0.0.1]:0"), Some(AllowMatch::Probe));
        assert_eq!(connect("[2001:db8::1]:0"), Some(AllowMatch::Probe));
        assert_eq!(connect("[2001:db8::1]:22"), Some(AllowMatch::Probe));
        assert_eq!(connect("127.9.9.9:22"), None);
        assert_eq!(connect("128.0.0.1:0"), Some(AllowMatch::Probe));
        assert_eq!(connect("128.0.0.1:8080"), None);
        assert!(!sends(&list, udp, "127.9.9.9:0"));
        assert!(!sends(&list, udp, "128.0.0.1:0"));
        assert!(!sends(&list, udp, "127.9.9.9:8080"));
        assert!(!connects(&list, Some(Protocol::Tcp), "127.9.9.9:0"));
        assert!(connects(&list, Some(Protocol::Tcp), "127.9.9.9:8080"));
    }

    /// The peer of an allowed `connect` matches its destination only with the same
    /// address and port; a mapped address compares as IPv4, and the scope of an
    /// IPv6 address is ignored.
    #[test]
    fn a_peer_matches_its_destination_by_address_and_port() {
        let at = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        assert!(same_peer(at("127.0.0.1:443"), at("127.0.0.1:443")));
        assert!(!same_peer(at("127.0.0.1:443"), at("127.0.0.1:444")));
        assert!(!same_peer(at("127.0.0.1:443"), at("127.0.0.2:443")));
        assert!(same_peer(at("127.0.0.1:443"), at("[::ffff:127.0.0.1]:443")));
        assert!(same_peer(at("[::ffff:127.0.0.1]:443"), at("127.0.0.1:443")));
        assert!(!same_peer(at("[::ffff:127.0.0.1]:443"), at("127.0.0.1:80")));
        assert!(!same_peer(at("[::1]:22"), at("127.0.0.1:22")));
        let scoped = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            22,
            0,
            2,
        ));
        assert!(same_peer(at("[fe80::1]:22"), scoped));
    }

    /// A peer mismatch shows the destination, the peer and its reason.
    #[test]
    fn a_peer_mismatch_shows_both_addresses() {
        let denial = NetworkDenial {
            system_call: "connect".to_owned(),
            protocol: Some(Protocol::Tcp),
            destination: Some("127.0.0.1:443".parse().unwrap()),
            peer: Some("127.0.0.1:444".parse().unwrap()),
            program: None,
            pid: 42,
            reason: DenialReason::PeerMismatch,
        };
        assert_eq!(
            denial.to_string(),
            "connect to TCP 127.0.0.1:443 (reached 127.0.0.1:444) (process 42): peer not the \
             allowed destination"
        );
    }

    /// A changed redirect shows the destination and its reason.
    #[test]
    fn a_changed_redirect_shows_its_reason() {
        let denial = NetworkDenial {
            system_call: "sendto".to_owned(),
            protocol: Some(Protocol::Udp),
            destination: Some("192.0.2.53:53".parse().unwrap()),
            peer: None,
            program: None,
            pid: 42,
            reason: DenialReason::RedirectChanged,
        };
        assert_eq!(
            denial.to_string(),
            "sendto to UDP 192.0.2.53:53 (process 42): redirected destination changed during the \
             call"
        );
    }

    /// A soft refusal shows its target, then its kind, for each kind, and
    /// refusals sort by kind, then by target.
    #[test]
    fn a_soft_refusal_displays_its_target_and_kind() {
        let socket = SoftRefusal {
            kind: RefusalKind::ResolverSocket,
            target: Connection::UnixPath(path("/run/nscd/socket"), None),
        };
        assert_eq!(
            socket.to_string(),
            "Unix socket /run/nscd/socket refused softly: resolver socket"
        );
        let at = |kind, address: &str| {
            SoftRefusal {
                kind,
                target: Connection::Ip(address.parse().unwrap(), Some(Protocol::Tcp)),
            }
        };
        let encrypted = at(RefusalKind::EncryptedDns, "192.0.2.1:853");
        assert_eq!(
            encrypted.to_string(),
            "192.0.2.1:853 refused softly: encrypted DNS"
        );
        let no_endpoint = at(RefusalKind::NoEndpoint, "[2001:db8::1]:53");
        assert_eq!(
            no_endpoint.to_string(),
            "[2001:db8::1]:53 refused softly: no DNS endpoint"
        );
        let unwritten = at(RefusalKind::MemoryNotWritten, "192.0.2.1:53");
        assert_eq!(
            unwritten.to_string(),
            "192.0.2.1:53 refused softly: memory not written"
        );
        let unix = SoftRefusal {
            kind: RefusalKind::UnixSocket,
            target: Connection::UnixPath(path("/tmp/s"), None),
        };
        assert_eq!(
            unix.to_string(),
            "Unix socket /tmp/s refused softly: Unix socket not allowed"
        );
        let sorted: Vec<_> = BTreeSet::from([
            unwritten.clone(),
            no_endpoint.clone(),
            unix.clone(),
            encrypted.clone(),
            socket.clone(),
        ])
        .into_iter()
        .collect();
        assert_eq!(sorted, [socket, unix, encrypted, no_endpoint, unwritten]);
    }

    /// A socket policy that allows the one path it holds.
    #[derive(Debug)]
    struct OnePath(AbsolutePath);

    impl SocketPolicy for OnePath {
        fn allows(
            &self,
            socket: &Connection,
        ) -> bool {
            matches!(socket, Connection::UnixPath(path, _) if *path == self.0)
        }
    }

    /// Socket accesses are equal by mode, and an `Allow` only to one with the
    /// same policy object; `Deny` is the default. `Deny` allows nothing,
    /// `AllowAll` everything, and `Allow` what its policy allows.
    #[test]
    fn socket_accesses_compare_allow_by_identity() {
        let policy: Arc<dyn SocketPolicy> = Arc::new(OnePath(path("/tmp/s")));
        let same: Arc<dyn SocketPolicy> = Arc::new(OnePath(path("/tmp/s")));
        let allow = SocketAccess::Allow(Arc::clone(&policy));
        assert_eq!(SocketAccess::default(), SocketAccess::Deny);
        assert_eq!(SocketAccess::AllowAll, SocketAccess::AllowAll);
        assert_ne!(SocketAccess::Deny, SocketAccess::AllowAll);
        assert_eq!(allow, SocketAccess::Allow(Arc::clone(&policy)));
        assert_eq!(allow, allow.clone());
        assert_ne!(allow, SocketAccess::Allow(same));
        assert_ne!(allow, SocketAccess::Deny);
        let listed = Connection::UnixPath(path("/tmp/s"), None);
        let other = Connection::UnixPath(path("/tmp/t"), None);
        let named = Connection::UnixAbstract(b"s".to_vec());
        assert!(allow.allows(&listed));
        assert!(!allow.allows(&other));
        assert!(!allow.allows(&named));
        assert!(!SocketAccess::Deny.allows(&listed));
        assert!(SocketAccess::AllowAll.allows(&named));
    }

    /// A redirect that always gives the IPv4 loopback endpoint.
    #[derive(Debug)]
    struct LoopbackRedirect;

    impl DnsRedirect for LoopbackRedirect {
        fn endpoint(
            &self,
            _protocol: Protocol,
            server: std::net::SocketAddr,
        ) -> Option<std::net::SocketAddr> {
            server.is_ipv4().then(|| "127.0.0.1:5353".parse().unwrap())
        }
    }

    /// Two redirects are equal only when they are the same object.
    #[test]
    fn redirects_compare_by_identity() {
        let one: Arc<dyn DnsRedirect> = Arc::new(LoopbackRedirect);
        let other: Arc<dyn DnsRedirect> = Arc::new(LoopbackRedirect);
        assert_eq!(Some(Arc::clone(&one)), Some(Arc::clone(&one)));
        assert_ne!(Some(Arc::clone(&one)), Some(other));
        assert_eq!(
            one.endpoint(Protocol::Udp, "192.0.2.1:53".parse().unwrap()),
            Some("127.0.0.1:5353".parse().unwrap())
        );
        assert_eq!(
            one.endpoint(Protocol::Udp, "[2001:db8::1]:53".parse().unwrap()),
            None
        );
    }

    /// The empty list allows nothing.
    #[test]
    fn the_empty_allow_list_allows_nothing() {
        let list = AllowList::default();
        assert!(list.is_empty());
        assert!(!connects(&list, Some(Protocol::Tcp), "127.0.0.1:443"));
        assert!(!connects(&list, None, "[::1]:443"));
        assert_eq!(list.to_string(), "nothing");
        assert_ne!(
            NetworkAccess::Allow(Arc::new(LiveAllowList::new(list))),
            NetworkAccess::Deny
        );
    }

    /// A denial displays on one line, with the protocol only when it is known,
    /// for IPv4 and IPv6 destinations, and says when the destination is unknown,
    /// never showing a made-up one.
    #[test]
    fn a_denial_displays_on_one_line() {
        let mut denial = NetworkDenial {
            system_call: "connect".to_owned(),
            protocol: Some(Protocol::Tcp),
            destination: Some("192.0.2.1:443".parse().unwrap()),
            peer: None,
            program: Some(path("/usr/bin/curl")),
            pid: 42,
            reason: DenialReason::NotAllowed,
        };
        assert_eq!(
            denial.to_string(),
            "connect to TCP 192.0.2.1:443 by /usr/bin/curl (process 42): not allowed"
        );
        denial.protocol = None;
        assert_eq!(
            denial.to_string(),
            "connect to 192.0.2.1:443 by /usr/bin/curl (process 42): not allowed"
        );
        denial.system_call = "sendto".to_owned();
        denial.destination = Some("[2001:db8::1]:53".parse().unwrap());
        denial.protocol = Some(Protocol::Udp);
        denial.program = None;
        denial.reason = DenialReason::NonNativeCall {
            detail: "int 0x80".to_owned(),
        };
        assert_eq!(
            denial.to_string(),
            "sendto to UDP [2001:db8::1]:53 (process 42): non-native call (int 0x80)"
        );
        denial.protocol = None;
        denial.peer = Some("[2001:db8::2]:53".parse().unwrap());
        assert_eq!(
            denial.to_string(),
            "sendto to [2001:db8::1]:53 (reached [2001:db8::2]:53) (process 42): non-native call \
             (int 0x80)"
        );
        denial.system_call = "connect".to_owned();
        denial.peer = None;
        denial.destination = None;
        assert_eq!(
            denial.to_string(),
            "connect to an unknown destination (process 42): non-native call (int 0x80)"
        );
        denial.protocol = Some(Protocol::Tcp);
        denial.program = Some(path("/usr/bin/curl"));
        denial.reason = DenialReason::UnreadDestination {
            detail: "could not read memory at 0x1000".to_owned(),
        };
        assert_eq!(
            denial.to_string(),
            "connect to an unknown TCP destination by /usr/bin/curl (process 42): destination \
             not read (could not read memory at 0x1000)"
        );
        denial.system_call = "sendto".to_owned();
        denial.protocol = None;
        denial.reason = DenialReason::UnspecifiedFamily;
        assert_eq!(
            denial.to_string(),
            "sendto to an unknown destination by /usr/bin/curl (process 42): unspecified address \
             family"
        );
    }

    /// A tracer that runs nothing and implements only the required methods, so the
    /// error-name query gives its default answer.
    struct Unnamed;

    impl Tracer for Unnamed {
        fn run(
            &self,
            _request: &RunRequest,
            _echo: &dyn EchoSink,
            _cancel: &Cancellation,
        ) -> Result<RunResult, TraceError> {
            Err(TraceError::Tracer {
                message: "the test tracer runs nothing".to_owned(),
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

    /// The default error name is `errno` and the number.
    #[test]
    fn the_default_error_name_is_errno_and_the_number() {
        assert_eq!(Unnamed.error_name(2), "errno 2");
        assert_eq!(Unnamed.error_name(200), "errno 200");
        assert_eq!(Unnamed.error_name(-1), "errno -1");
        assert_eq!(unnamed_error(512), "errno 512");
    }

    /// A failed start carries the tree of its one process when it has one, and a
    /// failure of the tracer has none.
    #[test]
    fn failed_starts_carry_their_tree() {
        let request = tool_request();
        let mut accesses = Accesses::new();
        accesses.record(request.program.clone(), AccessKind::Probe);
        let tree = ProcessTree::of_request(&request, &accesses, None);
        let not_found = TraceError::ProgramNotFound {
            program: request.program.clone(),
            accesses: accesses.clone(),
            tree: Some(tree.clone()),
        };
        assert_eq!(not_found.tree(), Some(&tree));
        let not_executable = TraceError::ProgramNotExecutable {
            program: request.program.clone(),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
            accesses: accesses.clone(),
            tree: Some(tree.clone()),
        };
        assert_eq!(not_executable.tree(), Some(&tree));
        let start_failed = TraceError::StartFailed {
            program: request.program,
            source: io::Error::from(io::ErrorKind::OutOfMemory),
            accesses,
            tree: None,
        };
        assert_eq!(start_failed.tree(), None);
        let tracer = TraceError::Tracer {
            message: "failed".to_owned(),
            source: None,
        };
        assert_eq!(tracer.tree(), None);
    }
}
