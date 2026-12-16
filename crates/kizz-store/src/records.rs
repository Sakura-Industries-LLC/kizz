// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The typed records of the cache database and the layout of their keys.
//!
//! Every record belongs to a [`Family`], and every key in the database starts with
//! its family's prefix, so a family, or a part of one, is a prefix scan. The rest of
//! the key is the record's [`RecordKey`]:
//!
//! | Family | Prefix | Rest of the key | Record |
//! | --- | --- | --- | --- |
//! | schema version | `meta/` | `schema-version` | [`SchemaVersion`] |
//! | cache identity | `meta/` | `identity` | [`CacheIdentity`](crate::identity::CacheIdentity) |
//! | generation | `meta/` | `generation` | [`Generation`] |
//! | last compaction | `meta/` | `last-compacted` | [`LastCompacted`] |
//! | step records | `step/` | the 32 bytes of the [`StepKey`] | [`StepRecord`](crate::step::StepRecord) |
//! | step positions | `position/` | the [`TaskId`], then the position | [`StepPosition`] |
//! | task records | `task/` | the [`TaskId`] | [`TaskRecord`] |
//! | last writers | `writer/` | the absolute path, as a [`PathKey`] | [`LastWriter`] |
//! | learned order | `order/` | the [`TaskId`] | [`LearnedOrder`] |
//! | fetched sources | `source/` | the canonical URL, as a [`SourceKey`](crate::fetched::SourceKey) | [`SourceRecord`](crate::fetched::SourceRecord) |
//! | mirror destinations | `destination/` | the absolute destination directory, as a [`PathKey`] | [`DestinationRecord`](crate::fetched::DestinationRecord) |
//! | journal, only in a clone | `journal/` | the full database key of the changed entry, as a [`JournalKey`] | [`JournalEntry`] |
//! | delete markers | `deleted/` | the full database key of the removed entry, as a [`DeletedKey`] | [`DeleteMarker`] |
//! | reset markers | `reset/` | the absolute directory of a path reset, as a [`PathKey`] | [`ResetMarker`] |
//!
//! A [`TaskId`] is the bytes of the absolute path of the task's `kizz.md`, a zero
//! byte, which no path contains, and the task's index in the file as four big-endian
//! bytes. Positions are four big-endian bytes too, so keys sort by path, then index,
//! then position. Because keys start with absolute paths, every entry for the tasks
//! and paths under a directory is the prefix scan of [`path_prefix`].
//!
//! Records are CBOR, encoded with `minicbor` by the rules of "Step keys": definite
//! lengths, fields in a fixed order (struct fields are arrays, in index order), and
//! sets and maps sorted by key, so the same record always has the same bytes.
//!
//! Every value outside `meta/` is stored in an envelope: a CBOR array of two items,
//! the [`Stamp`] of when the value was written and the record, so the stamp of any
//! value can be read without knowing its type. The `meta/` records are stored bare.
//!
//! Step records hold the full step specification and the observations; their
//! contents are in [`step`](crate::step). Later phases extend the other record
//! contents, and a change of encoding raises [`SCHEMA_VERSION`](crate::SCHEMA_VERSION).

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

use minicbor::{Decode, Decoder, Encode, Encoder, bytes::ByteArray, decode, encode};

use crate::{
    explanation::{BuildId, Verdict},
    stamp::Stamp,
    step::{ContentHash, path_bytes, path_list},
};

/// The record families of the cache database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Family {
    /// Facts about the database itself: the schema version, the cache identity and
    /// the generation. Their values carry no stamp.
    Meta,
    /// Step records, by step key.
    Step,
    /// Step positions: the step key each task used last time at each position.
    Position,
    /// Task records: the task program hash and a summary of the last run.
    Task,
    /// Last writers: for each path, the step that wrote it most recently.
    Writer,
    /// Learned order: for each task, the tasks whose outputs it consumed.
    Order,
    /// Fetched sources: what the fetch store knows about each source, by its
    /// canonical URL.
    Source,
    /// Mirror destinations: the files and directories of each mirror that is not
    /// vendored, by its destination directory.
    Destination,
    /// The journal of a clone: for each key that the clone wrote or deleted, whether
    /// its last change was a write or a delete. Only a store opened with
    /// [`Store::open_clone`](crate::Store::open_clone) writes it.
    Journal,
    /// Delete markers: for each key that `kizz cache clean`, a path reset or a merged
    /// delete removed from the canonical database, the stamp of the removal.
    Deleted,
    /// Reset markers: for each directory that a path reset wiped, the stamp of the
    /// reset.
    Reset,
}

