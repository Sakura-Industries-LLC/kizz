// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The contents of step records.
//!
//! A [`StepRecord`] holds what kizz knows about one run of a step: the full step
//! specification, every [`Observation`] with its recorded [`PathState`], how the
//! command ended, its raw captured output, how long it ran, when it ran, why it
//! ran, and the tasks that own it.
//!
//! Every type here is encoded by the rules of "Step keys": definite lengths, fields
//! in a fixed order, and maps sorted by key. Paths and names are byte strings, so
//! paths that are not UTF-8 survive unchanged.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
};

use minicbor::{Decode, Decoder, Encode, Encoder, bytes::ByteArray, decode, encode};

use crate::{
    machine::{MachineChange, MachineStateRecord},
    records::{Family, Record, StepKey, TaskId},
    stamp::Stamp,
};

/// Encodes and decodes a path as a CBOR byte string of its bytes.
pub(crate) mod path_bytes {
    use std::{
        ffi::OsStr,
        os::unix::ffi::OsStrExt as _,
        path::{Path, PathBuf},
    };

    use minicbor::{Decoder, Encoder, decode::Error as DecodeError, encode::Error as EncodeError};

    /// Encodes `path` as a byte string.
    pub fn encode<C, W: minicbor::encode::Write, P: AsRef<Path>>(
        path: &P,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        e.bytes(path.as_ref().as_os_str().as_bytes())?.ok()
    }

    /// Decodes a path from a byte string.
    pub fn decode<C>(
        d: &mut Decoder<'_>,
        _ctx: &mut C,
    ) -> Result<PathBuf, DecodeError> {
        Ok(PathBuf::from(OsStr::from_bytes(d.bytes()?)))
    }
}

/// Encodes and decodes an optional path as a CBOR byte string of its bytes, or
/// leaves it out: a missing field decodes as `None`, and `None` is not written
/// when it is the last field, so a record without it keeps its encoding.
#[allow(
    clippy::ref_option,
    clippy::option_option,
    clippy::unnecessary_wraps,
    reason = "the derive passes the field by reference and expects an optional nil"
)]
pub(crate) mod path_option {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _, path::PathBuf};

    use minicbor::{
        Decoder, Encoder, data::Type, decode::Error as DecodeError, encode::Error as EncodeError,
    };

    /// Encodes `path` as a byte string, or `null` for `None`.
    pub fn encode<C, W: minicbor::encode::Write>(
        path: &Option<PathBuf>,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        match path {
            Some(path) => e.bytes(path.as_os_str().as_bytes())?.ok(),
            None => e.null()?.ok(),
        }
    }

    /// Decodes a path from a byte string, or `None` from `null`.
    pub fn decode<C>(
        d: &mut Decoder<'_>,
        _ctx: &mut C,
    ) -> Result<Option<PathBuf>, DecodeError> {
        if d.datatype()? == Type::Null {
            d.null()?;
            return Ok(None);
        }
        Ok(Some(PathBuf::from(OsStr::from_bytes(d.bytes()?))))
    }

    /// Whether `path` is `None`, which is left out.
    pub const fn is_nil(path: &Option<PathBuf>) -> bool {
        path.is_none()
    }

    /// The value of a missing field: `None`.
    pub const fn nil() -> Option<Option<PathBuf>> {
        Some(None)
    }
}

/// Encodes and decodes a list of paths as a definite-length CBOR array of byte
/// strings, one per path.
pub(crate) mod path_list {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _, path::PathBuf};

    use minicbor::{Decoder, Encoder, decode::Error as DecodeError, encode::Error as EncodeError};

    /// Encodes `paths` as an array of byte strings.
    pub fn encode<C, W: minicbor::encode::Write, P: AsRef<[PathBuf]>>(
        paths: &P,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        let paths = paths.as_ref();
        e.array(u64::try_from(paths.len()).unwrap_or(u64::MAX))?;
        for path in paths {
            e.bytes(path.as_os_str().as_bytes())?;
        }
        Ok(())
    }

    /// Decodes a list of paths from an array of byte strings.
    pub fn decode<C>(
        d: &mut Decoder<'_>,
        _ctx: &mut C,
    ) -> Result<Vec<PathBuf>, DecodeError> {
        let Some(len) = d.array()? else {
            return Err(DecodeError::message("a path list has a definite length"));
        };
        let mut paths = Vec::new();
        for _ in 0..len {
            paths.push(PathBuf::from(OsStr::from_bytes(d.bytes()?)));
        }
        Ok(paths)
    }
}

/// A BLAKE3 hash: of a file's content, of a directory's entries, or of a task
/// program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentHash(pub [u8; 32]);

impl fmt::Display for ContentHash {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl<C> Encode<C> for ContentHash {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(&self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for ContentHash {
    fn decode(
        d: &mut Decoder<'b>,
        ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        ByteArray::<32>::decode(d, ctx).map(|bytes| Self(bytes.into()))
    }
}

/// How a step captured its output, as its specification gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum Capture {
    /// Standard output and standard error separately.
    #[n(0)]
    Split,
    /// Both streams through one pipe, in exact order.
    #[n(1)]
    Merged,
}

/// The full specification of a step, as its `run()` call gave it, with the values
/// that place it in its task: the task program hash and the occurrence number.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command options mirror the Starlark API"
)]
pub struct StepSpecRecord {
    /// The hash of the task program: its block and every module it loads.
    #[n(0)]
    pub program_hash: ContentHash,
    /// The absolute working directory.
    #[cbor(n(1), with = "path_bytes")]
    pub cwd: PathBuf,
    /// The argument vector as run: the program, then its arguments, each string as
    /// written, after the expansion of any lists and tuples.
    #[n(2)]
    pub argv: Vec<String>,
    /// The exact environment passed to the process, sorted by name.
    #[n(3)]
    pub env: BTreeMap<String, String>,
    /// The text for standard input, or `None` for `/dev/null`, bytes or a file.
    #[n(4)]
    pub stdin: Option<String>,
    /// How the output was captured.
    #[n(5)]
    pub capture: Capture,
    /// Whether output was also echoed live.
    #[n(6)]
    pub stream: bool,
    /// Whether the step runs on every build.
    #[n(7)]
    pub always: bool,
    /// The ignore patterns, as written.
    #[n(8)]
    pub ignore: Vec<String>,
    /// The `track` patterns, as written.
    #[n(9)]
    pub track: Vec<String>,
    /// The acceptable exit codes, or `None` when the exit status never fails the
    /// task.
    #[n(10)]
    pub expect: Option<Vec<i32>>,
    /// The number of identical commands earlier in the same task run.
    #[n(11)]
    pub occurrence: u32,
    /// Whether a different modification or change time of a file or directory that
    /// the step read, ran, listed, or checked is a change.
    #[n(12)]
    pub timestamps: bool,
    /// The names of the parts of the machine state that count as an input of the
    /// step, as `run(..., machine = [...])` gave them, sorted and without repeats.
    #[n(13)]
    pub machine: Vec<String>,
    /// Whether dependency tracing was explicitly disabled. Such steps are never cache
    /// hits.
    #[n(14)]
    pub untraced: bool,
    /// Whether the command was marked interactive: it had the terminal, nothing of
    /// its output was captured, and it is never a cache hit.
    #[n(15)]
    pub interactive: bool,
    /// The bytes for standard input, when `stdin` was bytes; `None` otherwise and
    /// in a record written before the field existed.
    #[cbor(n(16), with = "minicbor::bytes")]
    pub stdin_bytes: Option<Vec<u8>>,
    /// The absolute path of the file that was the standard input, when `stdin`
    /// was a `file`; `None` otherwise and in a record written before the field
    /// existed.
    #[cbor(n(17), with = "path_option")]
    pub stdin_file: Option<PathBuf>,
    /// The reason that `run(inline_shell_reason=...)` gave for running a shell
    /// with an inline script, trimmed; `None` when none was given and in a record
    /// written before the field existed. It is never part of the step key.
    #[n(18)]
    pub inline_shell_reason: Option<String>,
}

/// The combined kinds of access a step made to one path, one bit per kind.
///
/// The bits follow the order of the tracer interface's access kinds: read, probe,
/// list, write, exec, xattr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Encode, Decode)]
#[cbor(transparent)]
pub struct AccessBits(#[n(0)] pub u8);

impl AccessBits {
    /// The path was run as a program.
    pub const EXEC: u8 = 0b0001_0000;
    /// A directory's entries were read.
    pub const LIST: u8 = 0b0000_0100;
    /// Existence or metadata was checked, including a lookup that found nothing.
    pub const PROBE: u8 = 0b0000_0010;
    /// Content was read.
    pub const READ: u8 = 0b0000_0001;
    /// The path was created, modified, renamed, removed, or had its metadata changed.
    pub const WRITE: u8 = 0b0000_1000;
    /// The path's extended attributes were read or listed.
    pub const XATTR: u8 = 0b0010_0000;

    /// Whether every bit of `bit` is set.
    #[must_use]
    pub const fn contains(
        self,
        bit: u8,
    ) -> bool {
        self.0 & bit == bit
    }
}

/// The permission bits of a mode: the low twelve bits, the set-user-ID,
/// set-group-ID, and sticky bits included.
pub const PERMISSION_BITS: u32 = 0o7777;

/// The permission bits of `mode`, without its file type.
#[must_use]
pub const fn permission_bits(mode: u32) -> u32 {
    mode & PERMISSION_BITS
}

/// The owner of a file or directory: its user and group numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub struct Owner {
    /// The user number.
    #[n(0)]
    pub uid: u32,
    /// The group number.
    #[n(1)]
    pub gid: u32,
}

impl fmt::Display for Owner {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{}:{}", self.uid, self.gid)
    }
}

/// The modification and change times of a regular file or a directory, in
/// nanoseconds since the Unix epoch. Access times are never recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub struct Times {
    /// The modification time.
    #[n(0)]
    pub mtime_nanos: i64,
    /// The change time.
    #[n(1)]
    pub ctime_nanos: i64,
}

/// Write a time in nanoseconds since the Unix epoch as seconds with nine decimals.
fn write_time(
    f: &mut fmt::Formatter<'_>,
    nanos: i64,
) -> fmt::Result {
    f.write_str(&time_text(nanos))
}

/// A time in nanoseconds since the Unix epoch as seconds with nine decimals, such
/// as `1764756131.000000000`.
#[must_use]
pub fn time_text(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let magnitude = nanos.unsigned_abs();
    format!(
        "{sign}{}.{:09}",
        magnitude / 1_000_000_000,
        magnitude % 1_000_000_000
    )
}

/// One field of a regular file's metadata that differs between a recorded and a
/// current [`FileMeta`], with both values as text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldChange {
    /// The field's name: `size`, `modified`, `changed`, `inode`, `device`, `mode`,
    /// or `owner`.
    pub name: &'static str,
    /// The recorded value.
    pub old: String,
    /// The current value.
    pub new: String,
}

/// The metadata of a regular file that a cache check compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub struct FileMeta {
    /// The size in bytes.
    #[n(0)]
    pub size: u64,
    /// The modification time, in nanoseconds since the Unix epoch.
    #[n(1)]
    pub mtime_nanos: i64,
    /// The change time, in nanoseconds since the Unix epoch.
    #[n(2)]
    pub ctime_nanos: i64,
    /// The inode number.
    #[n(3)]
    pub inode: u64,
    /// The device number.
    #[n(4)]
    pub device: u64,
    /// The mode: the file type and permission bits.
    #[n(5)]
    pub mode: u32,
    /// The owner.
    #[n(6)]
    pub owner: Owner,
}

impl FileMeta {
    /// The modification and change times.
    #[must_use]
    pub const fn times(&self) -> Times {
        Times {
            mtime_nanos: self.mtime_nanos,
            ctime_nanos: self.ctime_nanos,
        }
    }

    /// The fields that differ from this recorded metadata to `new`, in a fixed
    /// order: `size`, `modified`, `changed`, `inode`, `device`, `mode` (the
    /// permission bits, four octal digits), and `owner` (`uid:gid`). Times are
    /// written as [`time_text`] writes them. No field differs when both are equal.
    #[must_use]
    pub fn changed_fields(
        &self,
        new: &Self,
    ) -> Vec<FieldChange> {
        let mut fields = Vec::new();
        let mut push = |name: &'static str, differs: bool, old: String, new: String| {
            if differs {
                fields.push(FieldChange { name, old, new });
            }
        };
        push(
            "size",
            self.size != new.size,
            self.size.to_string(),
            new.size.to_string(),
        );
        push(
            "modified",
            self.mtime_nanos != new.mtime_nanos,
            time_text(self.mtime_nanos),
            time_text(new.mtime_nanos),
        );
        push(
            "changed",
            self.ctime_nanos != new.ctime_nanos,
            time_text(self.ctime_nanos),
            time_text(new.ctime_nanos),
        );
        push(
            "inode",
            self.inode != new.inode,
            self.inode.to_string(),
            new.inode.to_string(),
        );
        push(
            "device",
            self.device != new.device,
            self.device.to_string(),
            new.device.to_string(),
        );
        let (old_bits, new_bits) = (permission_bits(self.mode), permission_bits(new.mode));
        push(
            "mode",
            old_bits != new_bits,
            format!("{old_bits:04o}"),
            format!("{new_bits:04o}"),
        );
        push(
            "owner",
            self.owner != new.owner,
            self.owner.to_string(),
            new.owner.to_string(),
        );
        fields
    }
}

/// The type of a directory entry, as the listing reports it, without following
/// symbolic links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum EntryKind {
    /// A regular file.
    #[n(0)]
    File,
    /// A directory.
    #[n(1)]
    Directory,
    /// A symbolic link.
    #[n(2)]
    Symlink,
    /// A block device.
    #[n(3)]
    BlockDevice,
    /// A character device.
    #[n(4)]
    CharDevice,
    /// A FIFO.
    #[n(5)]
    Fifo,
    /// A socket.
    #[n(6)]
    Socket,
    /// A type the listing could not determine.
    #[n(7)]
    Unknown,
}

impl EntryKind {
    /// The byte that stands for this kind in a listing hash.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::File => 0,
            Self::Directory => 1,
            Self::Symlink => 2,
            Self::BlockDevice => 3,
            Self::CharDevice => 4,
            Self::Fifo => 5,
            Self::Socket => 6,
            Self::Unknown => 7,
        }
    }
}

/// One entry of a listed directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub struct DirEntry {
    /// The entry's name, as bytes.
    #[cbor(n(0), with = "minicbor::bytes")]
    pub name: Vec<u8>,
    /// The entry's type.
    #[n(1)]
    pub kind: EntryKind,
}

/// The recorded contents of a listed directory, in the order the file system
/// returned its entries when kizz read it. Entry inode numbers are not recorded.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct Listing {
    /// The hash of the entry names and types, in the order the file system
    /// returned them.
    #[n(0)]
    pub hash: ContentHash,
    /// The entries, in the order the file system returned them, when there are at
    /// most [`MAX_LISTED_NAMES`]; `None` above that.
    #[n(1)]
    pub entries: Option<Vec<DirEntry>>,
    /// The hash of the same entries sorted by name and type, which tells a change
    /// of order alone from a change of entries, in a directory of any size.
    #[n(2)]
    pub sorted_hash: ContentHash,
}

/// The most entries a listed directory may have for its names to be kept.
pub const MAX_LISTED_NAMES: usize = 1_000;