impl Family {
    /// Every family.
    pub const ALL: [Self; 11] = [
        Self::Meta,
        Self::Step,
        Self::Position,
        Self::Task,
        Self::Writer,
        Self::Order,
        Self::Source,
        Self::Destination,
        Self::Journal,
        Self::Deleted,
        Self::Reset,
    ];

    /// The prefix of every key of this family. No prefix is a prefix of another.
    #[must_use]
    pub const fn prefix(self) -> &'static [u8] {
        match self {
            Self::Meta => b"meta/",
            Self::Step => b"step/",
            Self::Position => b"position/",
            Self::Task => b"task/",
            Self::Writer => b"writer/",
            Self::Order => b"order/",
            Self::Source => b"source/",
            Self::Destination => b"destination/",
            Self::Journal => b"journal/",
            Self::Deleted => b"deleted/",
            Self::Reset => b"reset/",
        }
    }

    /// The name of the family in messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Meta => "database fact",
            Self::Step => "step record",
            Self::Position => "step position",
            Self::Task => "task record",
            Self::Writer => "last writer",
            Self::Order => "learned order",
            Self::Source => "source record",
            Self::Destination => "destination record",
            Self::Journal => "journal entry",
            Self::Deleted => "delete marker",
            Self::Reset => "reset marker",
        }
    }

    /// The family of the full database key `key`, by its prefix, or `None` for a key
    /// of no family.
    #[must_use]
    pub fn of_key(key: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|family| key.starts_with(family.prefix()))
    }

    /// Whether the values of this family are stored in an envelope with a stamp:
    /// every family but [`Family::Meta`].
    #[must_use]
    pub const fn is_stamped(self) -> bool {
        !matches!(self, Self::Meta)
    }
}

impl fmt::Display for Family {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The part of a database key after the family prefix.
pub trait RecordKey: Sized {
    /// Appends the key's bytes to `out`.
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    );

    /// The key from its bytes, or `None` when they are not a key of this type.
    fn decode_key(bytes: &[u8]) -> Option<Self>;
}

/// A typed record stored in the cache database.
pub trait Record: Encode<()> + for<'b> Decode<'b, ()> {
    /// The key of a record of this type.
    type Key: RecordKey;

    /// The family of this record type.
    const FAMILY: Family;

    /// The stamp that the record's envelope must carry, when the record holds it
    /// itself, as a step record does (the later of its last execution and its last
    /// hit); `None`, the default, takes the next stamp of the process's generator.
    fn own_stamp(&self) -> Option<crate::stamp::Stamp> {
        None
    }
}

/// The full database key of the record of type `R` at `key`.
#[must_use]
pub fn database_key<R: Record>(key: &R::Key) -> Vec<u8> {
    let mut out = R::FAMILY.prefix().to_vec();
    key.encode_key(&mut out);
    out
}

/// The key prefix that selects every entry for the paths and tasks under `dir`, for
/// the families keyed by absolute paths: step positions, task records, last writers,
/// learned order, and mirror destinations. The entry for `dir` itself is not under
/// it.
#[must_use]
pub fn path_prefix(dir: &Path) -> Vec<u8> {
    let mut out = dir.as_os_str().as_bytes().to_vec();
    if out.last() != Some(&b'/') {
        out.push(b'/');
    }
    out
}

/// The BLAKE3 hash that identifies a step, the key of its step record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StepKey(pub [u8; 32]);

impl RecordKey for StepKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(&self.0);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

impl<C> Encode<C> for StepKey {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(&self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for StepKey {
    fn decode(
        d: &mut Decoder<'b>,
        ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        ByteArray::<32>::decode(d, ctx).map(|bytes| Self(bytes.into()))
    }
}

/// The identity of a task: the absolute path of its `kizz.md` and its index among the
/// task blocks of that file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId {
    /// The absolute path of the task's `kizz.md`.
    pub file: PathBuf,
    /// The index of the task block in the file, counting from zero.
    pub index: u32,
}

impl TaskId {
    /// The key prefix of every step position of this task.
    #[must_use]
    pub fn key_prefix(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_key(&mut out);
        out
    }
}

impl RecordKey for TaskId {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(self.file.as_os_str().as_bytes());
        out.push(0);
        out.extend_from_slice(&self.index.to_be_bytes());
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        let (path, index) = bytes.split_last_chunk::<4>()?;
        let (separator, path) = path.split_last()?;
        if *separator != 0 || path.contains(&0) {
            return None;
        }
        Some(Self {
            file: PathBuf::from(OsStr::from_bytes(path)),
            index: u32::from_be_bytes(*index),
        })
    }
}

impl<C> Encode<C> for TaskId {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(2)?
            .bytes(self.file.as_os_str().as_bytes())?
            .u32(self.index)?
            .ok()
    }
}

impl<'b, C> Decode<'b, C> for TaskId {
    fn decode(
        d: &mut Decoder<'b>,
        _ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        if d.array()? != Some(2) {
            return Err(decode::Error::message("a task ID is an array of two items"));
        }
        let file = PathBuf::from(OsStr::from_bytes(d.bytes()?));
        let index = d.u32()?;
        Ok(Self { file, index })
    }
}

/// The key of a step position: a task and the position of a step in its run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PositionKey {
    /// The task.
    pub task: TaskId,
    /// The position of the step in the task's run, counting from zero.
    pub position: u32,
}

impl RecordKey for PositionKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        self.task.encode_key(out);
        out.extend_from_slice(&self.position.to_be_bytes());
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        let (task, position) = bytes.split_last_chunk::<4>()?;
        Some(Self {
            task: TaskId::decode_key(task)?,
            position: u32::from_be_bytes(*position),
        })
    }
}

/// The key of a last-writer entry or of a destination record: an absolute path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathKey(pub PathBuf);

impl RecordKey for PathKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(self.0.as_os_str().as_bytes());
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        Some(Self(PathBuf::from(OsStr::from_bytes(bytes))))
    }
}

/// The key of the schema version, one of the records of its family with the cache
/// identity and the generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaKey;

impl SchemaKey {
    /// The bytes of the key after the family prefix.
    const BYTES: &'static [u8] = b"schema-version";
}

impl RecordKey for SchemaKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(Self::BYTES);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        (bytes == Self::BYTES).then_some(Self)
    }
}

/// The version of the database's schema, written when the database is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct SchemaVersion {
    /// The version.
    #[n(0)]
    pub version: u32,
}

impl Record for SchemaVersion {
    type Key = SchemaKey;

    const FAMILY: Family = Family::Meta;
}

/// The key of the generation, a record of the `meta/` family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GenerationKey;

impl GenerationKey {
    /// The bytes of the key after the family prefix.
    const BYTES: &'static [u8] = b"generation";
}

impl RecordKey for GenerationKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(Self::BYTES);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        (bytes == Self::BYTES).then_some(Self)
    }
}

/// The generation of the database: a stamp written in the transaction that
/// creates it, so a database created after `kizz cache reset --all` has another
/// generation than the one before, and a clone has the generation of its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct Generation {
    /// The stamp.
    #[n(0)]
    pub stamp: Stamp,
}

impl Record for Generation {
    type Key = GenerationKey;

    const FAMILY: Family = Family::Meta;
}

/// The key of the time of the last compaction, a record of the `meta/` family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LastCompactedKey;

impl LastCompactedKey {
    /// The bytes of the key after the family prefix.
    const BYTES: &'static [u8] = b"last-compacted";
}

impl RecordKey for LastCompactedKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(Self::BYTES);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        (bytes == Self::BYTES).then_some(Self)
    }
}

/// When kizz last compacted the database, `meta/last-compacted`: written just
/// before each compaction, so the compaction takes its own write in. It belongs to
/// the canonical database and is never merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct LastCompacted {
    /// The time, in Unix milliseconds.
    #[n(0)]
    pub unix_millis: u64,
}

impl Record for LastCompacted {
    type Key = LastCompactedKey;

    const FAMILY: Family = Family::Meta;
}

/// The key of a journal entry: the full database key, family prefix included, of the
/// entry that a clone wrote or deleted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalKey(pub Vec<u8>);

impl RecordKey for JournalKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(&self.0);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.to_vec()))
    }
}

/// How a clone last changed a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub enum JournalChange {
    /// The clone wrote a value at the key; the merge reads the clone's current value.
    #[n(0)]
    Written,
    /// The clone deleted the key.
    #[n(1)]
    Deleted,
}

/// A journal entry of a clone: how the clone last changed one key. Its envelope's
/// stamp is the stamp of that change: the stamp of the value for a write, and a
/// stamp taken for the delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub struct JournalEntry {
    /// Whether the last change was a write or a delete.
    #[n(0)]
    pub change: JournalChange,
}