/// A device, FIFO, or socket, which is recorded by type only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum SpecialKind {
    /// A block device.
    #[n(0)]
    BlockDevice,
    /// A character device.
    #[n(1)]
    CharDevice,
    /// A FIFO.
    #[n(2)]
    Fifo,
    /// A socket.
    #[n(3)]
    Socket,
    /// A type that is none of the others.
    #[n(4)]
    Other,
}

/// What is at a path, as a type change names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum PathType {
    /// A regular file.
    #[n(0)]
    File,
    /// A directory.
    #[n(1)]
    Directory,
    /// A symbolic link.
    #[n(2)]
    Symlink,
    /// A block device.
    #[n(3)]
    BlockDevice,
    /// A character device.
    #[n(4)]
    CharDevice,
    /// A FIFO.
    #[n(5)]
    Fifo,
    /// A socket.
    #[n(6)]
    Socket,
    /// A type that is none of the others.
    #[n(7)]
    Other,
    /// Something whose state could not be read.
    #[n(8)]
    Unreadable,
}

impl PathType {
    /// Every type, in the order of their names below.
    pub const ALL: [Self; 9] = [
        Self::File,
        Self::Directory,
        Self::Symlink,
        Self::BlockDevice,
        Self::CharDevice,
        Self::Fifo,
        Self::Socket,
        Self::Other,
        Self::Unreadable,
    ];

    /// The name of the type: `file`, `directory`, `symlink`, `block device`,
    /// `character device`, `fifo`, `socket`, `other`, or `unreadable`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::BlockDevice => "block device",
            Self::CharDevice => "character device",
            Self::Fifo => "fifo",
            Self::Socket => "socket",
            Self::Other => "other",
            Self::Unreadable => "unreadable",
        }
    }

    /// The type of a device, FIFO, or socket.
    #[must_use]
    pub const fn of_special(kind: SpecialKind) -> Self {
        match kind {
            SpecialKind::BlockDevice => Self::BlockDevice,
            SpecialKind::CharDevice => Self::CharDevice,
            SpecialKind::Fifo => Self::Fifo,
            SpecialKind::Socket => Self::Socket,
            SpecialKind::Other => Self::Other,
        }
    }

    /// The type of a recorded state, or `None` for nothing at the path and for an
    /// untracked path.
    #[must_use]
    pub const fn of_state(state: &PathState) -> Option<Self> {
        match state {
            PathState::Absent | PathState::Untracked => None,
            PathState::File { .. } => Some(Self::File),
            PathState::Directory { .. } => Some(Self::Directory),
            PathState::Symlink { .. } => Some(Self::Symlink),
            PathState::Special { kind } => Some(Self::of_special(*kind)),
            PathState::Inaccessible { .. } => Some(Self::Unreadable),
        }
    }
}

impl fmt::Display for PathType {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The state of a touched path when its step finished.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum PathState {
    /// Nothing exists at the path.
    #[n(0)]
    Absent,
    /// A regular file: its metadata, and the hash of its content when it was read
    /// or run as a program. A file that was only checked or written is never
    /// hashed.
    #[n(1)]
    File {
        /// The metadata.
        #[n(0)]
        meta: FileMeta,
        /// The hash of the content, when the file was read or run.
        #[n(1)]
        hash: Option<ContentHash>,
    },
    /// A directory: its mode, owner, and times, and its listing, in the order the
    /// file system returned its entries, when it was listed.
    #[n(2)]
    Directory {
        /// The mode: the file type and permission bits.
        #[n(0)]
        mode: u32,
        /// The owner.
        #[n(1)]
        owner: Owner,
        /// The listing, when the directory was listed.
        #[n(2)]
        listing: Option<Listing>,
        /// The modification and change times.
        #[n(3)]
        times: Times,
    },
    /// A symbolic link: its target, and the state of what it points to.
    #[n(3)]
    Symlink {
        /// The link's target, as stored in the link.
        #[cbor(n(0), with = "path_bytes")]
        target: PathBuf,
        /// The state of what the link points to, following every link.
        #[n(1)]
        pointee: Box<PathState>,
    },
    /// A device, FIFO, or socket: its type only.
    #[n(4)]
    Special {
        /// The type.
        #[n(0)]
        kind: SpecialKind,
    },
    /// A path under `/proc` or `/sys` that no `track` pattern matched: the access is
    /// recorded, but its state is not, and it is never compared.
    #[n(5)]
    Untracked,
    /// The path exists but its state could not be read.
    #[n(6)]
    Inaccessible {
        /// The operating system's error number.
        #[n(0)]
        errno: i32,
    },
}

/// One extended attribute of a path: its name, and a BLAKE3 hash of its value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub struct Attribute {
    /// The attribute's name, as bytes, such as `user.origin`.
    #[cbor(n(0), with = "minicbor::bytes")]
    pub name: Vec<u8>,
    /// The BLAKE3 hash of the attribute's value.
    #[n(1)]
    pub hash: ContentHash,
}

/// The extended attributes recorded with a path whose attributes a step read or
/// listed: those of the path itself and, for a symbolic link, those of what it
/// points to, each sorted by name. A file system without attributes records none.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub struct Attributes {
    /// The path's own attributes, without following a final symbolic link, sorted
    /// by name, or `None` when they could not be read, as when nothing is at the
    /// path.
    #[n(0)]
    pub own: Option<Vec<Attribute>>,
    /// For a symbolic link, the attributes of what it points to, following every
    /// link, sorted by name; `None` for a path that is not a symbolic link, or when
    /// they could not be read, as for a link that points to nothing.
    #[n(1)]
    pub pointee: Option<Vec<Attribute>>,
}

/// One path a step touched, how it touched it, and its state when the step
/// finished.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct Observation {
    /// The absolute path.
    #[cbor(n(0), with = "path_bytes")]
    pub path: PathBuf,
    /// The combined kinds of access.
    #[n(1)]
    pub access: AccessBits,
    /// Whether the path is under `/proc` or `/sys` and a `track` pattern matched it,
    /// so its content counts as an input.
    #[n(2)]
    pub tracked: bool,
    /// The state of the path when the step finished.
    #[n(3)]
    pub state: PathState,
    /// The extended attributes of the path when the step finished, part of its
    /// state, recorded when the step read or listed them (the xattr kind); `None`
    /// for any other path, and for a path under `/proc` or `/sys` that no `track`
    /// pattern matched.
    #[n(4)]
    pub attributes: Option<Attributes>,
}

/// How a recorded step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub enum StepExit {
    /// The command exited with this exit code.
    #[n(0)]
    Exited {
        /// The exit code.
        #[n(0)]
        code: i32,
    },
    /// A signal with this number killed the command.
    #[n(1)]
    Signaled {
        /// The signal number.
        #[n(0)]
        signal: i32,
    },
    /// The program was not found, so the command never started.
    #[n(2)]
    ProgramNotFound,
    /// The program exists but is not executable, so the command never started.
    #[n(3)]
    ProgramNotExecutable,
    /// The command could not start, for a reason other than a missing or
    /// non-executable program, so its result is not cached.
    #[n(4)]
    NotStarted,
}

/// A step's raw captured output, exactly as the command wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum RecordedOutput {
    /// Standard output and standard error separately.
    #[n(0)]
    Split {
        /// Standard output.
        #[cbor(n(0), with = "minicbor::bytes")]
        stdout: Vec<u8>,
        /// Standard error.
        #[cbor(n(1), with = "minicbor::bytes")]
        stderr: Vec<u8>,
    },
    /// Both streams, in exact order.
    #[n(1)]
    Merged {
        /// The interleaved output.
        #[cbor(n(0), with = "minicbor::bytes")]
        output: Vec<u8>,
    },
}

/// What changed about one recorded path, as a cache check found it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub enum Change {
    /// Something exists where nothing did.
    #[n(0)]
    Appeared,
    /// Nothing exists where something did.
    #[n(1)]
    Disappeared,
    /// The type changed, such as a file that became a directory, or the path can or
    /// can no longer be read. Both types are named when the check knows them;
    /// otherwise, as when a listing or a hash fails, both are `None`.
    #[n(2)]
    Type {
        /// What was at the path.
        #[n(0)]
        old: Option<PathType>,
        /// What is at the path now.
        #[n(1)]
        new: Option<PathType>,
    },
    /// A regular file's or a directory's permission bits changed, found without
    /// hashing.
    #[n(8)]
    Permissions {
        /// The recorded permission bits.
        #[n(0)]
        old: u32,
        /// The current permission bits.
        #[n(1)]
        new: u32,
    },
    /// A regular file's or a directory's owner changed, found without hashing.
    #[n(9)]
    Owner {
        /// The recorded owner.
        #[n(0)]
        old: Owner,
        /// The current owner.
        #[n(1)]
        new: Owner,
    },
    /// A regular file's or a directory's modification or change time changed, found
    /// without hashing, for a step run with `timestamps`.
    #[n(10)]
    Timestamps {
        /// The recorded times.
        #[n(0)]
        old: Times,
        /// The current times.
        #[n(1)]
        new: Times,
    },
    /// A regular file's size changed, found without hashing.
    #[n(3)]
    Size {
        /// The recorded size in bytes.
        #[n(0)]
        old: u64,
        /// The current size in bytes.
        #[n(1)]
        new: u64,
    },
    /// A regular file that was read has the same size and different content, found
    /// by hashing.
    #[n(4)]
    Content,
    /// A regular file that was neither read nor run, and so has no hash, and that
    /// is not a tracked `/proc` or `/sys` path, has different metadata: every field
    /// is compared, and both the recorded and the current metadata are kept.
    #[n(5)]
    Metadata {
        /// The recorded metadata.
        #[n(0)]
        old: FileMeta,
        /// The current metadata.
        #[n(1)]
        new: FileMeta,
    },
    /// The entries of a listed directory changed. The entries that appeared,
    /// disappeared, or changed type are named when both listings kept their
    /// entries; otherwise all three lists are empty.
    #[n(6)]
    Entries {
        /// The entries that appeared, sorted by name.
        #[n(0)]
        appeared: Vec<DirEntry>,
        /// The entries that disappeared, as recorded, sorted by name.
        #[n(1)]
        disappeared: Vec<DirEntry>,
        /// The entries whose type changed, with their current type, sorted by name.
        #[n(2)]
        retyped: Vec<DirEntry>,
    },
    /// A listed directory has the same entries in a different order.
    #[n(11)]
    Order,
    /// The extended attributes of a path whose attributes were recorded changed,
    /// for the path itself or, for a symbolic link, for what it points to: the
    /// attributes that appeared, disappeared, or changed value, each sorted by
    /// name. All three lists are empty when only whether the attributes could be
    /// read changed.
    #[n(12)]
    Attributes {
        /// The attributes that appeared, with their current hash.
        #[n(0)]
        appeared: Vec<Attribute>,
        /// The attributes that disappeared, as recorded.
        #[n(1)]
        disappeared: Vec<Attribute>,
        /// The attributes whose value changed, with their current hash.
        #[n(2)]
        changed: Vec<Attribute>,
    },
    /// A symbolic link points somewhere else.
    #[n(7)]
    LinkTarget {
        /// The recorded target.
        #[cbor(n(0), with = "path_bytes")]
        old: PathBuf,
        /// The current target.
        #[cbor(n(1), with = "path_bytes")]
        new: PathBuf,
    },
}

impl fmt::Display for Change {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Appeared => f.write_str("appeared"),
            Self::Disappeared => f.write_str("disappeared"),
            Self::Type {
                old: Some(old),
                new: Some(new),
            } => write!(f, "type {old} → {new}"),
            Self::Type { .. } => f.write_str("type changed"),
            Self::Permissions { old, new } => {
                write!(f, "permissions changed from {old:04o} to {new:04o}")
            },
            Self::Owner { old, new } => write!(f, "owner changed from {old} to {new}"),
            Self::Timestamps { old, new } => write_timestamps(f, old, new),
            Self::Size { old, new } => write!(f, "size changed from {old} to {new} bytes"),
            Self::Content => f.write_str("content changed (hash differs)"),
            Self::Metadata { old, new } => write_metadata(f, old, new),
            Self::Entries {
                appeared,
                disappeared,
                retyped,
            } => write_entries(f, appeared, disappeared, retyped),
            Self::Order => f.write_str("order of entries changed"),
            Self::Attributes {
                appeared,
                disappeared,
                changed,
            } => write_attributes(f, appeared, disappeared, changed),
            Self::LinkTarget { old, new } => {
                write!(
                    f,
                    "link target changed from {} to {}",
                    old.display(),
                    new.display()
                )
            },
        }
    }
}

/// Write a metadata change: `metadata changed: ` and each differing field as
/// `name old → new`, joined with `, `, or `metadata changed` when none differs.
fn write_metadata(
    f: &mut fmt::Formatter<'_>,
    old: &FileMeta,
    new: &FileMeta,
) -> fmt::Result {
    f.write_str("metadata changed")?;
    let mut separator = ": ";
    for field in old.changed_fields(new) {
        write!(f, "{separator}{} {} → {}", field.name, field.old, field.new)?;
        separator = ", ";
    }
    Ok(())
}

/// The most names a change of entries or of extended attributes shows for each
/// of its groups; the rest are counted.
const SHOWN_ENTRY_NAMES: usize = 10;

/// Write `what`, then the names of `groups`, each group when it is not empty:
/// each name as `` <sign> `name` ``, all joined with `, `, with at most
/// [`SHOWN_ENTRY_NAMES`] names of each group and then ` and N more`; `what`
/// alone when every group is empty.
fn write_names(
    f: &mut fmt::Formatter<'_>,
    what: &str,
    groups: [(char, Vec<&[u8]>); 3],
) -> fmt::Result {
    f.write_str(what)?;
    let mut separator = ": ";
    for (sign, names) in groups {
        for name in names.iter().take(SHOWN_ENTRY_NAMES) {
            write!(f, "{separator}{sign} `{}`", String::from_utf8_lossy(name))?;
            separator = ", ";
        }
        let more = names.len().saturating_sub(SHOWN_ENTRY_NAMES);
        if more > 0 {
            write!(f, " and {more} more")?;
        }
    }
    Ok(())
}

/// Write an entries change: `entries changed: ` and each entry that appeared
/// (`+`), disappeared (`-`) or changed type (`~`), as [`write_names`] writes them.
fn write_entries(
    f: &mut fmt::Formatter<'_>,
    appeared: &[DirEntry],
    disappeared: &[DirEntry],
    retyped: &[DirEntry],
) -> fmt::Result {
    /// The names of `entries`.
    fn names(entries: &[DirEntry]) -> Vec<&[u8]> {
        entries.iter().map(|entry| entry.name.as_slice()).collect()
    }
    write_names(f, "entries changed", [
        ('+', names(appeared)),
        ('-', names(disappeared)),
        ('~', names(retyped)),
    ])
}

/// Write an extended-attribute change: `extended attributes changed: ` and each
/// attribute that appeared (`+`), disappeared (`-`) or changed value (`~`), as
/// [`write_names`] writes them.
fn write_attributes(
    f: &mut fmt::Formatter<'_>,
    appeared: &[Attribute],
    disappeared: &[Attribute],
    changed: &[Attribute],
) -> fmt::Result {
    /// The names of `attributes`.
    fn names(attributes: &[Attribute]) -> Vec<&[u8]> {
        attributes
            .iter()
            .map(|attribute| attribute.name.as_slice())
            .collect()
    }
    write_names(f, "extended attributes changed", [
        ('+', names(appeared)),
        ('-', names(disappeared)),
        ('~', names(changed)),
    ])
}