impl Record for JournalEntry {
    type Key = JournalKey;

    const FAMILY: Family = Family::Journal;
}

/// The key of a delete marker: the full database key, family prefix included, of the
/// entry that was removed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeletedKey(pub Vec<u8>);

impl RecordKey for DeletedKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(&self.0);
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.to_vec()))
    }
}

/// Encodes a marker, which holds nothing but its envelope's stamp, as an empty
/// array.
fn encode_empty<W: encode::Write>(e: &mut Encoder<W>) -> Result<(), encode::Error<W::Error>> {
    e.array(0)?.ok()
}

/// Decodes a marker, an empty array.
fn decode_empty(d: &mut Decoder<'_>) -> Result<(), decode::Error> {
    if d.array()? == Some(0) {
        Ok(())
    } else {
        Err(decode::Error::message("a marker is an empty array"))
    }
}

/// A delete marker: the key it is stored at was removed from the canonical database
/// by `kizz cache clean`, a path reset or a merged delete, at the stamp of its
/// envelope. A later write of the key removes it in the same transaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DeleteMarker;

impl<C> Encode<C> for DeleteMarker {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        encode_empty(e)
    }
}

impl<'b, C> Decode<'b, C> for DeleteMarker {
    fn decode(
        d: &mut Decoder<'b>,
        _ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        decode_empty(d).map(|()| Self)
    }
}

impl Record for DeleteMarker {
    type Key = DeletedKey;

    const FAMILY: Family = Family::Deleted;
}

/// A reset marker: a path reset wiped the tasks and paths under the directory it is
/// stored at, at the stamp of its envelope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ResetMarker;

impl<C> Encode<C> for ResetMarker {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        encode_empty(e)
    }
}

impl<'b, C> Decode<'b, C> for ResetMarker {
    fn decode(
        d: &mut Decoder<'b>,
        _ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        decode_empty(d).map(|()| Self)
    }
}

impl Record for ResetMarker {
    type Key = PathKey;

    const FAMILY: Family = Family::Reset;
}

/// The step key a task used last time at one step position, with what that build
/// decided about the step, so a changed key is explained by comparing the step
/// specifications and `kizz why` prints the reasons the most recent build stored.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct StepPosition {
    /// The step key.
    #[n(0)]
    pub step: StepKey,
    /// The build that last decided about the step at this position.
    #[n(1)]
    pub build: BuildId,
    /// What that build decided. Within one build, a step that ran keeps its reasons
    /// when a later pass finds it cached.
    #[n(2)]
    pub verdict: Verdict,
    /// The self-inflicted inputs that made the step run in its task's previous
    /// build, sorted, so a run in this build for the same reason gets the warning
    /// for consecutive builds.
    #[cbor(n(3), with = "path_list")]
    pub carried: Vec<PathBuf>,
}

impl Record for StepPosition {
    type Key = PositionKey;

    const FAMILY: Family = Family::Position;
}

/// A module that a task program loads: a local module by its absolute path, or a
/// remote module by its canonical URL, which holds no fragment and no credential.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub enum ModuleName {
    /// A local module.
    #[n(0)]
    Local {
        /// The absolute path of the module.
        #[cbor(n(0), with = "path_bytes")]
        path: PathBuf,
    },
    /// A remote module.
    #[n(1)]
    Remote {
        /// The canonical URL of the module.
        #[n(0)]
        url: String,
    },
}

impl ModuleName {
    /// The local module at `path`.
    #[must_use]
    pub fn local(path: impl Into<PathBuf>) -> Self {
        Self::Local { path: path.into() }
    }

    /// The remote module with the canonical URL `url`.
    #[must_use]
    pub fn remote(url: impl Into<String>) -> Self {
        Self::Remote { url: url.into() }
    }
}

/// The hash of one module a task program loads.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Encode, Decode)]
pub struct ModuleHash {
    /// The module: its absolute path, or its canonical URL.
    #[n(0)]
    pub module: ModuleName,
    /// The BLAKE3 hash of its source.
    #[n(1)]
    pub hash: ContentHash,
    /// For a remote module, the revision that the fetch store resolved it to, when
    /// upstream gives one: a commit ID or an `ETag`; `None` for a local module.
    #[n(2)]
    pub revision: Option<String>,
}