/// Write a timestamp change: each time that differs, old and new, or both times
/// when neither differs.
fn write_timestamps(
    f: &mut fmt::Formatter<'_>,
    old: &Times,
    new: &Times,
) -> fmt::Result {
    let mtime = old.mtime_nanos != new.mtime_nanos;
    let ctime = old.ctime_nanos != new.ctime_nanos;
    f.write_str("timestamps changed: ")?;
    if mtime || !ctime {
        f.write_str("modification time from ")?;
        write_time(f, old.mtime_nanos)?;
        f.write_str(" to ")?;
        write_time(f, new.mtime_nanos)?;
    }
    if mtime && ctime {
        f.write_str(", ")?;
    }
    if ctime || !mtime {
        f.write_str("change time from ")?;
        write_time(f, old.ctime_nanos)?;
        f.write_str(" to ")?;
        write_time(f, new.ctime_nanos)?;
    }
    Ok(())
}

/// One recorded path that a cache check found changed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub struct Difference {
    /// The absolute path.
    #[cbor(n(0), with = "path_bytes")]
    pub path: PathBuf,
    /// What changed about it.
    #[n(1)]
    pub change: Change,
    /// The combined kinds of access of the observation that the check compared.
    #[n(2)]
    pub access: AccessBits,
}

impl fmt::Display for Difference {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.change)
    }
}

/// A file that changed during a run after the command first read it or ran it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub struct ChangedRead {
    /// The absolute path that the command read or ran.
    #[cbor(n(0), with = "path_bytes")]
    pub path: PathBuf,
    /// Whether the change is the command's own rewrite: the command wrote the
    /// path, as its access kinds show, and nothing else changed the file between
    /// the command's read and its first write. When not, something else changed
    /// the file while the command ran.
    #[n(1)]
    pub written: bool,
    /// For a file the command rewrote itself, whether its content changed:
    /// `Some(true)` for changed content, `Some(false)` for the same content, and
    /// `None` where it was not compared, as for a file that something else
    /// changed.
    #[n(2)]
    pub content: Option<bool>,
}

impl ChangedRead {
    /// Who changed the file, as explanations note it after its path.
    #[must_use]
    pub const fn changed_by(&self) -> &'static str {
        if self.written {
            "written by this command"
        } else {
            "changed by something else while the command ran"
        }
    }
}

/// The reason for `count` files that changed during a run after the command first
/// read them, without the files: `a file changed after the command read it`, or
/// `N files changed after the command read them`. Explanations list the files
/// under it, one to a line, each with [`ChangedRead::changed_by`].
#[must_use]
pub fn changed_reads_head(count: usize) -> String {
    if count == 1 {
        "a file changed after the command read it".to_owned()
    } else {
        format!("{count} files changed after the command read them")
    }
}

/// The reason for system calls that the tracer does not know, without their
/// numbers: `the command made a system call that the tracer does not know`, or
/// `the command made N system calls that the tracer does not know`.
#[must_use]
pub fn unknown_calls_head(count: usize) -> String {
    if count == 1 {
        "the command made a system call that the tracer does not know".to_owned()
    } else {
        format!("the command made {count} system calls that the tracer does not know")
    }
}

/// The numbers of system calls that the tracer does not know, as text: `system
/// call 400`, or `system calls 400 and 1000000` for several, in the order given.
#[must_use]
pub fn system_call_numbers(numbers: &[u32]) -> String {
    let shown: Vec<String> = numbers.iter().map(ToString::to_string).collect();
    match shown.split_last() {
        None => "no system call".to_owned(),
        Some((only, [])) => format!("system call {only}"),
        Some((last, rest)) => format!("system calls {} and {last}", rest.join(", ")),
    }
}

/// A connection that a command made to a service outside the trace: an IPv4 or
/// IPv6 address and port, or a Unix socket by path or abstract name. What came back
/// is an input that kizz cannot see; the connection is a record of what the
/// command did, shown by `kizz why`, and the result is still cached.
///
/// Connections are ordered by their kind, then by address or path, as a record
/// keeps them: sorted and without repeats.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub enum Connection {
    /// An IPv4 address and port.
    #[n(0)]
    Ipv4 {
        /// The four bytes of the address, in network order.
        #[cbor(n(0), with = "minicbor::bytes")]
        address: [u8; 4],
        /// The port.
        #[n(1)]
        port: u16,
    },
    /// An IPv6 address and port, with the scope of the address, 0 for none.
    #[n(1)]
    Ipv6 {
        /// The sixteen bytes of the address, in network order.
        #[cbor(n(0), with = "minicbor::bytes")]
        address: [u8; 16],
        /// The port.
        #[n(1)]
        port: u16,
        /// The scope of the address, such as the index of a network interface.
        #[n(2)]
        scope: u32,
    },
    /// A Unix socket by its absolute path.
    #[n(2)]
    UnixPath {
        /// The absolute path, as the command gave it.
        #[cbor(n(0), with = "path_bytes")]
        path: PathBuf,
        /// The path that `path` reached, with its `..` components and symbolic
        /// links resolved, when the tracer resolved it, under a `sockets`
        /// pattern list, and the two differ; otherwise `None`, which is not
        /// written, so a record written before this field decodes with `None`.
        /// A record of what the command did: never compared by the cache check.
        #[cbor(n(1), with = "path_option", has_nil)]
        resolved: Option<PathBuf>,
    },
    /// A Unix socket in the abstract namespace, by its name without the zero byte
    /// that starts it.
    #[n(3)]
    UnixAbstract {
        /// The name, which may hold more zero bytes.
        #[cbor(n(0), with = "minicbor::bytes")]
        name: Vec<u8>,
    },
}

impl Connection {
    /// The connection as text, with a Unix socket's paths shown by `path`: an
    /// address with its port, such as `127.0.0.1:80` or `[fe80::1%2]:80`;
    /// `Unix socket PATH`, followed by ` (resolved to PATH)` when it was
    /// resolved to another path; or `abstract Unix socket @NAME`, with each
    /// byte of the name that is not printable ASCII escaped, such as `\x00`.
    #[must_use]
    pub fn text(
        &self,
        path: impl Fn(&Path) -> String,
    ) -> String {
        match self {
            Self::Ipv4 { address, port } => {
                std::net::SocketAddrV4::new((*address).into(), *port).to_string()
            },
            Self::Ipv6 {
                address,
                port,
                scope,
            } => std::net::SocketAddrV6::new((*address).into(), *port, 0, *scope).to_string(),
            Self::UnixPath {
                path: socket,
                resolved: None,
            } => format!("Unix socket {}", path(socket.as_path())),
            Self::UnixPath {
                path: socket,
                resolved: Some(resolved),
            } => {
                format!(
                    "Unix socket {} (resolved to {})",
                    path(socket.as_path()),
                    path(resolved.as_path())
                )
            },
            Self::UnixAbstract { name } => {
                format!("abstract Unix socket @{}", name.escape_ascii())
            },
        }
    }
}

impl fmt::Display for Connection {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.text(|path| path.display().to_string()))
    }
}

/// The connections `connections` as text, each shown by [`Connection::text`] with
/// `path`, in the order given: `127.0.0.1:80`, `127.0.0.1:80 and Unix socket
/// /run/s`, or `a, b and c` for several, and `no connection` for none.
#[must_use]
pub fn connections_text(
    connections: &[Connection],
    path: impl Fn(&Path) -> String,
) -> String {
    let shown: Vec<String> = connections
        .iter()
        .map(|connection| connection.text(&path))
        .collect();
    match shown.split_last() {
        None => "no connection".to_owned(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// The most distinct Unix sockets that a step record keeps of those that its
/// command was refused ([`RefusedSocketsRecord`]); the record counts the rest.
pub const MAX_REFUSED_SOCKETS: usize = 1024;

/// The Unix sockets that a traced command was refused softly, because its
/// step's `sockets` policy did not allow them, as its step record keeps them. A
/// record of what the command did, like its connections: never part of the
/// step key and never read by the cache check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Encode, Decode)]
pub struct RefusedSocketsRecord {
    /// Each distinct socket, up to [`MAX_REFUSED_SOCKETS`], sorted as
    /// connections sort: a socket path as the command gave it, with the path
    /// that the tracer resolved it to when the two differ, or an abstract name.
    #[n(0)]
    pub sockets: Vec<Connection>,
    /// The distinct sockets past [`MAX_REFUSED_SOCKETS`] that the record does
    /// not keep; 0 for a command that stayed under the cap.
    #[n(1)]
    pub omitted: u64,
}

impl RefusedSocketsRecord {
    /// The record of the refused sockets `sockets`: sorted and without repeats,
    /// the first [`MAX_REFUSED_SOCKETS`] kept and the rest counted, or `None`
    /// when there is none.
    #[must_use]
    pub fn of(sockets: impl IntoIterator<Item = Connection>) -> Option<Self> {
        let distinct: BTreeSet<Connection> = sockets.into_iter().collect();
        if distinct.is_empty() {
            return None;
        }
        let omitted =
            u64::try_from(distinct.len().saturating_sub(MAX_REFUSED_SOCKETS)).unwrap_or(u64::MAX);
        Some(Self {
            sockets: distinct.into_iter().take(MAX_REFUSED_SOCKETS).collect(),
            omitted,
        })
    }
}

/// The names that a traced command looked up through its intercepted DNS ("DNS
/// interception" in `architecture.md`), as its step record keeps them. They are
/// a record of what the command did, like its connections: never part of the
/// step key and never read by the cache check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Encode, Decode)]
pub struct LookupsRecord {
    /// Each distinct name, up to the cap of the decider, sorted by name.
    #[n(0)]
    pub names: Vec<NameLookup>,
    /// The lookups of names that the record does not keep, because the command
    /// had already looked up as many distinct names as the cap allows,
    /// saturating; 0 for a command that stayed under the cap. A name past the
    /// cap is not kept, so a repeated lookup of it counts again.
    #[n(1)]
    pub omitted: u64,
}

/// One name that a command looked up.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct NameLookup {
    /// The name, as the question asked it.
    #[n(0)]
    pub name: String,
    /// How many questions asked for it.
    #[n(1)]
    pub count: u64,
    /// The addresses answered for it, sorted and without repeats.
    #[n(2)]
    pub addresses: Vec<LookupAddress>,
    /// Why every question for it was refused, or `None` when one was answered.
    #[n(3)]
    pub refused: Option<LookupRefusal>,
}

/// An address answered for a looked-up name, stored as its four or sixteen
/// bytes in network order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LookupAddress(pub std::net::IpAddr);

impl<C> Encode<C> for LookupAddress {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        match self.0 {
            std::net::IpAddr::V4(address) => e.bytes(&address.octets())?,
            std::net::IpAddr::V6(address) => e.bytes(&address.octets())?,
        };
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for LookupAddress {
    fn decode(
        d: &mut Decoder<'b>,
        _ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        let bytes = d.bytes()?;
        if let Ok(octets) = <[u8; 4]>::try_from(bytes) {
            return Ok(Self(octets.into()));
        }
        <[u8; 16]>::try_from(bytes)
            .map(|octets| Self(octets.into()))
            .map_err(|_| decode::Error::message("an address is neither 4 nor 16 bytes"))
    }
}

/// Why the questions for a looked-up name were refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub enum LookupRefusal {
    /// The name is not in the step's list.
    #[n(0)]
    Unlisted,
    /// The step runs under `network=False`.
    #[n(1)]
    NetworkFalse,
    /// The asked server is not an allowed DNS server.
    #[n(2)]
    NotAnAllowedDnsServer,
}

impl fmt::Display for LookupRefusal {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Unlisted => "unlisted",
            Self::NetworkFalse => "network=False",
            Self::NotAnAllowedDnsServer => "not an allowed DNS server",
        })
    }
}

/// Why the result of a run was not cached.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub enum NotCachedReason {
    /// A signal killed the command.
    #[n(0)]
    Signaled {
        /// The signal number.
        #[n(0)]
        signal: i32,
    },
    /// The build was interrupted, and a signal stopped the command.
    #[n(1)]
    Interrupted {
        /// The signal number.
        #[n(0)]
        signal: i32,
    },
    /// The tracer could not observe every access of the run.
    #[n(2)]
    Incomplete {
        /// What the tracer could not observe.
        #[n(0)]
        detail: String,
    },
    /// The command could not start, for a reason other than a missing or
    /// non-executable program.
    #[n(3)]
    StartFailed {
        /// The error that starting the command reported.
        #[n(0)]
        message: String,
    },
    /// The build was interrupted, and the command exited with a code that it chose,
    /// for example after it handled the interrupt.
    #[n(4)]
    InterruptedExited {
        /// The exit code.
        #[n(0)]
        code: i32,
    },
    /// Files changed during the run after the command first read them or ran them,
    /// so the recorded states may not be what the command consumed.
    #[n(5)]
    ChangedAfterRead {
        /// Each changed file, sorted by path.
        #[n(0)]
        files: Vec<ChangedRead>,
    },
    /// The command made system calls that the tracer does not know, and the build
    /// did not ask to cache such results with `kizz build --cache-unknown-syscalls`.
    #[n(6)]
    UnknownSystemCalls {
        /// The number of each such call, as the tracer's filter saw it, sorted and
        /// without repeats.
        #[n(0)]
        numbers: Vec<u32>,
    },
}

impl fmt::Display for NotCachedReason {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Signaled { signal } => write!(f, "killed by signal {signal}"),
            Self::Interrupted { signal } => {
                write!(f, "interrupted, and stopped by signal {signal}")
            },
            Self::InterruptedExited { code } => {
                write!(f, "interrupted, and exited with code {code}")
            },
            Self::Incomplete { detail } => write!(f, "incompletely traced: {detail}"),
            Self::StartFailed { message } => write!(f, "could not start: {message}"),
            Self::ChangedAfterRead { files } => {
                write!(f, "{}:", changed_reads_head(files.len()))?;
                for file in files {
                    write!(f, "\n  {}: {}", file.path.display(), file.changed_by())?;
                }
                Ok(())
            },
            Self::UnknownSystemCalls { numbers } => {
                write!(f, "{}:", unknown_calls_head(numbers.len()))?;
                for number in numbers {
                    write!(f, "\n  system call {number}")?;
                }
                Ok(())
            },
        }
    }
}

/// Why a step ran.
///
/// The explanations add the reasons that compare a step's specification with the
/// one its task used last time at the same position.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub enum RunReason {
    /// There was no record for the step key: the step never ran with this exact
    /// specification.
    #[n(0)]
    NeverRun,
    /// The step is marked `always`, and this was its one run in the build.
    #[n(1)]
    Always,
    /// A record existed, and the cache check found these recorded paths changed,
    /// or these values of the machine state that the step names.
    #[n(2)]
    InputsChanged {
        /// Every difference, sorted by path.
        #[n(0)]
        differences: Vec<Difference>,
        /// Every value of the machine state that the step names and that changed, in
        /// the order of the step's names; empty when the check compared none, or
        /// none changed.
        #[n(1)]
        machine: Vec<MachineChange>,
    },
    /// The step's previous run could not be cached, and the cache check found these
    /// paths it touched changed since. In the build of that run, the check compares
    /// the paths with their states after it; in a later build, with the states the
    /// record of that run holds.
    #[n(3)]
    NotCached {
        /// Why the previous run was not cached.
        #[n(0)]
        why: NotCachedReason,
        /// Every difference, sorted by path.
        #[n(1)]
        differences: Vec<Difference>,
    },
    /// The step's task is marked `cache=never`, so every command of the task runs as
    /// if it were marked `always`, and this was its one run in the build.
    #[n(4)]
    TaskCacheNever,
    /// `kizz run --no-cache` was given, so the step ran although its record may
    /// have been a cache hit, and this was its one run in the run of the task.
    #[n(5)]
    RunNoCache,
    /// Tracing is disabled, so this command runs once per build and is never reused.
    #[n(6)]
    Untraced,
    /// The command belongs to an interactive task: it is untraced, so it runs every
    /// time it is reached and is never reused.
    #[n(7)]
    Interactive,
}

/// One pure output that a step created or wrote and that kizz can restore from
/// the cache when inputs are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct RestorableOutput {
    /// The absolute path of the output.
    #[n(0)]
    #[cbor(with = "path_bytes")]
    pub path: PathBuf,
    /// What kind of filesystem entry to restore and its content or metadata.
    #[n(1)]
    pub kind: OutputKind,
}

/// The content and metadata needed to restore a pure output.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum OutputKind {
    /// A regular file whose bytes live in the output store under `hash`.
    #[n(0)]
    File {
        /// The BLAKE3 hash of the file bytes stored in `<cache>/outputs/`.
        #[n(0)]
        hash: ContentHash,
        /// The full `st_mode` recorded when the step finished (permission bits
        /// `mode & 0o7777` are applied on restore).
        #[n(1)]
        mode: u32,
        /// The file size in bytes.
        #[n(2)]
        size: u64,
    },
    /// A symbolic link pointing to `target`.
    #[n(1)]
    Symlink {
        /// The symlink target path as raw bytes.
        #[n(0)]
        #[cbor(with = "path_bytes")]
        target: PathBuf,
    },
    /// A directory created by the step.
    #[n(2)]
    Directory {
        /// The full `st_mode` recorded when the step finished (permission bits
        /// `mode & 0o7777` are applied on restore).
        #[n(0)]
        mode: u32,
    },
}

/// What is recorded about one run of a step, by step key, and the tasks that own
/// the record.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct StepRecord {
    /// The full step specification.
    #[n(0)]
    pub spec: StepSpecRecord,
    /// The program that ran, after the lookup through `PATH`, or `None` when no
    /// program was found.
    #[n(1)]
    pub program: Option<ProgramPath>,
    /// Every touched path that no ignore pattern matched, sorted by path, with its
    /// state when the step finished, or when a cache check last refreshed it.
    #[n(2)]
    pub observations: Vec<Observation>,
    /// The number of touched paths that ignore patterns left out.
    #[n(3)]
    pub ignored: u64,
    /// How the command ended.
    #[n(4)]
    pub exit: StepExit,
    /// The raw captured output.
    #[n(5)]
    pub output: RecordedOutput,
    /// How long the command ran, in nanoseconds, measured with the monotonic clock.
    #[n(6)]
    pub duration_nanos: u64,
    /// When the command started, in Unix milliseconds: the time of
    /// [`StepRecord::run_finished`] less the duration rounded up to a millisecond
    /// ([`run_millis`]), or 0 when the duration is longer than the time since the
    /// epoch.
    #[n(7)]
    pub run_started: u64,
    /// Why the step ran.
    #[n(8)]
    pub reason: RunReason,
    /// When kizz began writing the observations, before it read the state of any
    /// path, in nanoseconds since the Unix epoch. A cache check that refreshes the
    /// observations moves it to when that check began. A recorded modification time
    /// within two seconds of it cannot prove a file unchanged.
    #[n(9)]
    pub recorded_at_nanos: u64,
    /// For a program that was missing or not executable, the message of the task
    /// failure, which a cache hit fails with again; for a command that could not
    /// start, the message of its task failure.
    #[n(10)]
    pub failure: Option<String>,
    /// Why the result of the run was not cached, or `None` when it was.
    ///
    /// A record with a reason here is never a cache hit: it replaces any older
    /// record of the step key, so no older result is replayed, and the next build
    /// runs the step again with this reason.
    #[n(11)]
    pub not_cached: Option<NotCachedReason>,
    /// The tasks that own the record, without repeats: every task that produced it
    /// or used it, by its [`TaskId`], the absolute path of its `kizz.md` and the
    /// index of its block in the file.
    ///
    /// The owners belong to the record of the step key, not to one run: a run of a
    /// task whose identity the engine knows adds the task and keeps the owners of
    /// the record it replaces, and a step that its task notes as cached adds the
    /// task. A path reset (`kizz cache reset PATH`) removes the record only when
    /// every owner is a task under the path, and otherwise only takes those tasks
    /// out; `kizz cache clean` takes out the tasks whose `kizz.md` no longer exists.
    /// A record with no owner is no task's entry, so no path reset changes it.
    #[n(12)]
    pub owners: BTreeSet<TaskId>,
    /// The number of each system call that the command made and that the tracer
    /// does not know, sorted and without repeats, whether the result was cached or
    /// not: `kizz build --cache-unknown-syscalls` caches such a result, and without it
    /// the record is marked with [`NotCachedReason::UnknownSystemCalls`] unless
    /// another reason applies.
    #[n(13)]
    pub unknown_system_calls: Vec<u32>,
    /// Every connection that the command made to an IPv4 or IPv6 address or to a
    /// Unix socket, sorted and without repeats, whether the result was cached or
    /// not. Connections never keep a result out of the cache.
    #[n(14)]
    pub connections: Vec<Connection>,
    /// The machine and process state that the command started with, which the
    /// engine queries right before it looks the program up and runs it, whether or
    /// not the step names any part of it.
    #[n(15)]
    pub machine: MachineStateRecord,
    /// The files that the command read or ran and then wrote itself in the run,
    /// sorted by path, each with whether its content changed.
    #[n(16)]
    pub rewritten: Vec<ChangedRead>,
    /// The pure outputs captured for restoration, sorted by path, or `None` when
    /// the step was not cached or was recorded before output capture existed.
    #[n(17)]
    pub outputs: Option<Vec<RestorableOutput>>,
    /// The stamp of when the last execution of the step ended and its record was
    /// written.
    #[n(18)]
    pub run_finished: Stamp,
    /// The stamp of the last cache hit on the record, a restore included, or `None`
    /// when it was never hit. Its execution carries it over.
    #[n(19)]
    pub last_hit: Option<Stamp>,
    /// How many times the step executed under its key, saturating.
    #[n(20)]
    pub total_runs: u64,
    /// The sum of the durations of every execution, each rounded up to a
    /// millisecond and at least 1 ms ([`run_millis`]), in milliseconds, saturating.
    #[n(21)]
    pub cumulative_run_time: u64,
    /// How many cache hits the record had, restores included, saturating.
    #[n(22)]
    pub total_hits: u64,
    /// The names that the command looked up through its intercepted DNS, with
    /// the count of lookups past the cap, or `None` for a command that looked
    /// nothing up, ran untraced, or was recorded before the field existed.
    #[n(23)]
    pub lookups: Option<LookupsRecord>,
    /// The Unix sockets that the command was refused softly under its step's
    /// `sockets` policy, with the count of those past the cap, or `None` for a
    /// command that was refused none, ran untraced, or was recorded before the
    /// field existed. Never compared by the cache check.
    #[n(24)]
    pub refused_sockets: Option<RefusedSocketsRecord>,
}

/// The milliseconds that a run of `duration_nanos` counts: the duration rounded up
/// to a millisecond, and at least 1 ms.
#[must_use]
pub fn run_millis(duration_nanos: u64) -> u64 {
    let whole = duration_nanos.checked_div(1_000_000).unwrap_or(0);
    let part = duration_nanos.checked_rem(1_000_000).unwrap_or(0);
    let millis = if part == 0 {
        whole
    } else {
        whole.saturating_add(1)
    };
    millis.max(1)
}

impl StepRecord {
    /// The stamp of the record's envelope: the later of
    /// [`StepRecord::run_finished`] and [`StepRecord::last_hit`].
    #[must_use]
    pub fn stamp(&self) -> Stamp {
        self.last_hit
            .map_or(self.run_finished, |hit| hit.max(self.run_finished))
    }

    /// Sets the metadata of an execution that ended at `finished`, whose record
    /// replaces `previous`: `run_finished` is `finished`, `run_started` is its time
    /// less the duration, `total_runs` and `cumulative_run_time` add this run to
    /// those of `previous`, and `last_hit` and `total_hits` carry over from it.
    pub fn record_run(
        &mut self,
        previous: Option<&Self>,
        finished: Stamp,
    ) {
        let millis = run_millis(self.duration_nanos);
        self.run_finished = finished;
        self.run_started = finished.millis().saturating_sub(millis);
        self.total_runs = previous
            .map_or(0, |previous| previous.total_runs)
            .saturating_add(1);
        self.cumulative_run_time = previous
            .map_or(0, |previous| previous.cumulative_run_time)
            .saturating_add(millis);
        self.last_hit = previous.and_then(|previous| previous.last_hit);
        self.total_hits = previous.map_or(0, |previous| previous.total_hits);
    }

    /// Sets the metadata of a cache hit at `hit`, a restore included: `last_hit` is
    /// `hit`, and `total_hits` counts it.
    pub fn record_hit(
        &mut self,
        hit: Stamp,
    ) {
        self.last_hit = Some(hit);
        self.total_hits = self.total_hits.saturating_add(1);
    }
}

impl Record for StepRecord {
    type Key = StepKey;

    const FAMILY: Family = Family::Step;

    fn own_stamp(&self) -> Option<Stamp> {
        Some(self.stamp())
    }
}

/// The absolute path of a program that a step ran.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgramPath(pub PathBuf);

impl<C> Encode<C> for ProgramPath {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        path_bytes::encode(&self.0, e, ctx)
    }
}

impl<'b, C> Decode<'b, C> for ProgramPath {
    fn decode(
        d: &mut Decoder<'b>,
        ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        path_bytes::decode(d, ctx).map(Self)
    }
}