/// What is recorded about a task: its program hash, the hashes of the program's
/// parts, how output names the task, a summary of its last run, and the fetches of
/// that run.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct TaskRecord {
    /// The hash of the task program: its block and every module it loads.
    #[cbor(n(0), with = "minicbor::bytes")]
    pub program_hash: [u8; 32],
    /// Whether the last run of the task succeeded.
    #[n(1)]
    pub succeeded: bool,
    /// The build of the last run.
    #[n(2)]
    pub build: BuildId,
    /// The number of steps of the last run; its step positions are those below it.
    #[n(3)]
    pub steps: u32,
    /// The line of the block's opening fence, counting from 1.
    #[n(4)]
    pub line: u32,
    /// The nearest heading above the block, if there is one.
    #[n(5)]
    pub heading: Option<String>,
    /// The targets on the block, in the order written.
    #[n(6)]
    pub targets: Vec<String>,
    /// The BLAKE3 hash of the block's source.
    #[n(7)]
    pub block: ContentHash,
    /// The hash of every module the program loads, sorted by path.
    #[n(8)]
    pub modules: Vec<ModuleHash>,
    /// The fetches of the task's runs in the build of its last run, remote modules
    /// included, in the order its program made them ("Explaining decisions").
    #[n(9)]
    pub fetches: Vec<FetchExplanation>,
    /// The task's name, as written on its fence.
    #[n(10)]
    pub name: Option<String>,
}

/// What a fetch got: one file, a mirrored tree, or a remote module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub enum FetchKind {
    /// A `fetch()` of one file.
    #[n(0)]
    File,
    /// A `fetch()` that mirrors a tree.
    #[n(1)]
    Tree,
    /// A remote module of a `load` statement.
    #[n(2)]
    Module,
}

impl FetchKind {
    /// The kind as reports name it: `file`, `tree` or `module`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Tree => "tree",
            Self::Module => "module",
        }
    }
}

/// How kizz decided what a fetch got ("Explaining decisions").
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub enum FetchDecision {
    /// Upstream was checked, and the content changed, or the store held none.
    #[n(0)]
    Changed,
    /// Upstream was checked, and the content is the stored one.
    #[n(1)]
    Unchanged,
    /// The last successful check is fresh by `ttl`, so upstream was not checked.
    #[n(2)]
    Fresh {
        /// How old the last successful check is, in whole seconds.
        #[n(0)]
        age_seconds: u64,
    },
    /// Upstream was checked earlier in this build, and that result holds.
    #[n(3)]
    Reused,
    /// A module loaded by a relative path was read at the commit of the module that
    /// loads it, which the store held, so upstream was not asked.
    #[n(4)]
    AtCommit,
    /// The source is immutable and the store holds it, so it is never checked.
    #[n(5)]
    Immutable,
    /// The build is offline, so the stored copy, or an existing destination, is
    /// used without a check.
    #[n(6)]
    Offline,
    /// The check failed without an answer from upstream, and the failure policy
    /// used the stored copy.
    #[n(7)]
    ReusedAfterFailure {
        /// The error of the failed check, which holds no credential.
        #[n(0)]
        error: String,
    },
}

impl FetchDecision {
    /// The decision as reports name it: `changed`, `unchanged`, `fresh`, `reused`,
    /// `at_commit`, `immutable`, `offline` or `reused_after_failure`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Fresh { .. } => "fresh",
            Self::Reused => "reused",
            Self::AtCommit => "at_commit",
            Self::Immutable => "immutable",
            Self::Offline => "offline",
            Self::ReusedAfterFailure { .. } => "reused_after_failure",
        }
    }

    /// Whether the fetch asked upstream: `changed`, `unchanged` and
    /// `reused_after_failure` did; `fresh`, `reused`, `at_commit`, `immutable` and
    /// `offline` served what the store held without a call or a download.
    #[must_use]
    pub const fn asked_upstream(&self) -> bool {
        matches!(
            self,
            Self::Changed | Self::Unchanged | Self::ReusedAfterFailure { .. }
        )
    }
}