/// Unit tests for the encoding of step records.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use super::*;
    use crate::machine::{DiskRecord, FileSystemRecord, KernelRecord, LimitRecord, MemoryRecord};

    /// One path state of each kind, with both kinds of directory state.
    fn states() -> Vec<PathState> {
        let meta = FileMeta {
            size: 3,
            mtime_nanos: -1,
            ctime_nanos: 2,
            inode: 4,
            device: 5,
            mode: 0o100_644,
            owner: Owner {
                uid: 1_000,
                gid: 100,
            },
        };
        vec![
            PathState::Absent,
            PathState::File {
                meta,
                hash: Some(ContentHash([1; 32])),
            },
            PathState::File { meta, hash: None },
            PathState::Directory {
                mode: 0o041_777,
                owner: Owner { uid: 0, gid: 0 },
                listing: None,
                times: Times {
                    mtime_nanos: -3,
                    ctime_nanos: 4,
                },
            },
            PathState::Directory {
                mode: 0o040_750,
                owner: Owner {
                    uid: 1_000,
                    gid: 1_000,
                },
                listing: Some(Listing {
                    hash: ContentHash([2; 32]),
                    entries: Some(vec![
                        DirEntry {
                            name: b"a\xff".to_vec(),
                            kind: EntryKind::Symlink,
                        },
                        DirEntry {
                            name: b"0".to_vec(),
                            kind: EntryKind::File,
                        },
                    ]),
                    sorted_hash: ContentHash([3; 32]),
                }),
                times: Times {
                    mtime_nanos: 5,
                    ctime_nanos: 6,
                },
            },
            PathState::Symlink {
                target: PathBuf::from("../x"),
                pointee: Box::new(PathState::Absent),
            },
            PathState::Special {
                kind: SpecialKind::Fifo,
            },
            PathState::Untracked,
            PathState::Inaccessible { errno: 13 },
        ]
    }

    /// The recorded attributes of a symbolic link with one attribute of its own and
    /// two of what it points to, one with a name that is not UTF-8.
    fn attributes() -> Attributes {
        Attributes {
            own: Some(vec![Attribute {
                name: b"user.link".to_vec(),
                hash: ContentHash([6; 32]),
            }]),
            pointee: Some(vec![
                Attribute {
                    name: b"security.selinux".to_vec(),
                    hash: ContentHash([7; 32]),
                },
                Attribute {
                    name: b"user.\xff".to_vec(),
                    hash: ContentHash([8; 32]),
                },
            ]),
        }
    }

    /// The specification of [`record`], with `stdin` text.
    fn spec() -> StepSpecRecord {
        StepSpecRecord {
            program_hash: ContentHash([9; 32]),
            cwd: PathBuf::from("/work"),
            argv: vec!["cc".to_owned(), "-c".to_owned()],
            env: [
                ("B".to_owned(), "2".to_owned()),
                ("A".to_owned(), "1".to_owned()),
            ]
            .into(),
            stdin: Some("in".to_owned()),
            capture: Capture::Merged,
            stream: true,
            always: false,
            untraced: false,
            interactive: false,
            ignore: vec!["re:x".to_owned()],
            track: vec!["/proc/cpuinfo".to_owned()],
            timestamps: true,
            expect: Some(vec![0, 1]),
            occurrence: 2,
            machine: vec!["kernel".to_owned(), "memory".to_owned()],
            stdin_bytes: None,
            stdin_file: None,
            inline_shell_reason: None,
        }
    }

    /// A step record with one observation of each state, two of them with recorded
    /// extended attributes.
    fn record() -> StepRecord {
        let states = states();
        StepRecord {
            spec: spec(),
            program: Some(ProgramPath(PathBuf::from("/usr/bin/cc"))),
            observations: states
                .into_iter()
                .enumerate()
                .map(|(index, state)| {
                    let xattr = matches!(index, 1 | 5);
                    let bits = if xattr { AccessBits::XATTR } else { 0 };
                    Observation {
                        path: PathBuf::from(format!("/p/{index}")),
                        access: AccessBits(AccessBits::READ | AccessBits::PROBE | bits),
                        tracked: index == 1,
                        state,
                        attributes: xattr.then(attributes),
                    }
                })
                .collect(),
            ignored: 7,
            exit: StepExit::Signaled { signal: 9 },
            output: RecordedOutput::Split {
                stdout: b"out".to_vec(),
                stderr: vec![0xFF],
            },
            duration_nanos: 10,
            run_started: 11,
            reason: RunReason::NeverRun,
            recorded_at_nanos: 12,
            failure: Some("program `cc` is not executable".to_owned()),
            not_cached: Some(NotCachedReason::Signaled { signal: 9 }),
            owners: [
                TaskId {
                    file: PathBuf::from("/b/kizz.md"),
                    index: 0,
                },
                TaskId {
                    file: PathBuf::from("/a\u{e9}/kizz.md"),
                    index: 3,
                },
                TaskId {
                    file: PathBuf::from("/a\u{e9}/kizz.md"),
                    index: 1,
                },
            ]
            .into(),
            unknown_system_calls: vec![400, 1_000_000],
            connections: connections(),
            machine: machine_state(),
            rewritten: rewritten(),
            outputs: Some(vec![
                RestorableOutput {
                    path: PathBuf::from("/p/out/dir"),
                    kind: OutputKind::Directory { mode: 0o040_755 },
                },
                RestorableOutput {
                    path: PathBuf::from("/p/out/file"),
                    kind: OutputKind::File {
                        hash: ContentHash([5; 32]),
                        mode: 0o100_755,
                        size: 42,
                    },
                },
                RestorableOutput {
                    path: PathBuf::from("/p/out/link"),
                    kind: OutputKind::Symlink {
                        target: PathBuf::from("file"),
                    },
                },
            ]),
            run_finished: Stamp::from_parts(1_000, 5).unwrap(),
            last_hit: Some(Stamp::from_parts(2_000, 6).unwrap()),
            total_runs: 13,
            cumulative_run_time: 14,
            total_hits: 15,
            lookups: Some(lookups()),
            refused_sockets: None,
        }
    }

    /// The names of a command past the cap: one answered with an IPv4 and an
    /// IPv6 address, one refused of each reason, and lookups left out.
    fn lookups() -> LookupsRecord {
        let refused = |name: &str, reason| {
            NameLookup {
                name: name.to_owned(),
                count: 2,
                addresses: Vec::new(),
                refused: Some(reason),
            }
        };
        LookupsRecord {
            names: vec![
                NameLookup {
                    name: "example.com".to_owned(),
                    count: 1,
                    addresses: vec![
                        LookupAddress([192, 0, 2, 1].into()),
                        LookupAddress(
                            std::net::Ipv6Addr::new(0x2001, 0xDB8, 0, 0, 0, 0, 0, 1).into(),
                        ),
                    ],
                    refused: None,
                },
                refused("evil.example", LookupRefusal::Unlisted),
                refused("off.example", LookupRefusal::NetworkFalse),
                refused("server.example", LookupRefusal::NotAnAllowedDnsServer),
            ],
            omitted: u64::MAX,
        }
    }

    /// A copy of the step record as kizz at `f38b13d` wrote it, without the names
    /// looked up, for the test that such a record still decodes.
    #[derive(Encode)]
    struct EarlierStepRecord {
        #[n(0)]
        spec: StepSpecRecord,
        #[n(1)]
        program: Option<ProgramPath>,
        #[n(2)]
        observations: Vec<Observation>,
        #[n(3)]
        ignored: u64,
        #[n(4)]
        exit: StepExit,
        #[n(5)]
        output: RecordedOutput,
        #[n(6)]
        duration_nanos: u64,
        #[n(7)]
        run_started: u64,
        #[n(8)]
        reason: RunReason,
        #[n(9)]
        recorded_at_nanos: u64,
        #[n(10)]
        failure: Option<String>,
        #[n(11)]
        not_cached: Option<NotCachedReason>,
        #[n(12)]
        owners: BTreeSet<TaskId>,
        #[n(13)]
        unknown_system_calls: Vec<u32>,
        #[n(14)]
        connections: Vec<Connection>,
        #[n(15)]
        machine: MachineStateRecord,
        #[n(16)]
        rewritten: Vec<ChangedRead>,
        #[n(17)]
        outputs: Option<Vec<RestorableOutput>>,
        #[n(18)]
        run_finished: Stamp,
        #[n(19)]
        last_hit: Option<Stamp>,
        #[n(20)]
        total_runs: u64,
        #[n(21)]
        cumulative_run_time: u64,
        #[n(22)]
        total_hits: u64,
    }

    /// A record written before the names looked up existed decodes, with `None`
    /// for them and every other field as written.
    #[test]
    fn a_record_without_the_names_looked_up_decodes() {
        let written = record();
        let earlier = EarlierStepRecord {
            spec: written.spec.clone(),
            program: written.program.clone(),
            observations: written.observations.clone(),
            ignored: written.ignored,
            exit: written.exit,
            output: written.output.clone(),
            duration_nanos: written.duration_nanos,
            run_started: written.run_started,
            reason: written.reason.clone(),
            recorded_at_nanos: written.recorded_at_nanos,
            failure: written.failure.clone(),
            not_cached: written.not_cached.clone(),
            owners: written.owners.clone(),
            unknown_system_calls: written.unknown_system_calls.clone(),
            connections: written.connections.clone(),
            machine: written.machine.clone(),
            rewritten: written.rewritten.clone(),
            outputs: written.outputs.clone(),
            run_finished: written.run_finished,
            last_hit: written.last_hit,
            total_runs: written.total_runs,
            cumulative_run_time: written.cumulative_run_time,
            total_hits: written.total_hits,
        };
        let bytes = minicbor::to_vec(&earlier).unwrap();
        let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
        assert_eq!(decoded, StepRecord {
            lookups: None,
            refused_sockets: None,
            ..written
        });
    }

    /// A copy of the step record as kizz at `a88c468` wrote it, with the names
    /// looked up and without the refused sockets, for the test that such a
    /// record still decodes.
    #[derive(Encode)]
    struct StepRecordAtA88c468 {
        #[n(0)]
        spec: StepSpecRecord,
        #[n(1)]
        program: Option<ProgramPath>,
        #[n(2)]
        observations: Vec<Observation>,
        #[n(3)]
        ignored: u64,
        #[n(4)]
        exit: StepExit,
        #[n(5)]
        output: RecordedOutput,
        #[n(6)]
        duration_nanos: u64,
        #[n(7)]
        run_started: u64,
        #[n(8)]
        reason: RunReason,
        #[n(9)]
        recorded_at_nanos: u64,
        #[n(10)]
        failure: Option<String>,
        #[n(11)]
        not_cached: Option<NotCachedReason>,
        #[n(12)]
        owners: BTreeSet<TaskId>,
        #[n(13)]
        unknown_system_calls: Vec<u32>,
        #[n(14)]
        connections: Vec<Connection>,
        #[n(15)]
        machine: MachineStateRecord,
        #[n(16)]
        rewritten: Vec<ChangedRead>,
        #[n(17)]
        outputs: Option<Vec<RestorableOutput>>,
        #[n(18)]
        run_finished: Stamp,
        #[n(19)]
        last_hit: Option<Stamp>,
        #[n(20)]
        total_runs: u64,
        #[n(21)]
        cumulative_run_time: u64,
        #[n(22)]
        total_hits: u64,
        #[n(23)]
        lookups: Option<LookupsRecord>,
    }

    /// A record written before the refused sockets existed, as kizz at
    /// `a88c468` wrote it, decodes, with `None` for them and every other field
    /// as written; the schema version is still 31.
    #[test]
    fn a_record_without_the_refused_sockets_decodes() {
        assert_eq!(crate::SCHEMA_VERSION, 31);
        let written = record();
        let earlier = StepRecordAtA88c468 {
            spec: written.spec.clone(),
            program: written.program.clone(),
            observations: written.observations.clone(),
            ignored: written.ignored,
            exit: written.exit,
            output: written.output.clone(),
            duration_nanos: written.duration_nanos,
            run_started: written.run_started,
            reason: written.reason.clone(),
            recorded_at_nanos: written.recorded_at_nanos,
            failure: written.failure.clone(),
            not_cached: written.not_cached.clone(),
            owners: written.owners.clone(),
            unknown_system_calls: written.unknown_system_calls.clone(),
            connections: written.connections.clone(),
            machine: written.machine.clone(),
            rewritten: written.rewritten.clone(),
            outputs: written.outputs.clone(),
            run_finished: written.run_finished,
            last_hit: written.last_hit,
            total_runs: written.total_runs,
            cumulative_run_time: written.cumulative_run_time,
            total_hits: written.total_hits,
            lookups: written.lookups.clone(),
        };
        let bytes = minicbor::to_vec(&earlier).unwrap();
        let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
        assert_eq!(decoded, StepRecord {
            refused_sockets: None,
            ..written
        });
    }

    /// A copy of the step specification as kizz at `a88c468` wrote it, without
    /// the `stdin` bytes and file, for the test that such a record still decodes.
    #[derive(Encode)]
    #[allow(
        clippy::struct_excessive_bools,
        reason = "a copy of the record's fields"
    )]
    struct StepSpecRecordAtA88c468 {
        #[n(0)]
        program_hash: ContentHash,
        #[cbor(n(1), with = "path_bytes")]
        cwd: PathBuf,
        #[n(2)]
        argv: Vec<String>,
        #[n(3)]
        env: BTreeMap<String, String>,
        #[n(4)]
        stdin: Option<String>,
        #[n(5)]
        capture: Capture,
        #[n(6)]
        stream: bool,
        #[n(7)]
        always: bool,
        #[n(8)]
        ignore: Vec<String>,
        #[n(9)]
        track: Vec<String>,
        #[n(10)]
        expect: Option<Vec<i32>>,
        #[n(11)]
        occurrence: u32,
        #[n(12)]
        timestamps: bool,
        #[n(13)]
        machine: Vec<String>,
        #[n(14)]
        untraced: bool,
        #[n(15)]
        interactive: bool,
    }

    /// A specification written before the `stdin` bytes and file existed, as kizz
    /// at `a88c468` wrote it, decodes with both `None` and every other field as
    /// written, and encodes to the same bytes again.
    #[test]
    fn a_specification_without_the_stdin_kinds_decodes() {
        let written = record().spec;
        let earlier = StepSpecRecordAtA88c468 {
            program_hash: written.program_hash,
            cwd: written.cwd.clone(),
            argv: written.argv.clone(),
            env: written.env.clone(),
            stdin: written.stdin.clone(),
            capture: written.capture,
            stream: written.stream,
            always: written.always,
            ignore: written.ignore.clone(),
            track: written.track.clone(),
            expect: written.expect.clone(),
            occurrence: written.occurrence,
            timestamps: written.timestamps,
            machine: written.machine.clone(),
            untraced: written.untraced,
            interactive: written.interactive,
        };
        let bytes = minicbor::to_vec(&earlier).unwrap();
        let decoded = minicbor::decode::<StepSpecRecord>(&bytes).unwrap();
        assert_eq!(decoded.stdin_bytes, None);
        assert_eq!(decoded.stdin_file, None);
        assert_eq!(decoded.inline_shell_reason, None);
        assert_eq!(decoded, written);
        assert_eq!(minicbor::to_vec(&decoded).unwrap(), bytes);
    }

    /// A specification with each kind of `stdin` round-trips: none, text, bytes
    /// that are not UTF-8, and a file.
    #[test]
    fn specifications_with_each_stdin_kind_round_trip() {
        let base = StepSpecRecord {
            stdin: None,
            ..record().spec
        };
        for spec in [
            base.clone(),
            StepSpecRecord {
                stdin: Some("text".to_owned()),
                ..base.clone()
            },
            StepSpecRecord {
                stdin_bytes: Some(vec![0, 0xFF, b'a']),
                ..base.clone()
            },
            StepSpecRecord {
                stdin_file: Some(PathBuf::from("/w/in\u{e9}.txt")),
                ..base.clone()
            },
            StepSpecRecord {
                inline_shell_reason: Some("a reason of at least twenty".to_owned()),
                ..base.clone()
            },
        ] {
            let bytes = minicbor::to_vec(&spec).unwrap();
            assert_eq!(minicbor::decode::<StepSpecRecord>(&bytes).unwrap(), spec);
        }
    }

    /// The refused sockets of a command: a path as given, a path with the path
    /// that it was resolved to, and an abstract name with a zero byte.
    fn refused_sockets(omitted: u64) -> RefusedSocketsRecord {
        RefusedSocketsRecord {
            sockets: vec![
                Connection::UnixPath {
                    path: PathBuf::from("/run/docker.sock"),
                    resolved: None,
                },
                Connection::UnixPath {
                    path: PathBuf::from("/tmp/link.sock"),
                    resolved: Some(PathBuf::from("/run/other.sock")),
                },
                Connection::UnixAbstract {
                    name: b"bus\0x".to_vec(),
                },
            ],
            omitted,
        }
    }

    /// The refused sockets round-trip, with the resolved path and the overflow
    /// counter, and so does a record without them.
    #[test]
    fn the_refused_sockets_round_trip_with_the_overflow_counter() {
        for omitted in [0, 3, u64::MAX] {
            let mut record = record();
            record.refused_sockets = Some(refused_sockets(omitted));
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
        }
        let without = record();
        assert_eq!(without.refused_sockets, None);
        let bytes = minicbor::to_vec(&without).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), without);
    }

    /// The record of refused sockets is sorted and without repeats, `None` for
    /// none, and past [`MAX_REFUSED_SOCKETS`] distinct sockets keeps the first
    /// of them and counts the rest.
    #[test]
    fn the_refused_sockets_are_sorted_and_capped() {
        let socket = |index: usize| {
            Connection::UnixPath {
                path: PathBuf::from(format!("/s/{index:05}.sock")),
                resolved: None,
            }
        };
        assert_eq!(RefusedSocketsRecord::of([]), None);
        assert_eq!(
            RefusedSocketsRecord::of([socket(2), socket(1), socket(2)]),
            Some(RefusedSocketsRecord {
                sockets: vec![socket(1), socket(2)],
                omitted: 0,
            })
        );
        let exactly = RefusedSocketsRecord::of((0..MAX_REFUSED_SOCKETS).map(socket)).unwrap();
        assert_eq!(exactly.sockets.len(), MAX_REFUSED_SOCKETS);
        assert_eq!(exactly.omitted, 0);
        let past = MAX_REFUSED_SOCKETS.saturating_add(5);
        let capped =
            RefusedSocketsRecord::of((0..past).rev().map(socket).chain([socket(0)])).unwrap();
        assert_eq!(
            capped.sockets,
            (0..MAX_REFUSED_SOCKETS).map(socket).collect::<Vec<_>>()
        );
        assert_eq!(capped.omitted, 5);
    }

    /// The names looked up round-trip, with the overflow counter, whether the
    /// command went past the cap or not, and so does a record without them.
    #[test]
    fn the_names_looked_up_round_trip_with_the_overflow_counter() {
        for omitted in [0, 3, u64::MAX] {
            let mut record = record();
            record.lookups = Some(LookupsRecord {
                omitted,
                ..lookups()
            });
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
        }
        let mut without = record();
        without.lookups = None;
        let bytes = minicbor::to_vec(&without).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), without);
    }

    /// An address of a looked-up name that is neither 4 nor 16 bytes does not
    /// decode.
    #[test]
    fn a_looked_up_address_of_another_length_does_not_decode() {
        let bytes = minicbor::to_vec(minicbor::bytes::ByteVec::from(vec![1, 2, 3])).unwrap();
        assert!(minicbor::decode::<LookupAddress>(&bytes).is_err());
    }

    /// The files a run rewrote: one whose content changed, one with the same
    /// content, and one that was not compared.
    fn rewritten() -> Vec<ChangedRead> {
        vec![
            ChangedRead {
                path: PathBuf::from("/p/a\u{e9}"),
                written: true,
                content: Some(true),
            },
            ChangedRead {
                path: PathBuf::from("/p/b"),
                written: true,
                content: Some(false),
            },
            ChangedRead {
                path: PathBuf::from("/p/c"),
                written: true,
                content: None,
            },
        ]
    }

    /// The metadata of a regular file that was not read.
    fn file_meta() -> FileMeta {
        FileMeta {
            size: 14,
            mtime_nanos: 1_764_756_131_000_000_000,
            ctime_nanos: 1_764_756_131_000_000_000,
            inode: 1_234,
            device: 64_769,
            mode: 0o100_644,
            owner: Owner {
                uid: 1_000,
                gid: 1_000,
            },
        }
    }

    /// A machine state with every part.
    fn machine_state() -> MachineStateRecord {
        MachineStateRecord {
            kernel: Some(KernelRecord {
                release: "6.12.0".to_owned(),
                version: "#1 SMP".to_owned(),
            }),
            limits: Some(vec![LimitRecord {
                resource: "nofile".to_owned(),
                soft: Some(1_024),
                hard: None,
            }]),
            affinity: Some(vec![0, 1]),
            memory: Some(MemoryRecord {
                total: 8_000,
                available: 4_000,
            }),
            filesystem: Some(FileSystemRecord {
                kind: 0xEF53,
                flags: 0x1020,
            }),
            disk: Some(DiskRecord {
                size: 100_000,
                free: 40_000,
            }),
        }
    }

    /// A change of the kernel release.
    fn kernel_change() -> MachineChange {
        MachineChange {
            value: "kernel release".to_owned(),
            old: "6.12.0".to_owned(),
            new: "6.13.0".to_owned(),
        }
    }

    /// One difference of each kind of change, with access kinds that vary: read,
    /// probe, several kinds, and none.
    fn differences() -> Vec<Difference> {
        [
            Change::Appeared,
            Change::Disappeared,
            Change::Type {
                old: None,
                new: None,
            },
            Change::Type {
                old: Some(PathType::File),
                new: Some(PathType::Unreadable),
            },
            Change::Permissions {
                old: 0o4755,
                new: 0o644,
            },
            Change::Owner {
                old: Owner {
                    uid: 1_000,
                    gid: 1_000,
                },
                new: Owner { uid: 0, gid: 0 },
            },
            Change::Timestamps {
                old: Times {
                    mtime_nanos: 1,
                    ctime_nanos: -2,
                },
                new: Times {
                    mtime_nanos: 3,
                    ctime_nanos: 4,
                },
            },
            Change::Size { old: 1, new: 2 },
            Change::Content,
            Change::Metadata {
                old: file_meta(),
                new: FileMeta {
                    inode: 5_678,
                    mtime_nanos: -1,
                    ..file_meta()
                },
            },
            Change::Entries {
                appeared: Vec::new(),
                disappeared: Vec::new(),
                retyped: Vec::new(),
            },
            Change::Entries {
                appeared: vec![DirEntry {
                    name: b"new\xff".to_vec(),
                    kind: EntryKind::Directory,
                }],
                disappeared: vec![DirEntry {
                    name: b"old".to_vec(),
                    kind: EntryKind::File,
                }],
                retyped: vec![DirEntry {
                    name: b"kind".to_vec(),
                    kind: EntryKind::Symlink,
                }],
            },
            Change::Order,
            attributes_change(),
            Change::Attributes {
                appeared: Vec::new(),
                disappeared: Vec::new(),
                changed: Vec::new(),
            },
            Change::LinkTarget {
                old: PathBuf::from("a"),
                new: PathBuf::from("b\u{e9}"),
            },
        ]
        .into_iter()
        .zip(
            [
                AccessBits(AccessBits::READ),
                AccessBits(AccessBits::PROBE),
                AccessBits(AccessBits::READ | AccessBits::PROBE | AccessBits::WRITE),
                AccessBits(0),
            ]
            .into_iter()
            .cycle(),
        )
        .map(|(change, access)| {
            Difference {
                path: PathBuf::from("/in"),
                change,
                access,
            }
        })
        .collect()
    }

    /// One run reason of each kind, with one difference of each kind.
    fn reasons() -> Vec<RunReason> {
        let differences = differences();
        let whys = [
            NotCachedReason::Signaled { signal: 9 },
            NotCachedReason::Interrupted { signal: 2 },
            NotCachedReason::InterruptedExited { code: 130 },
            NotCachedReason::Incomplete {
                detail: "int 0x80".to_owned(),
            },
            NotCachedReason::StartFailed {
                message: "out of memory".to_owned(),
            },
            changed_after_read(),
            unknown_system_calls(),
        ];
        let mut reasons = vec![
            RunReason::NeverRun,
            RunReason::Always,
            RunReason::TaskCacheNever,
            RunReason::InputsChanged {
                differences: differences.clone(),
                machine: vec![kernel_change()],
            },
            RunReason::InputsChanged {
                differences: differences.clone(),
                machine: Vec::new(),
            },
        ];
        reasons.extend(whys.into_iter().map(|why| {
            RunReason::NotCached {
                why,
                differences: differences.clone(),
            }
        }));
        reasons
    }

    #[test]
    fn run_reasons_round_trip() {
        for reason in reasons() {
            let mut record = record();
            record.reason = reason;
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
        }
    }

    /// The reason of a step whose task is marked `cache=never` encodes differently
    /// from every other run reason, and a record that holds it round-trips.
    #[test]
    fn the_task_cache_never_reason_encodes_and_round_trips() {
        let reasons = reasons();
        let encoded: Vec<Vec<u8>> = reasons
            .iter()
            .map(|reason| minicbor::to_vec(reason).unwrap())
            .collect();
        let never = minicbor::to_vec(&RunReason::TaskCacheNever).unwrap();
        assert_eq!(
            minicbor::decode::<RunReason>(&never).unwrap(),
            RunReason::TaskCacheNever
        );
        let matching: Vec<&RunReason> = reasons
            .iter()
            .zip(&encoded)
            .filter(|(_, bytes)| **bytes == never)
            .map(|(reason, _)| reason)
            .collect();
        assert_eq!(matching, [&RunReason::TaskCacheNever]);
        let mut record = record();
        record.reason = RunReason::TaskCacheNever;
        let bytes = minicbor::to_vec(&record).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
    }

    /// The reason of a step that ran because `kizz run --no-cache` was given encodes
    /// differently from every other run reason, and a record that holds it
    /// round-trips.
    #[test]
    fn the_run_no_cache_reason_encodes_and_round_trips() {
        let no_cache = minicbor::to_vec(&RunReason::RunNoCache).unwrap();
        assert_eq!(
            minicbor::decode::<RunReason>(&no_cache).unwrap(),
            RunReason::RunNoCache
        );
        for reason in reasons() {
            assert_ne!(minicbor::to_vec(&reason).unwrap(), no_cache, "{reason:?}");
        }
        let mut record = record();
        record.reason = RunReason::RunNoCache;
        let bytes = minicbor::to_vec(&record).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
    }

    /// The interactive flag is the last field of the specification encoding, and
    /// the reason of an interactive step encodes differently from every other run
    /// reason; a record with both round-trips.
    #[test]
    fn the_interactive_flag_and_reason_encode_and_round_trip() {
        let mut spec = record().spec;
        let plain = minicbor::to_vec(&spec).unwrap();
        spec.interactive = true;
        let interactive = minicbor::to_vec(&spec).unwrap();
        assert!(plain.ends_with(b"\xF4\xF4"), "{plain:x?}");
        assert!(interactive.ends_with(b"\xF4\xF5"), "{interactive:x?}");
        assert_eq!(
            minicbor::decode::<StepSpecRecord>(&interactive).unwrap(),
            spec
        );
        let reason = minicbor::to_vec(&RunReason::Interactive).unwrap();
        assert_eq!(
            minicbor::decode::<RunReason>(&reason).unwrap(),
            RunReason::Interactive
        );
        for other in reasons()
            .into_iter()
            .chain([RunReason::RunNoCache, RunReason::Untraced])
        {
            assert_ne!(minicbor::to_vec(&other).unwrap(), reason, "{other:?}");
        }
        let mut record = record();
        record.spec = spec;
        record.reason = RunReason::Interactive;
        let bytes = minicbor::to_vec(&record).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
    }

    #[test]
    fn exits_and_not_cached_markers_round_trip() {
        let exits = [
            StepExit::Exited { code: -1 },
            StepExit::Signaled { signal: 2 },
            StepExit::ProgramNotFound,
            StepExit::ProgramNotExecutable,
            StepExit::NotStarted,
        ];
        let markers = [
            None,
            Some(NotCachedReason::Interrupted { signal: 2 }),
            Some(NotCachedReason::InterruptedExited { code: 130 }),
            Some(NotCachedReason::Incomplete {
                detail: "int 0x80".to_owned(),
            }),
            Some(NotCachedReason::StartFailed {
                message: "out of memory".to_owned(),
            }),
            Some(changed_after_read()),
            Some(unknown_system_calls()),
        ];
        for exit in exits {
            for not_cached in markers.clone() {
                let mut record = record();
                record.exit = exit;
                record.not_cached = not_cached;
                let bytes = minicbor::to_vec(&record).unwrap();
                assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
            }
        }
    }

    /// The step metadata round-trips: a record never hit, and one hit, with
    /// counters at their largest values.
    #[test]
    fn the_step_metadata_round_trips() {
        for last_hit in [None, Some(Stamp::from_parts(3_000, 1).unwrap())] {
            let mut record = record();
            record.last_hit = last_hit;
            record.total_runs = u64::MAX;
            record.cumulative_run_time = u64::MAX;
            record.total_hits = u64::MAX;
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
        }
    }

    /// A run counts its duration rounded up to a millisecond, and at least 1 ms.
    #[test]
    fn a_run_counts_whole_milliseconds_and_at_least_one() {
        assert_eq!(run_millis(0), 1);
        assert_eq!(run_millis(1), 1);
        assert_eq!(run_millis(1_000_000), 1);
        assert_eq!(run_millis(1_000_001), 2);
        assert_eq!(run_millis(u64::MAX), u64::MAX.div_ceil(1_000_000));
    }

    /// Two runs and three hits: the runs add up, the hits carry over a run, and the
    /// stamp is always the later of the last run and the last hit.
    #[test]
    fn runs_and_hits_count_up_and_the_stamp_is_the_later_of_both() {
        let stamp = |millis| Stamp::from_parts(millis, 0).unwrap();
        let mut first = record();
        first.duration_nanos = 2_500_000;
        first.record_run(None, stamp(10_000));
        assert_eq!(first.run_finished, stamp(10_000));
        assert_eq!(first.run_started, 9_997);
        assert_eq!(first.total_runs, 1);
        assert_eq!(first.cumulative_run_time, 3);
        assert_eq!(first.last_hit, None);
        assert_eq!(first.total_hits, 0);
        assert_eq!(first.stamp(), stamp(10_000));
        first.record_hit(stamp(11_000));
        assert_eq!(first.stamp(), stamp(11_000));

        let mut second = record();
        second.duration_nanos = 0;
        second.record_run(Some(&first), stamp(12_000));
        assert_eq!(second.total_runs, 2);
        assert_eq!(second.cumulative_run_time, 4);
        assert_eq!(second.run_started, 11_999);
        assert_eq!(second.last_hit, Some(stamp(11_000)));
        assert_eq!(second.total_hits, 1);
        assert_eq!(second.stamp(), stamp(12_000));
        second.record_hit(stamp(13_000));
        second.record_hit(stamp(14_000));
        assert_eq!(second.total_hits, 3);
        assert_eq!(second.last_hit, Some(stamp(14_000)));
        assert_eq!(second.stamp(), stamp(14_000));
        assert_eq!(second.own_stamp(), Some(stamp(14_000)));
    }

    /// Counters at `u64::MAX` stay there, and a duration longer than the time since
    /// the epoch starts the run at 0, with no panic.
    #[test]
    fn counters_saturate_and_a_long_run_starts_at_zero() {
        let mut full = record();
        full.total_runs = u64::MAX;
        full.cumulative_run_time = u64::MAX;
        full.total_hits = u64::MAX;
        let mut next = record();
        next.duration_nanos = u64::MAX;
        next.record_run(Some(&full), Stamp::from_parts(5, 0).unwrap());
        assert_eq!(next.total_runs, u64::MAX);
        assert_eq!(next.cumulative_run_time, u64::MAX);
        assert_eq!(next.run_started, 0);
        next.record_hit(Stamp::from_parts(6, 0).unwrap());
        assert_eq!(next.total_hits, u64::MAX);
    }

    /// A timestamp change names each time that changed, old and new, in seconds
    /// with nine decimals.
    #[test]
    fn timestamp_changes_display() {
        let times = |mtime_nanos, ctime_nanos| {
            Times {
                mtime_nanos,
                ctime_nanos,
            }
        };
        let shown: Vec<String> = [
            (
                times(1_700_000_000_000_000_000, 1_700_000_000_000_000_000),
                times(1_700_000_001_500_000_000, 1_700_000_000_000_000_000),
            ),
            (times(1, 2), times(1, -1_000_000_001)),
            (times(0, 0), times(1, 2)),
        ]
        .into_iter()
        .map(|(old, new)| Change::Timestamps { old, new }.to_string())
        .collect();
        assert_eq!(shown, [
            "timestamps changed: modification time from 1700000000.000000000 to \
             1700000001.500000000",
            "timestamps changed: change time from 0.000000002 to -1.000000001",
            "timestamps changed: modification time from 0.000000000 to 0.000000001, change \
             time from 0.000000000 to 0.000000002",
        ]);
    }

    /// A type change names both types when both are known, and a metadata change
    /// names every field that differs, old and new, in a fixed order, and no field
    /// that is equal.
    #[test]
    fn type_and_metadata_changes_display() {
        let shown: Vec<String> = [
            Change::Type {
                old: None,
                new: None,
            },
            Change::Type {
                old: Some(PathType::File),
                new: Some(PathType::Directory),
            },
            Change::Type {
                old: Some(PathType::CharDevice),
                new: None,
            },
            Change::Metadata {
                old: file_meta(),
                new: file_meta(),
            },
            Change::Metadata {
                old: file_meta(),
                new: FileMeta {
                    size: 19,
                    inode: 5_678,
                    mtime_nanos: 1_764_756_463_000_000_000,
                    ..file_meta()
                },
            },
            Change::Metadata {
                old: file_meta(),
                new: FileMeta {
                    size: 15,
                    mtime_nanos: 1_764_756_131_500_000_000,
                    ctime_nanos: 7,
                    inode: 1,
                    device: 2,
                    mode: 0o104_755,
                    owner: Owner { uid: 0, gid: 0 },
                },
            },
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(shown, [
            "type changed",
            "type file → directory",
            "type changed",
            "metadata changed",
            "metadata changed: size 14 → 19, modified 1764756131.000000000 → \
             1764756463.000000000, inode 1234 → 5678",
            "metadata changed: size 14 → 15, modified 1764756131.000000000 → \
             1764756131.500000000, changed 1764756131.000000000 → 0.000000007, inode 1234 \
             → 1, device 64769 → 2, mode 0644 → 4755, owner 1000:1000 → 0:0",
        ]);
        let names: Vec<&str> = PathType::ALL.iter().map(|kind| kind.name()).collect();
        assert_eq!(names, [
            "file",
            "directory",
            "symlink",
            "block device",
            "character device",
            "fifo",
            "socket",
            "other",
            "unreadable",
        ]);
    }

    #[test]
    fn changes_and_reasons_display() {
        let shown: Vec<String> = [
            Change::Appeared,
            Change::Disappeared,
            Change::Permissions {
                old: 0o755,
                new: 0o644,
            },
            Change::Permissions {
                old: 0o7777,
                new: 0,
            },
            Change::Owner {
                old: Owner {
                    uid: 1_000,
                    gid: 1_000,
                },
                new: Owner { uid: 0, gid: 0 },
            },
            Change::Size { old: 1, new: 2 },
            Change::Content,
            Change::Entries {
                appeared: Vec::new(),
                disappeared: Vec::new(),
                retyped: Vec::new(),
            },
            Change::Order,
            Change::LinkTarget {
                old: PathBuf::from("a"),
                new: PathBuf::from("b"),
            },
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(shown, [
            "appeared",
            "disappeared",
            "permissions changed from 0755 to 0644",
            "permissions changed from 7777 to 0000",
            "owner changed from 1000:1000 to 0:0",
            "size changed from 1 to 2 bytes",
            "content changed (hash differs)",
            "entries changed",
            "order of entries changed",
            "link target changed from a to b",
        ]);
        let difference = Difference {
            path: PathBuf::from("/in"),
            change: Change::Content,
            access: AccessBits(AccessBits::READ),
        };
        assert_eq!(
            difference.to_string(),
            "/in: content changed (hash differs)"
        );
        let whys: Vec<String> = [
            NotCachedReason::Signaled { signal: 9 },
            NotCachedReason::Interrupted { signal: 2 },
            NotCachedReason::InterruptedExited { code: 130 },
            NotCachedReason::Incomplete {
                detail: "lost a process".to_owned(),
            },
            NotCachedReason::StartFailed {
                message: "out of memory".to_owned(),
            },
            changed_after_read(),
            NotCachedReason::ChangedAfterRead {
                files: vec![ChangedRead {
                    path: PathBuf::from("/p/in"),
                    written: false,
                    content: None,
                }],
            },
            unknown_system_calls(),
            NotCachedReason::UnknownSystemCalls { numbers: vec![400] },
            NotCachedReason::UnknownSystemCalls {
                numbers: vec![1, 2, 3],
            },
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(whys, [
            "killed by signal 9",
            "interrupted, and stopped by signal 2",
            "interrupted, and exited with code 130",
            "incompletely traced: lost a process",
            "could not start: out of memory",
            "2 files changed after the command read them:\n  /p/a\u{e9}: written by this \
             command\n  /p/b: changed by something else while the command ran",
            "a file changed after the command read it:\n  /p/in: changed by something else \
             while the command ran",
            "the command made 2 system calls that the tracer does not know:\n  system call \
             400\n  system call 1000000",
            "the command made a system call that the tracer does not know:\n  system call 400",
            "the command made 3 system calls that the tracer does not know:\n  system call 1\n  \
             system call 2\n  system call 3",
        ]);
        assert_eq!(system_call_numbers(&[]), "no system call");
        assert_eq!(system_call_numbers(&[1, 2]), "system calls 1 and 2");
    }

    #[test]
    fn step_records_round_trip_with_stable_bytes() {
        let record = record();
        let first = minicbor::to_vec(&record).unwrap();
        let second = minicbor::to_vec(record.clone()).unwrap();
        assert_eq!(first, second);
        assert_eq!(minicbor::decode::<StepRecord>(&first).unwrap(), record);
    }

    /// The bytes of a record's last fields: the outputs, then the step metadata
    /// (`run_finished`, `last_hit`, `total_runs`, `cumulative_run_time`,
    /// `total_hits`), then the names looked up, when there are any.
    fn outputs_and_metadata(record: &StepRecord) -> Vec<u8> {
        [
            minicbor::to_vec(&record.outputs).unwrap(),
            minicbor::to_vec(record.run_finished).unwrap(),
            minicbor::to_vec(record.last_hit).unwrap(),
            minicbor::to_vec(record.total_runs).unwrap(),
            minicbor::to_vec(record.cumulative_run_time).unwrap(),
            minicbor::to_vec(record.total_hits).unwrap(),
            record
                .lookups
                .as_ref()
                .map_or_else(Vec::new, |lookups| minicbor::to_vec(lookups).unwrap()),
        ]
        .concat()
    }

    #[test]
    fn records_use_definite_lengths() {
        let bytes = minicbor::to_vec(record()).unwrap();
        // A definite-length array of twenty-four fields, then the specification as
        // a definite-length array of sixteen.
        assert_eq!(bytes.get(..3), Some(&[0x98, 0x18, 0x90][..]));
        // The environment is a definite-length map of two entries, sorted by name
        // whatever the insertion order.
        let encoded_env = minicbor::to_vec(&record().spec.env).unwrap();
        assert_eq!(encoded_env, b"\xa2\x61A\x611\x61B\x612");
    }

    #[test]
    fn owners_round_trip_sorted_and_without_repeats() {
        let record = record();
        let bytes = minicbor::to_vec(&record).unwrap();
        let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
        assert_eq!(decoded.owners, record.owners);
        let order: Vec<(&str, u32)> = decoded
            .owners
            .iter()
            .map(|owner| (owner.file.to_str().unwrap(), owner.index))
            .collect();
        assert_eq!(order, [
            ("/a\u{e9}/kizz.md", 1),
            ("/a\u{e9}/kizz.md", 3),
            ("/b/kizz.md", 0)
        ]);
        // The owners come before the unknown system calls, the connections and the
        // machine state, a definite-length array of three task identities, each an
        // array of the file's bytes and the block index.
        let owners = minicbor::to_vec(&record.owners).unwrap();
        let numbers = minicbor::to_vec(&record.unknown_system_calls).unwrap();
        let connections = minicbor::to_vec(&record.connections).unwrap();
        let machine = minicbor::to_vec(&record.machine).unwrap();
        let rewritten = minicbor::to_vec(&record.rewritten).unwrap();
        let outputs = outputs_and_metadata(&record);
        assert!(
            bytes.ends_with(
                &[
                    owners.as_slice(),
                    numbers.as_slice(),
                    connections.as_slice(),
                    machine.as_slice(),
                    rewritten.as_slice(),
                    outputs.as_slice(),
                ]
                .concat()
            )
        );
        assert_eq!(owners.first(), Some(&0x83));
        // A record with no owner keeps an empty set.
        let mut unowned = record;
        unowned.owners.clear();
        let bytes = minicbor::to_vec(&unowned).unwrap();
        assert!(
            bytes.ends_with(
                &[
                    &[0x80_u8][..],
                    numbers.as_slice(),
                    connections.as_slice(),
                    machine.as_slice(),
                    rewritten.as_slice(),
                    outputs.as_slice(),
                ]
                .concat()
            )
        );
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), unowned);
    }

    #[test]
    fn access_bits_report_their_kinds() {
        let bits = AccessBits(AccessBits::READ | AccessBits::EXEC);
        assert!(bits.contains(AccessBits::READ));
        assert!(bits.contains(AccessBits::EXEC));
        assert!(!bits.contains(AccessBits::PROBE));
        assert_eq!(minicbor::to_vec(bits).unwrap(), [0x11]);
    }

    /// File states carry the owner as the last field of their metadata, directory
    /// states carry their mode, owner, and times whether or not they were listed,
    /// and both encode deterministically and round-trip.
    #[test]
    fn file_and_directory_states_carry_mode_owner_and_times() {
        let owner = Owner {
            uid: 1_000,
            gid: 100,
        };
        let meta = FileMeta {
            size: 3,
            mtime_nanos: 1,
            ctime_nanos: 2,
            inode: 4,
            device: 5,
            mode: 0o104_755,
            owner,
        };
        let owner_bytes = minicbor::to_vec(owner).unwrap();
        assert_eq!(owner_bytes, [0x82, 0x19, 0x03, 0xE8, 0x18, 0x64]);
        let meta_bytes = minicbor::to_vec(meta).unwrap();
        // A definite-length array of seven fields, ending with the owner.
        assert_eq!(meta_bytes.first(), Some(&0x87));
        assert!(meta_bytes.ends_with(&owner_bytes));
        let times = meta.times();
        assert_eq!(times, Times {
            mtime_nanos: 1,
            ctime_nanos: 2,
        });
        let times_bytes = minicbor::to_vec(times).unwrap();
        // A definite-length array of the modification and change times.
        assert_eq!(times_bytes, [0x82, 0x01, 0x02]);

        let file = PathState::File {
            meta,
            hash: Some(ContentHash([1; 32])),
        };
        let checked = PathState::Directory {
            mode: 0o041_777,
            owner,
            listing: None,
            times,
        };
        let listed = PathState::Directory {
            mode: 0o040_755,
            owner,
            listing: Some(Listing {
                hash: ContentHash([2; 32]),
                entries: Some(Vec::new()),
                sorted_hash: ContentHash([2; 32]),
            }),
            times,
        };
        for state in [file, checked.clone(), listed] {
            let first = minicbor::to_vec(&state).unwrap();
            assert_eq!(first, minicbor::to_vec(&state).unwrap());
            assert_eq!(minicbor::decode::<PathState>(&first).unwrap(), state);
        }
        // The mode, the owner, and each time reach the bytes of a directory state,
        // whose times are its last field.
        let other_owner = PathState::Directory {
            mode: 0o041_777,
            owner: Owner { uid: 0, gid: 100 },
            listing: None,
            times,
        };
        let other_mode = PathState::Directory {
            mode: 0o040_777,
            owner,
            listing: None,
            times,
        };
        let later_modification = PathState::Directory {
            mode: 0o041_777,
            owner,
            listing: None,
            times: Times {
                mtime_nanos: 7,
                ..times
            },
        };
        let later_change = PathState::Directory {
            mode: 0o041_777,
            owner,
            listing: None,
            times: Times {
                ctime_nanos: 7,
                ..times
            },
        };
        let checked = minicbor::to_vec(&checked).unwrap();
        assert!(checked.ends_with(&times_bytes));
        for other in [other_owner, other_mode, later_modification, later_change] {
            assert_ne!(checked, minicbor::to_vec(&other).unwrap());
        }
        assert_eq!(permission_bits(meta.mode), 0o4755);
        assert_eq!(PERMISSION_BITS, 0o7777);
    }

    /// The `timestamps` option precedes the `machine` names, the untraced flag and
    /// the interactive flag; both timestamp option values round-trip.
    #[test]
    fn the_timestamps_option_encodes_deterministically_and_round_trips() {
        for timestamps in [false, true] {
            let mut spec = record().spec;
            spec.timestamps = timestamps;
            spec.machine = Vec::new();
            let first = minicbor::to_vec(&spec).unwrap();
            assert_eq!(first, minicbor::to_vec(&spec).unwrap());
            let expected = [if timestamps { 0xF5 } else { 0xF4 }, 0x80, 0xF4, 0xF4];
            assert_eq!(
                first.get(first.len().saturating_sub(4)..),
                Some(&expected[..])
            );
            assert_eq!(minicbor::decode::<StepSpecRecord>(&first).unwrap(), spec);
        }
    }

    /// The `machine` names precede the untraced and interactive flags in the
    /// specification encoding, as an array of text strings; and the machine state is
    /// the last field of the record. Both encode deterministically and round-trip, a
    /// state whose parts could not be read included.
    #[test]
    fn machine_names_and_state_encode_deterministically_and_round_trip() {
        let mut spec = record().spec;
        let first = minicbor::to_vec(&spec).unwrap();
        assert_eq!(first, minicbor::to_vec(&spec).unwrap());
        assert!(
            first.ends_with(b"\x82\x66kernel\x66memory\xF4\xF4"),
            "{first:x?}"
        );
        assert_eq!(minicbor::decode::<StepSpecRecord>(&first).unwrap(), spec);
        spec.machine = vec!["disk".to_owned()];
        let other = minicbor::to_vec(&spec).unwrap();
        assert!(other.ends_with(b"\x81\x64disk\xF4\xF4"), "{other:x?}");

        let state = minicbor::to_vec(machine_state()).unwrap();
        let rewritten = minicbor::to_vec(rewritten()).unwrap();
        let mut record = record();
        let outputs = outputs_and_metadata(&record);
        let bytes = minicbor::to_vec(&record).unwrap();
        assert!(bytes.ends_with(&[state, rewritten, outputs].concat()));
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
        record.machine = MachineStateRecord::default();
        let unknown = minicbor::to_vec(&record).unwrap();
        assert_eq!(unknown, minicbor::to_vec(&record).unwrap());
        assert_eq!(minicbor::decode::<StepRecord>(&unknown).unwrap(), record);
    }

    /// An entries change names what appeared, disappeared, and changed type, each
    /// group only when it is not empty and with at most ten names, and an order
    /// change says that only the order changed.
    #[test]
    fn entries_and_order_changes_display() {
        let entry = |name: &str| {
            DirEntry {
                name: name.as_bytes().to_vec(),
                kind: EntryKind::File,
            }
        };
        let many: Vec<DirEntry> = (0..12)
            .map(|index| entry(&format!("f{index:02}")))
            .collect();
        let shown: Vec<String> = [
            Change::Entries {
                appeared: vec![entry("b.txt")],
                disappeared: vec![entry("a.txt"), entry("c.txt")],
                retyped: vec![entry("d")],
            },
            Change::Entries {
                appeared: Vec::new(),
                disappeared: vec![entry("gone")],
                retyped: Vec::new(),
            },
            Change::Entries {
                appeared: many,
                disappeared: Vec::new(),
                retyped: vec![DirEntry {
                    name: b"x\xff".to_vec(),
                    kind: EntryKind::Directory,
                }],
            },
            Change::Order,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let many_and_invalid = format!(
            "entries changed: + `f00`, + `f01`, + `f02`, + `f03`, + `f04`, + `f05`, + `f06`, + \
             `f07`, + `f08`, + `f09` and 2 more, ~ `x{}`",
            char::REPLACEMENT_CHARACTER
        );
        assert_eq!(shown, [
            "entries changed: + `b.txt`, - `a.txt`, - `c.txt`, ~ `d`",
            "entries changed: - `gone`",
            many_and_invalid.as_str(),
            "order of entries changed",
        ]);
    }

    /// A listing keeps its entries in the order given, encodes deterministically as
    /// a definite-length array of the ordered hash, the entries, and the sorted
    /// hash, and round-trips, with or without its entries.
    #[test]
    fn listings_keep_their_order_encode_deterministically_and_round_trip() {
        let entries = vec![
            DirEntry {
                name: b"z".to_vec(),
                kind: EntryKind::File,
            },
            DirEntry {
                name: b"a".to_vec(),
                kind: EntryKind::Directory,
            },
        ];
        let listed = Listing {
            hash: ContentHash([4; 32]),
            entries: Some(entries.clone()),
            sorted_hash: ContentHash([5; 32]),
        };
        let large = Listing {
            entries: None,
            ..listed.clone()
        };
        for listing in [&listed, &large] {
            let first = minicbor::to_vec(listing).unwrap();
            assert_eq!(first, minicbor::to_vec(listing).unwrap());
            assert_eq!(first.first(), Some(&0x83));
            assert!(first.ends_with(&minicbor::to_vec(ContentHash([5; 32])).unwrap()));
            assert_eq!(&minicbor::decode::<Listing>(&first).unwrap(), listing);
        }
        let decoded = minicbor::decode::<Listing>(&minicbor::to_vec(&listed).unwrap()).unwrap();
        assert_eq!(decoded.entries, Some(entries.clone()));
        // The same entries in another order encode differently.
        let reversed = Listing {
            entries: Some(entries.into_iter().rev().collect()),
            ..listed.clone()
        };
        assert_ne!(
            minicbor::to_vec(&listed).unwrap(),
            minicbor::to_vec(&reversed).unwrap()
        );
    }

    /// The reason of a run in which two files changed after the command read them:
    /// one that the command wrote, with a path that is not ASCII, and one that
    /// something else changed.
    fn changed_after_read() -> NotCachedReason {
        NotCachedReason::ChangedAfterRead {
            files: vec![
                ChangedRead {
                    path: PathBuf::from("/p/a\u{e9}"),
                    written: true,
                    content: None,
                },
                ChangedRead {
                    path: PathBuf::from("/p/b"),
                    written: false,
                    content: None,
                },
            ],
        }
    }

    /// The reason of a run that made the system calls 400 and 1,000,000, which the
    /// tracer does not know.
    fn unknown_system_calls() -> NotCachedReason {
        NotCachedReason::UnknownSystemCalls {
            numbers: vec![400, 1_000_000],
        }
    }

    /// The reason for unknown system calls encodes deterministically, as variant 6
    /// with a definite-length array of the numbers, and round-trips, alone and as a
    /// record's marker; the numbers of a record encode as its field 13, after the
    /// owners, and round-trip with a marker and without one.
    #[test]
    fn unknown_system_calls_encode_deterministically_and_round_trip() {
        let why = unknown_system_calls();
        let first = minicbor::to_vec(&why).unwrap();
        assert_eq!(first, minicbor::to_vec(why.clone()).unwrap());
        // The variant index, then its one field: an array of 400 and 1,000,000.
        assert_eq!(first, [
            0x82, 0x06, 0x81, 0x82, 0x19, 0x01, 0x90, 0x1A, 0x00, 0x0F, 0x42, 0x40
        ]);
        assert_eq!(minicbor::decode::<NotCachedReason>(&first).unwrap(), why);
        let numbers = minicbor::to_vec(vec![400_u32, 1_000_000]).unwrap();
        let connections = minicbor::to_vec(connections()).unwrap();
        let machine = minicbor::to_vec(machine_state()).unwrap();
        let rewritten = minicbor::to_vec(rewritten()).unwrap();
        let outputs = outputs_and_metadata(&record());
        for not_cached in [Some(why), None] {
            let mut record = record();
            record.not_cached = not_cached;
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(bytes, minicbor::to_vec(&record).unwrap());
            assert!(
                bytes.ends_with(
                    &[
                        numbers.as_slice(),
                        connections.as_slice(),
                        machine.as_slice(),
                        rewritten.as_slice(),
                        outputs.as_slice(),
                    ]
                    .concat()
                )
            );
            let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
            assert_eq!(decoded, record);
            assert_eq!(decoded.unknown_system_calls, [400, 1_000_000]);
        }
        let mut none = record();
        none.unknown_system_calls = Vec::new();
        let bytes = minicbor::to_vec(&none).unwrap();
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), none);
    }

    /// One connection of each kind, sorted: an IPv4 address, an IPv6 address with a
    /// scope, a Unix socket by path, and an abstract name with a zero byte.
    fn connections() -> Vec<Connection> {
        vec![
            Connection::Ipv4 {
                address: [127, 0, 0, 1],
                port: 80,
            },
            Connection::Ipv6 {
                address: [0xFE, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                port: 443,
                scope: 2,
            },
            Connection::UnixPath {
                path: PathBuf::from("/run/s"),
                resolved: None,
            },
            Connection::UnixAbstract {
                name: b"k\0x".to_vec(),
            },
        ]
    }

    /// Each connection encodes deterministically, as its variant index with a
    /// definite-length array of its fields, addresses, paths and names as byte
    /// strings, and round-trips; the connections of a record encode as its field
    /// 14, after the unknown system calls, and round-trip with a marker and
    /// without one, and with no connection at all.
    #[test]
    fn connections_encode_deterministically_and_round_trip() {
        let [ipv4, ipv6, path, abstract_name] = connections().try_into().unwrap();
        let expected: [(&Connection, Vec<u8>); 4] = [
            (&ipv4, vec![
                0x82, 0x00, 0x82, 0x44, 0x7F, 0x00, 0x00, 0x01, 0x18, 0x50,
            ]),
            (&ipv6, {
                let mut bytes = vec![0x82, 0x01, 0x83, 0x50, 0xFE, 0x80];
                bytes.extend([0; 13]);
                bytes.extend([0x01, 0x19, 0x01, 0xBB, 0x02]);
                bytes
            }),
            (&path, vec![
                0x82, 0x02, 0x81, 0x46, b'/', b'r', b'u', b'n', b'/', b's',
            ]),
            (&abstract_name, vec![
                0x82, 0x03, 0x81, 0x43, b'k', 0x00, b'x',
            ]),
        ];
        for (connection, bytes) in expected {
            let first = minicbor::to_vec(connection).unwrap();
            assert_eq!(first, minicbor::to_vec(connection.clone()).unwrap());
            assert_eq!(first, bytes, "{connection}");
            assert_eq!(minicbor::decode::<Connection>(&first).unwrap(), *connection);
        }
        let listed = minicbor::to_vec(connections()).unwrap();
        assert_eq!(listed.first(), Some(&0x84));
        let machine = minicbor::to_vec(machine_state()).unwrap();
        let rewritten = minicbor::to_vec(rewritten()).unwrap();
        let outputs = outputs_and_metadata(&record());
        for not_cached in [Some(NotCachedReason::Signaled { signal: 9 }), None] {
            let mut record = record();
            record.not_cached = not_cached;
            let bytes = minicbor::to_vec(&record).unwrap();
            assert_eq!(bytes, minicbor::to_vec(&record).unwrap());
            assert!(
                bytes.ends_with(
                    &[
                        listed.as_slice(),
                        machine.as_slice(),
                        rewritten.as_slice(),
                        outputs.as_slice(),
                    ]
                    .concat()
                )
            );
            let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
            assert_eq!(decoded, record);
            assert_eq!(decoded.connections, connections());
        }
        let mut none = record();
        none.connections = Vec::new();
        let bytes = minicbor::to_vec(&none).unwrap();
        assert!(
            bytes.ends_with(
                &[
                    &[0x80][..],
                    machine.as_slice(),
                    rewritten.as_slice(),
                    outputs.as_slice(),
                ]
                .concat()
            )
        );
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), none);
    }

    /// Connections read as an address and port, or as a Unix socket by path or
    /// abstract name with its unprintable bytes escaped, alone and in lists.
    #[test]
    fn connections_read_as_text() {
        let shown: Vec<String> = connections().iter().map(ToString::to_string).collect();
        assert_eq!(shown, [
            "127.0.0.1:80",
            "[fe80::1%2]:443",
            "Unix socket /run/s",
            "abstract Unix socket @k\\x00x",
        ]);
        let relative = |path: &Path| {
            path.strip_prefix("/run")
                .unwrap_or(path)
                .display()
                .to_string()
        };
        assert_eq!(connections_text(&[], relative), "no connection");
        assert_eq!(
            connections_text(&connections()[2..3], relative),
            "Unix socket s"
        );
        assert_eq!(
            connections_text(&connections()[..2], relative),
            "127.0.0.1:80 and [fe80::1%2]:443"
        );
        assert_eq!(
            connections_text(&connections(), relative),
            "127.0.0.1:80, [fe80::1%2]:443, Unix socket s and abstract Unix socket @k\\x00x"
        );
    }

    /// A Unix socket path that the tracer resolved to another path keeps both:
    /// the resolved path is the variant's second field, a byte string, and
    /// round-trips; without it the encoding is the one that a record written
    /// before the field has, which decodes with `None`. Text shows both paths.
    #[test]
    fn a_resolved_unix_socket_path_encodes_as_an_appended_field() {
        let resolved = Connection::UnixPath {
            path: PathBuf::from("/run/s"),
            resolved: Some(PathBuf::from("/run/t")),
        };
        let bytes = minicbor::to_vec(&resolved).unwrap();
        assert_eq!(bytes, [
            0x82, 0x02, 0x82, 0x46, b'/', b'r', b'u', b'n', b'/', b's', 0x46, b'/', b'r', b'u',
            b'n', b'/', b't',
        ]);
        assert_eq!(minicbor::decode::<Connection>(&bytes).unwrap(), resolved);
        let old = [0x82, 0x02, 0x81, 0x46, b'/', b'r', b'u', b'n', b'/', b's'];
        assert_eq!(
            minicbor::decode::<Connection>(&old).unwrap(),
            Connection::UnixPath {
                path: PathBuf::from("/run/s"),
                resolved: None,
            }
        );
        assert_eq!(
            resolved.to_string(),
            "Unix socket /run/s (resolved to /run/t)"
        );
        let relative = |path: &Path| {
            path.strip_prefix("/run")
                .unwrap_or(path)
                .display()
                .to_string()
        };
        assert_eq!(
            connections_text(&[resolved], relative),
            "Unix socket s (resolved to t)"
        );
    }

    /// The reason for files that changed after the command read them encodes
    /// deterministically, as variant 5 with a definite-length array of the files,
    /// each a path as a byte string and whether the command wrote it, and
    /// round-trips, alone and as a record's marker.
    #[test]
    fn changed_after_read_encodes_deterministically_and_round_trips() {
        let why = changed_after_read();
        let first = minicbor::to_vec(&why).unwrap();
        assert_eq!(first, minicbor::to_vec(why.clone()).unwrap());
        let file = minicbor::to_vec(ChangedRead {
            path: PathBuf::from("/p/b"),
            written: false,
            content: None,
        })
        .unwrap();
        // A `None` content at the end is not written.
        assert_eq!(file, b"\x82\x44/p/b\xf4");
        // The variant index, then its one field: an array of two files.
        assert_eq!(first.get(..3), Some(&[0x82, 0x05, 0x81][..]));
        assert_eq!(first.get(3), Some(&0x82));
        assert!(first.ends_with(&file));
        assert_eq!(minicbor::decode::<NotCachedReason>(&first).unwrap(), why);
        let mut record = record();
        record.not_cached = Some(why);
        let bytes = minicbor::to_vec(&record).unwrap();
        assert_eq!(bytes, minicbor::to_vec(&record).unwrap());
        assert_eq!(minicbor::decode::<StepRecord>(&bytes).unwrap(), record);
    }

    /// Whether the content of a file the command wrote changed encodes as the
    /// third field of a changed read, and every value round-trips, alone and in a
    /// record's rewritten files, an empty list included.
    #[test]
    fn rewritten_files_and_their_content_round_trip() {
        for (content, expected) in [
            (None, &b"\x82\x44/p/b\xf5"[..]),
            (Some(true), &b"\x83\x44/p/b\xf5\xf5"[..]),
            (Some(false), &b"\x83\x44/p/b\xf5\xf4"[..]),
        ] {
            let file = ChangedRead {
                path: PathBuf::from("/p/b"),
                written: true,
                content,
            };
            let bytes = minicbor::to_vec(&file).unwrap();
            assert_eq!(bytes, expected, "{content:?}");
            assert_eq!(minicbor::decode::<ChangedRead>(&bytes).unwrap(), file);
        }
        for files in [Vec::new(), rewritten()] {
            let mut record = record();
            record.rewritten = files.clone();
            let outputs = outputs_and_metadata(&record);
            let bytes = minicbor::to_vec(&record).unwrap();
            assert!(bytes.ends_with(&[minicbor::to_vec(&files).unwrap(), outputs].concat()));
            let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
            assert_eq!(decoded.rewritten, files);
            assert_eq!(decoded, record);
        }
    }

    /// A difference keeps the access kinds of its observation: of a path that was
    /// read, one that was only checked, and one used several ways, and they
    /// round-trip as its third field.
    #[test]
    fn differences_keep_their_access_kinds() {
        for access in [
            AccessBits(AccessBits::READ),
            AccessBits(AccessBits::PROBE),
            AccessBits(AccessBits::READ | AccessBits::LIST | AccessBits::XATTR),
        ] {
            let difference = Difference {
                path: PathBuf::from("/in"),
                change: Change::Content,
                access,
            };
            let bytes = minicbor::to_vec(&difference).unwrap();
            assert_eq!(bytes.first(), Some(&0x83));
            assert!(bytes.ends_with(&minicbor::to_vec(access).unwrap()));
            assert_eq!(minicbor::decode::<Difference>(&bytes).unwrap(), difference);
        }
    }

    /// An attribute named `name` whose value hashes to `byte` repeated.
    fn attribute(
        name: &[u8],
        byte: u8,
    ) -> Attribute {
        Attribute {
            name: name.to_vec(),
            hash: ContentHash([byte; 32]),
        }
    }

    /// An attribute change in which one attribute appeared, one disappeared, and
    /// one, whose name is not UTF-8, changed value.
    fn attributes_change() -> Change {
        Change::Attributes {
            appeared: vec![attribute(b"user.new", 1)],
            disappeared: vec![attribute(b"user.old", 2)],
            changed: vec![attribute(b"user.\xff", 3)],
        }
    }

    /// Recorded attributes encode deterministically, each attribute as a
    /// definite-length array of its name as a byte string and its hash, and
    /// round-trip; attributes that could not be read differ from no attributes; and
    /// the attribute change encodes as variant 12 and round-trips, alone and in a
    /// record, as do observations with and without attributes.
    #[test]
    fn attributes_and_their_changes_encode_deterministically_and_round_trip() {
        let mut expected = vec![0x82, 0x46];
        expected.extend_from_slice(b"user.a");
        expected.extend_from_slice(&[0x58, 0x20]);
        expected.extend_from_slice(&[9; 32]);
        assert_eq!(minicbor::to_vec(attribute(b"user.a", 9)).unwrap(), expected);
        let none = Attributes {
            own: Some(Vec::new()),
            pointee: None,
        };
        let unreadable = Attributes {
            own: None,
            pointee: None,
        };
        for recorded in [attributes(), none.clone(), unreadable.clone()] {
            let first = minicbor::to_vec(&recorded).unwrap();
            assert_eq!(first, minicbor::to_vec(recorded.clone()).unwrap());
            assert_eq!(minicbor::decode::<Attributes>(&first).unwrap(), recorded);
        }
        assert_ne!(
            minicbor::to_vec(&none).unwrap(),
            minicbor::to_vec(&unreadable).unwrap()
        );

        let change = attributes_change();
        let first = minicbor::to_vec(&change).unwrap();
        assert_eq!(first, minicbor::to_vec(change.clone()).unwrap());
        assert_eq!(first.get(..3), Some(&[0x82, 0x0C, 0x83][..]));
        assert_eq!(minicbor::decode::<Change>(&first).unwrap(), change);

        let record = record();
        let bytes = minicbor::to_vec(&record).unwrap();
        assert_eq!(bytes, minicbor::to_vec(&record).unwrap());
        let decoded = minicbor::decode::<StepRecord>(&bytes).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(decoded.observations[5].attributes, Some(attributes()));
        assert!(decoded.observations[5].access.contains(AccessBits::XATTR));
        assert_eq!(decoded.observations[0].attributes, None);
    }

    /// An attribute change names what appeared, disappeared, and changed value,
    /// each group only when it is not empty and with at most ten names, and says
    /// only that the attributes changed when it names none.
    #[test]
    fn attribute_changes_display() {
        let many: Vec<Attribute> = (0..12)
            .map(|index| attribute(format!("user.{index:02}").as_bytes(), 0))
            .collect();
        let shown: Vec<String> = [
            attributes_change(),
            Change::Attributes {
                appeared: Vec::new(),
                disappeared: Vec::new(),
                changed: Vec::new(),
            },
            Change::Attributes {
                appeared: Vec::new(),
                disappeared: many,
                changed: vec![attribute(b"user.x", 1)],
            },
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let not_utf8 = format!(
            "extended attributes changed: + `user.new`, - `user.old`, ~ `user.{}`",
            char::REPLACEMENT_CHARACTER
        );
        assert_eq!(shown, [
            not_utf8.as_str(),
            "extended attributes changed",
            "extended attributes changed: - `user.00`, - `user.01`, - `user.02`, - `user.03`, - \
             `user.04`, - `user.05`, - `user.06`, - `user.07`, - `user.08`, - `user.09` and 2 \
             more, ~ `user.x`",
        ]);
        assert_eq!(AccessBits::XATTR, 0b0010_0000);
    }

    #[test]
    fn entry_kinds_have_distinct_codes() {
        let kinds = [
            EntryKind::File,
            EntryKind::Directory,
            EntryKind::Symlink,
            EntryKind::BlockDevice,
            EntryKind::CharDevice,
            EntryKind::Fifo,
            EntryKind::Socket,
            EntryKind::Unknown,
        ];
        let codes: std::collections::BTreeSet<u8> = kinds.iter().map(|kind| kind.code()).collect();
        assert_eq!(codes.len(), kinds.len());
        assert_eq!(ContentHash([0xAB; 32]).to_string(), "ab".repeat(32));
    }
}