/// One fetch of a task's run, as explanations show it: the source's canonical URL,
/// which holds no credential, what was fetched, how kizz decided, the revisions, and
/// the files written, removed and adopted. No header and no password is ever part
/// of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Encode, Decode)]
pub struct FetchExplanation {
    /// The canonical URL of the source.
    #[n(0)]
    pub url: String,
    /// A file, a tree or a module.
    #[n(1)]
    pub kind: FetchKind,
    /// How kizz decided.
    #[n(2)]
    pub decision: FetchDecision,
    /// The revision that the store held before, if any.
    #[n(3)]
    pub old_revision: Option<String>,
    /// The revision used, if upstream gives one.
    #[n(4)]
    pub new_revision: Option<String>,
    /// Whether a stored or on-disk copy was used after a failed check, or
    /// unverified offline.
    #[n(5)]
    pub stale: bool,
    /// The number of files the fetch wrote: created or changed.
    #[n(6)]
    pub written: u64,
    /// The number of files the fetch removed.
    #[n(7)]
    pub removed: u64,
    /// The number of files the fetch adopted: found with upstream's content and
    /// taken into its record.
    #[n(8)]
    pub adopted: u64,
}

impl FetchExplanation {
    /// The number of files the fetch changed: those it wrote and those it
    /// removed.
    #[must_use]
    pub const fn changed_files(&self) -> u64 {
        self.written.saturating_add(self.removed)
    }
}

impl Record for TaskRecord {
    type Key = TaskId;

    const FAMILY: Family = Family::Task;
}

/// What in a task wrote a path: one of its steps, or its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub enum WrittenBy {
    /// A step of the task.
    #[n(0)]
    Step {
        /// The step key.
        #[n(0)]
        step: StepKey,
        /// The position of the step in its task's run, counting from zero.
        #[n(1)]
        position: u32,
    },
    /// The task program, through `fs.write` or `fs.write_json`.
    #[n(1)]
    Program,
}

/// The step or the task program that most recently wrote a path.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct LastWriter {
    /// The task of the step or the program.
    #[n(0)]
    pub task: TaskId,
    /// Whether a step of the task or its program wrote the path.
    #[n(1)]
    pub by: WrittenBy,
    /// The build in which the path was written.
    #[n(2)]
    pub build: BuildId,
    /// When the write happened, in nanoseconds since the Unix epoch: for a step,
    /// when kizz recorded the state the step left, after the write, which is the
    /// `recorded_at_nanos` of the step's record; for a program, when it wrote the
    /// file.
    #[n(3)]
    pub written_at_nanos: u64,
}

impl Record for LastWriter {
    type Key = PathKey;

    const FAMILY: Family = Family::Writer;
}

/// The tasks whose outputs a task consumed, in sorted order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Encode, Decode)]
pub struct LearnedOrder {
    /// The producers.
    #[n(0)]
    pub producers: BTreeSet<TaskId>,
    /// The producers learned separately for each target expression. An empty
    /// set records that the expression ran this task and found no producers.
    #[n(1)]
    pub targets: Option<BTreeMap<String, BTreeSet<TaskId>>>,
}

impl Record for LearnedOrder {
    type Key = TaskId;

    const FAMILY: Family = Family::Order;
}

/// Unit tests for the key layout and the record encoding.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use super::*;

    /// A task in `/work/<dir>/kizz.md`.
    fn task(
        dir: &str,
        index: u32,
    ) -> TaskId {
        TaskId {
            file: PathBuf::from(format!("/work/{dir}/kizz.md")),
            index,
        }
    }

    #[test]
    fn no_family_prefix_is_a_prefix_of_another() {
        for one in Family::ALL {
            for other in Family::ALL {
                if one != other {
                    assert!(
                        !other.prefix().starts_with(one.prefix()),
                        "{one} and {other}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_family_is_in_all_once() {
        // The match has no wildcard, so a new family fails to compile until it is
        // listed here, and the assertions then require it in `Family::ALL`.
        let listed = |family: Family| {
            match family {
                Family::Meta
                | Family::Step
                | Family::Position
                | Family::Task
                | Family::Writer
                | Family::Order
                | Family::Source
                | Family::Destination
                | Family::Journal
                | Family::Deleted
                | Family::Reset => family,
            }
        };
        let every = [
            Family::Meta,
            Family::Step,
            Family::Position,
            Family::Task,
            Family::Writer,
            Family::Order,
            Family::Source,
            Family::Destination,
            Family::Journal,
            Family::Deleted,
            Family::Reset,
        ];
        for family in every {
            let count = Family::ALL
                .iter()
                .filter(|one| **one == listed(family))
                .count();
            assert_eq!(count, 1, "{family}");
        }
        assert_eq!(Family::ALL.len(), every.len());
    }

    #[test]
    fn every_family_but_meta_is_stamped_and_keys_name_their_family() {
        for family in Family::ALL {
            assert_eq!(family.is_stamped(), family != Family::Meta, "{family}");
            let mut key = family.prefix().to_vec();
            key.extend_from_slice(b"x");
            assert_eq!(Family::of_key(&key), Some(family));
        }
        assert_eq!(Family::of_key(b"nothing/x"), None);
        assert_eq!(
            database_key::<Generation>(&GenerationKey),
            b"meta/generation"
        );
        assert_eq!(
            GenerationKey::decode_key(b"generation"),
            Some(GenerationKey)
        );
        assert_eq!(GenerationKey::decode_key(b"identity"), None);
        assert_eq!(
            database_key::<LastCompacted>(&LastCompactedKey),
            b"meta/last-compacted"
        );
        assert_eq!(
            LastCompactedKey::decode_key(b"last-compacted"),
            Some(LastCompactedKey)
        );
    }

    #[test]
    fn the_journal_key_is_the_full_database_key() {
        let written = database_key::<SchemaVersion>(&SchemaKey);
        let key = JournalKey(written.clone());
        let mut journal = b"journal/".to_vec();
        journal.extend_from_slice(&written);
        assert_eq!(database_key::<JournalEntry>(&key), journal);
        assert_eq!(JournalKey::decode_key(&written), Some(key));
    }

    #[test]
    fn marker_keys_and_records() {
        let removed = database_key::<TaskRecord>(&task("a", 0));
        let mut deleted = b"deleted/".to_vec();
        deleted.extend_from_slice(&removed);
        assert_eq!(
            database_key::<DeleteMarker>(&DeletedKey(removed.clone())),
            deleted
        );
        assert_eq!(
            DeletedKey::decode_key(&removed),
            Some(DeletedKey(removed.clone()))
        );
        assert_eq!(Family::of_key(&deleted), Some(Family::Deleted));
        assert_eq!(
            database_key::<ResetMarker>(&PathKey(PathBuf::from("/a/b"))),
            b"reset//a/b"
        );
        assert_eq!(encode_stably(&DeleteMarker), [0x80]);
        assert_eq!(encode_stably(&ResetMarker), [0x80]);
        assert!(minicbor::decode::<ResetMarker>(&[0x81, 0x01]).is_err());
    }

    #[test]
    fn keys_round_trip() {
        let step = StepKey([7; 32]);
        let mut bytes = Vec::new();
        step.encode_key(&mut bytes);
        assert_eq!(StepKey::decode_key(&bytes), Some(step));
        assert_eq!(StepKey::decode_key(&bytes[1..]), None);

        let id = task("a b", 3);
        assert_eq!(TaskId::decode_key(&id.key_prefix()), Some(id.clone()));
        assert_eq!(TaskId::decode_key(b"/x"), None);

        let position = PositionKey {
            task: id,
            position: 9,
        };
        let mut bytes = Vec::new();
        position.encode_key(&mut bytes);
        assert_eq!(PositionKey::decode_key(&bytes), Some(position));

        let path = PathKey(PathBuf::from("/work/out.bin"));
        let mut bytes = Vec::new();
        path.encode_key(&mut bytes);
        assert_eq!(PathKey::decode_key(&bytes), Some(path));

        let mut bytes = Vec::new();
        SchemaKey.encode_key(&mut bytes);
        assert_eq!(SchemaKey::decode_key(&bytes), Some(SchemaKey));
        assert_eq!(SchemaKey::decode_key(b"other"), None);
    }

    #[test]
    fn database_keys_start_with_the_family_prefix() {
        assert_eq!(
            database_key::<SchemaVersion>(&SchemaKey),
            b"meta/schema-version"
        );
        let key = database_key::<TaskRecord>(&task("a", 1));
        assert_eq!(key, b"task//work/a/kizz.md\0\0\0\0\x01");
    }

    #[test]
    fn task_keys_sort_by_path_then_index_then_position() {
        let key = |dir: &str, index: u32, position: u32| {
            database_key::<StepPosition>(&PositionKey {
                task: task(dir, index),
                position,
            })
        };
        let mut keys = vec![
            key("b", 0, 0),
            key("a", 1, 0),
            key("a", 0, 256),
            key("a", 0, 1),
            key("a", 256, 0),
        ];
        keys.sort();
        assert_eq!(keys, vec![
            key("a", 0, 1),
            key("a", 0, 256),
            key("a", 1, 0),
            key("a", 256, 0),
            key("b", 0, 0),
        ]);
    }

    #[test]
    fn path_prefix_selects_only_paths_under_the_directory() {
        let prefix = path_prefix(Path::new("/work/a"));
        assert_eq!(prefix, b"/work/a/");
        assert_eq!(path_prefix(Path::new("/work/a/")), b"/work/a/");
        assert_eq!(path_prefix(Path::new("/")), b"/");
        assert!(task("a", 0).key_prefix().starts_with(&prefix));
        assert!(!task("ab", 0).key_prefix().starts_with(&prefix));
    }

    /// Encodes `record` twice, checks that both encodings are equal and decode back to
    /// it, and returns them.
    fn encode_stably<R: Record + PartialEq + fmt::Debug>(record: &R) -> Vec<u8> {
        let first = minicbor::to_vec(record).unwrap();
        let second = minicbor::to_vec(record).unwrap();
        assert_eq!(first, second);
        assert_eq!(&minicbor::decode::<R>(&first).unwrap(), record);
        first
    }

    #[test]
    fn records_encode_deterministically_and_round_trip() {
        let version = encode_stably(&SchemaVersion { version: 1 });
        // A definite-length array of one item, then the unsigned integer 1.
        assert_eq!(version, [0x81, 0x01]);

        let position = encode_stably(&StepPosition {
            step: StepKey([1; 32]),
            build: BuildId::from_millis(5),
            verdict: Verdict::Cached,
            carried: vec![PathBuf::from("/work/a/out")],
        });
        // A definite-length array of four items, then the 32 bytes of the key.
        assert_eq!(position.get(..3), Some(&[0x84, 0x58, 0x20][..]));

        encode_stably(&TaskRecord {
            program_hash: [2; 32],
            succeeded: true,
            build: BuildId::from_millis(5),
            steps: 2,
            line: 3,
            heading: Some("Build".to_owned()),
            targets: vec!["ci".to_owned()],
            block: ContentHash([4; 32]),
            modules: vec![
                ModuleHash {
                    module: ModuleName::local("/work/lib.star"),
                    hash: ContentHash([5; 32]),
                    revision: None,
                },
                ModuleHash {
                    module: ModuleName::remote("github://o/r//lib.star?ref=v1"),
                    hash: ContentHash([6; 32]),
                    revision: Some("0123abcd".to_owned()),
                },
            ],
            fetches: vec![
                FetchExplanation {
                    url: "https://h/a.txt".to_owned(),
                    kind: FetchKind::File,
                    decision: FetchDecision::Fresh { age_seconds: 7 },
                    old_revision: Some("\"v1\"".to_owned()),
                    new_revision: Some("\"v1\"".to_owned()),
                    stale: false,
                    written: 1,
                    removed: 0,
                    adopted: 0,
                },
                FetchExplanation {
                    url: "s3://b/docs/".to_owned(),
                    kind: FetchKind::Tree,
                    decision: FetchDecision::ReusedAfterFailure {
                        error: "timed out".to_owned(),
                    },
                    old_revision: None,
                    new_revision: None,
                    stale: true,
                    written: 0,
                    removed: 2,
                    adopted: 3,
                },
            ],
            name: Some("build".to_owned()),
        });
        let step_writer = encode_stably(&LastWriter {
            task: task("a", 0),
            by: WrittenBy::Step {
                step: StepKey([3; 32]),
                position: 1,
            },
            build: BuildId::from_millis(5),
            written_at_nanos: 6,
        });
        let program_writer = encode_stably(&LastWriter {
            task: task("a", 0),
            by: WrittenBy::Program,
            build: BuildId::from_millis(5),
            written_at_nanos: 6,
        });
        // A definite-length array of four items, then the task; the two records
        // differ only in who wrote the path.
        assert_eq!(step_writer.first(), Some(&0x84));
        assert_eq!(program_writer.first(), Some(&0x84));
        assert_ne!(step_writer, program_writer);
        assert_ne!(
            minicbor::decode::<LastWriter>(&step_writer).unwrap().by,
            WrittenBy::Program
        );
        assert_eq!(
            minicbor::decode::<LastWriter>(&program_writer).unwrap().by,
            WrittenBy::Program
        );
    }

    #[test]
    fn sets_encode_sorted_whatever_the_insertion_order() {
        let forward = LearnedOrder {
            producers: [task("a", 0), task("b", 0), task("c", 1)].into(),
            ..LearnedOrder::default()
        };
        let backward = LearnedOrder {
            producers: [task("c", 1), task("b", 0), task("a", 0)].into(),
            ..LearnedOrder::default()
        };
        assert_eq!(encode_stably(&forward), encode_stably(&backward));
    }
}
