// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The cache database: `SurrealKV`, embedded, in the `db` directory of the cache, or
//! in another database directory given to [`Store::open_at`].
//!
//! A [`Store`] is shared by the threads of one process. Every read and write goes
//! through a [`Txn`], which sees a consistent snapshot; a write transaction changes
//! nothing until [`Txn::commit`], and then changes every record it wrote or none.
//!
//! `SurrealKV` commits and closes asynchronously on a Tokio runtime, so the store owns a
//! small runtime and waits for each commit and for the close. After each commit the
//! store hands the write-ahead log to the operating system, so a committed record
//! survives a crash of the process.
//!
//! The store starts no thread of its own ("Kizz never panics"), so it cannot fail
//! when the system cannot start one. Its runtime is a current-thread runtime, which
//! runs `SurrealKV`'s tasks on the threads that call the store, while they wait for a
//! commit or the close. Kizz builds `SurrealKV` from a patched copy in
//! `vendor/surrealkv`, and the store opens it with the copy's direct clock,
//! [`ClockMode::Direct`], which reads the system clock on every reading instead of
//! keeping a thread that brings it up to date. Its stall thresholds, [`STALL_THRESHOLD`],
//! are so high that `SurrealKV` never paces or stalls a write, which a cache of small
//! records does not need. When it replays several log segments after a crash,
//! the copy starts a thread when it can and otherwise replays them on the thread
//! that opens the store.
//!
//! The store waits for `SurrealKV` with `Runtime::block_on` only after it checks,
//! with `Handle::try_current`, that the calling thread is in no runtime, because
//! `block_on` panics when it is called within an asynchronous execution context
//! ("Kizz never panics"); a call from inside a runtime is
//! [`StoreError::InsideRuntime`] instead. Its runtime never panics when it is
//! dropped either: inside an asynchronous context, where dropping a Tokio runtime
//! panics, it shuts down in the background instead.
//!
//! When the store creates the database it writes [`SCHEMA_VERSION`] and the current
//! [`CacheIdentity`] into it. It refuses to open a database with another version,
//! and then one whose identity differs from the current one or that has none,
//! because the cache is not portable between machines and users. It never wipes a
//! cache by itself:
//! `kizz cache reset --all` does, after asking, through [`Store::inventory`], which
//! counts the entries of a cache of any schema version and reads its identity, and
//! [`Store::wipe`].
//!
//! A store opened with [`Store::open_clone`] on the database of a cache clone
//! journals: every commit also writes, in the same transaction, one entry of the
//! `journal/` family for every key that the transaction put or deleted, with the
//! stamp of that change, so a clone whose run crashed still knows what it changed.
//! A store opened on the canonical database writes no journal entry.
//! [`Store::open_existing_clone`] opens a clone's database for its merge and never
//! creates one: a clone without a database directory, or whose database holds no
//! schema version, is refused.
//!
//! Every value outside `meta/` is stored in an envelope, a CBOR array of its
//! [`Stamp`] and its record: [`Txn::put`] takes the stamp from the process's
//! generator, [`Txn::put_stamped`] takes the caller's, [`Txn::get_stamped`] returns
//! it with the record, and [`Txn::get_raw`] returns the stamp and the record's bytes
//! of any key without decoding the record. The `meta/` records, the schema version,
//! the identity and the generation, are stored bare; the generation, a stamp
//! written in the transaction that creates the database, tells a database from the
//! one that `kizz cache reset --all` replaced.
//!
//! The canonical database also keeps markers, which a clone's merge reads as stamps
//! of the canonical side: [`Txn::delete_marked`] deletes a key and leaves a delete
//! marker, `deleted/<database key>`, with the stamp of the removal, and a path reset
//! writes a reset marker, `reset/<absolute directory>`. A write of a key on the
//! canonical database removes its delete marker in the same transaction.
//! [`Store::marker_for`] gives the newest marker that applies to a key, and
//! [`Store::prune_markers`] removes them all.
//!
//! [`Store::compact`] writes `meta/last-compacted` and compacts the whole database
//! down to the last level, and [`Store::compact_if_due`] does so only when
//! [`compaction_due`] says so; [`Store::table_counts`] gives the table counts and
//! the size on disk that they report, read from the database's manifest.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::Instant,
};

use minicbor::{Decoder, Encoder};
use surrealkv::{
    ClockMode, CompactRangeOptions, Durability, LSMIterator as _, Mode, Options, ReadOptions,
    Transaction, Tree, TreeBuilder, inspect::inspect_db_with_options,
};

use crate::{
    clone::CLONES_DIR,
    compaction::{CompactionCheck, CompactionReport, TableCounts, compaction_due},
    content::{ContentError, FETCH_DIR},
    identity::{CacheIdentity, IdentityDifference, IdentityKey, identity_differences_text},
    outputs::OUTPUTS_DIR,
    records::{
        DeleteMarker, DeletedKey, Family, Generation, GenerationKey, JournalChange, JournalEntry,
        JournalKey, LastCompacted, LastCompactedKey, PathKey, PositionKey, Record, RecordKey,
        ResetMarker, SchemaKey, SchemaVersion, TaskId, database_key, path_prefix,
    },
    stamp::{Stamp, StampError},
    step::StepRecord,
};

/// The name of the database directory in the cache directory.
pub const DATABASE_DIR: &str = "db";

/// The name a wiped database directory has while [`Store::wipe`] removes it.
const WIPED_DIR: &str = "db.wiped";

/// The name the fetch store's directory has while [`Store::wipe`] removes it.
const WIPED_FETCH_DIR: &str = "fetch.wiped";

/// The name the output CAS directory has while [`Store::wipe`] removes it.
const WIPED_OUTPUTS_DIR: &str = "outputs.wiped";

/// The name the clones' directory has while [`Store::wipe`] removes it.
const WIPED_CLONES_DIR: &str = "clones.wiped";

/// The number of immutable memory tables, and of level-0 files, at which `SurrealKV`
/// would stall writes, as the store sets it: the largest number there is.
///
/// `SurrealKV` paces writes once a count passes 2 below its memory-table threshold
/// or 4 below its level-0 threshold, and stalls them at the threshold, so with this
/// value it would take more than `usize::MAX - 4` memory tables or files in one
/// database, which no process can hold: write pacing, which waited on a thread in
/// published `SurrealKV`, never runs, and no write stalls.
pub const STALL_THRESHOLD: usize = usize::MAX;

/// The options the store opens the database in `path` with: the direct clock, which
/// starts no thread, and stall thresholds that keep write pacing from running.
fn tree_options(path: PathBuf) -> Options {
    Options::new_with_clock(ClockMode::Direct)
        .with_path(path)
        .with_memtable_stall_threshold(STALL_THRESHOLD)
        .with_l0_stall_threshold(STALL_THRESHOLD)
}

/// The version of the record encoding that this build of kizz reads and writes.
///
/// Version 2 replaced the first step record with the full one: the step
/// specification, the observations with their path states, and why the step ran.
/// Version 3 added the cache check's reasons, with the differences it found, when
/// each record's observations were written, and the failure message of a missing
/// or non-executable program. Version 4 added the reason a run's result was not
/// cached, which marks a record that is never a cache hit, and the exit of a
/// command that could not start. Version 5 added explanations: the verdict of the
/// most recent build in step positions, the parts of the task program and how
/// output names the task in task records, and the position, build, and time of
/// each last writer. Version 6 added the reason for the result of a command that
/// exited with a code of its own after the build was interrupted, which, like a
/// command that a signal stopped then, is never a cache hit. Version 7 added the
/// owners of step records: the tasks that produced or used each record, which path
/// resets and `kizz cache clean` use. Version 8 added task programs as last
/// writers: each last writer names its task and either the step that wrote the path,
/// with its position, or the task program, and explanations name a task program
/// that last wrote a changed input. Version 9 added the owner, as user and group
/// numbers, to every regular-file state, the mode and owner to every directory
/// state, and the permission and owner changes that a cache check finds. Version 10
/// added the `timestamps` option to the step specification, the modification and
/// change times to every directory state, and the timestamp change that a cache
/// check finds. Version 11 keeps directory listings in the order the file system
/// returned their entries, with a hash of that order and a hash of the same entries
/// sorted, and adds the names of the entries that changed and the order change to
/// what a cache check finds. Version 12 adds the reason for a run in which files
/// changed after the command first read them or ran them, which lists each such
/// file and whether the command wrote it, and, like the other reasons a run's
/// result is not cached, marks a record that is never a cache hit. Version 13 adds
/// the xattr access bit, the extended attributes recorded with a path whose
/// attributes the command read or listed, each name with a hash of its value, for
/// the path and, for a symbolic link, for what it points to, and the change that
/// lists the attributes that appeared, disappeared, or changed. Version 14 adds the
/// numbers of the system calls that a command made and that the tracer does not
/// know to every step record, whether or not its result was cached, and the reason
/// for a run that made such calls, which, like the other reasons a run's result is
/// not cached, marks a record that is never a cache hit. Version 15 adds the
/// connections that a command made to IPv4 and IPv6 addresses and to Unix sockets,
/// by path or abstract name, to every step record, whether or not its result was
/// cached; they never keep a result out of the cache. Version 16 adds the cache
/// identity, in the `meta/` family: the host name, the effective user and group, the
/// supplementary groups, the umask, the machine architecture, and the CPU model of
/// the process that created the database, which every later open compares with the
/// current values. Version 17 adds the machine state that a command started with to
/// every step record, the `machine` names to the step specification, the machine
/// state values that a cache check finds changed, and the reasons that name a change
/// of the `machine` names or of the machine state. Version 18 adds the reason of a
/// command that runs because its task is marked `cache=never`, to step records and
/// to the explanations of step positions. Version 19 adds the reason of a command
/// that runs because `kizz run --no-cache` was given, to step records and to the
/// explanations of step positions. Version 20 records explicit untraced execution
/// and its explanation, with a distinct key and no reuse across builds. Version 21 adds
/// the fetch store: source records, by canonical URL, with the validator, the revision,
/// the time of the last successful check, and the hashes of a file or the entries of
/// a tree, and destination records, by the destination directory of a mirror, with
/// its source, the files it wrote with their hashes, and the directories it created.
/// Version 22 adds the kind of each entry of a tree source: file, symbolic link or
/// submodule. Version 23 makes the size of an entry of a tree source optional: it
/// is absent until the upstream listing gives it or the entry's content is stored.
/// Version 24 names each module of a task record, and of the explanation of a
/// changed task program, as a local absolute path or a remote canonical URL, and
/// adds the revision of a remote module to both. Version 25 adds the fetches of a
/// task's last build to its task record, remote modules included: each with its
/// canonical URL, its kind, how kizz decided, its old and new revision, whether a
/// stale copy was used, and the counts of files written, removed and adopted.
/// Version 26 adds the access kinds of each changed path to the differences of a
/// cache check and to the changed inputs of an explanation, the recorded and the
/// current metadata to a metadata change, the old and new types to a type change,
/// whether the content of a file the command wrote after reading it changed, and
/// the files a run rewrote to its step record. Version 27 adds whether a command is
/// interactive to the step specification, and the reason of an interactive command,
/// which runs every time it is reached, to step records and to the explanations of
/// step positions. Version 30 stores every value outside `meta/` in an envelope
/// with the stamp, a `UUIDv7`, of when it was written, adds the generation,
/// `meta/generation`, to the `meta/` family, and makes the build identity of step
/// positions, task records and last writers a stamp taken when the build started.
/// Version 31 adds the step metadata to every step record: when the last execution
/// started, in Unix milliseconds, in place of the time the command ran, and the
/// stamps of when it finished and of the last cache hit, the counts of executions
/// and of hits, and the cumulative run time; the envelope's stamp of a step record
/// is the later of its last execution and its last hit.
pub const SCHEMA_VERSION: u32 = 31;

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The database directory could not be created.
    #[error("cannot create the cache database directory `{}`", path.display())]
    CreateDir {
        /// The database directory.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// The runtime that drives the database could not start.
    #[error("cannot start the cache database runtime")]
    Runtime(#[source] io::Error),
    /// The database reported an error.
    #[error("the cache database failed")]
    Database(#[from] surrealkv::Error),
    /// Another transaction committed a change to a record this one wrote, so this
    /// one changed nothing.
    #[error("a concurrent transaction changed the same cache records; nothing was written")]
    Conflict,
    /// The store was called from inside an asynchronous execution context, where
    /// waiting for the database would panic, so it did not wait.
    #[error("the cache database cannot be waited for from inside an asynchronous task")]
    InsideRuntime,
    /// A record could not be encoded.
    #[error("cannot encode a {family}: {message}")]
    Encode {
        /// The family of the record.
        family: Family,
        /// What went wrong.
        message: String,
    },
    /// A stored record could not be decoded.
    #[error("cannot decode a stored {family}")]
    Decode {
        /// The family of the record.
        family: Family,
        /// The cause.
        #[source]
        source: minicbor::decode::Error,
    },
    /// A stored key is not a key of its family.
    #[error("the cache database holds a malformed {family} key")]
    MalformedKey {
        /// The family of the key.
        family: Family,
    },
    /// The database was written with another schema version.
    #[error(
        "the cache database at `{}` has schema version {found}, but this kizz uses schema \
         version {expected}; run `kizz cache reset --all` to wipe the cache",
        path.display()
    )]
    SchemaMismatch {
        /// The database directory.
        path: PathBuf,
        /// The version stored in the database.
        found: u32,
        /// The version this build uses, [`SCHEMA_VERSION`].
        expected: u32,
    },
    /// The database was stamped with another cache identity: another machine or user
    /// created it.
    #[error(
        "the cache database at `{}` belongs to another machine or user, so kizz refuses to \
         use it: {}; the cache is not portable between machines and users; run `kizz cache \
         reset --all` to wipe the cache, or set `KIZZ_CACHE_DIR` to use another cache",
        path.display(),
        identity_differences_text(differences)
    )]
    IdentityMismatch {
        /// The database directory.
        path: PathBuf,
        /// Each value that differs, stored and current, in the order of the fields of
        /// [`CacheIdentity`].
        differences: Vec<IdentityDifference>,
    },
    /// The database has this schema version but no cache identity, so kizz cannot
    /// tell which machine and user it belongs to.
    #[error(
        "the cache database at `{}` has no cache identity, so kizz cannot tell which machine \
         and user it belongs to and refuses to use it; the cache is not portable between \
         machines and users; run `kizz cache reset --all` to wipe the cache, or set \
         `KIZZ_CACHE_DIR` to use another cache",
        path.display()
    )]
    IdentityMissing {
        /// The database directory.
        path: PathBuf,
    },
    /// The database has no schema version, and it was opened with
    /// [`Store::open_existing_clone`], which never creates a database.
    #[error("the cache clone's database at `{}` has no schema version", path.display())]
    SchemaMissing {
        /// The database directory.
        path: PathBuf,
    },
    /// The database directory does not exist, and it was opened with
    /// [`Store::open_existing_clone`], which never creates one.
    #[error("the cache clone has no database directory at `{}`", path.display())]
    DatabaseMissing {
        /// The database directory that is missing.
        path: PathBuf,
    },
    /// The size of the database directory could not be read.
    #[error("cannot read the size of `{}` in the cache database", path.display())]
    Size {
        /// The file or directory that could not be read.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// The database directory, or the fetch store's directory, could not be removed.
    #[error("cannot remove `{}` from the cache", path.display())]
    Wipe {
        /// The directory that could not be removed.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// The fetch store's content files could not be used.
    #[error(transparent)]
    Content(#[from] ContentError),
    /// No stamp could be taken for a value.
    #[error("cannot stamp a cache record")]
    Stamp(#[from] StampError),
    /// A stamp was asked of a key whose value carries none: a `meta/` key, or a key
    /// of no family.
    #[error(
        "the cache database key `{}` holds no stamped value",
        String::from_utf8_lossy(key)
    )]
    NotStamped {
        /// The full database key.
        key: Vec<u8>,
    },
}

/// The stored value of a key outside `meta/`, as it is before its record is
/// decoded: its stamp and the bytes of its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawValue {
    /// When the value was written.
    pub stamp: Stamp,
    /// The CBOR bytes of the record, without the envelope.
    pub record: Vec<u8>,
}

/// The reset markers of a database, each directory with its stamp, as
/// [`Txn::reset_markers`] read them once, for [`Txn::marker_with`].
#[derive(Debug, Clone, Default)]
pub(crate) struct ResetMarkers(Vec<(PathBuf, Stamp)>);

/// How many entries of each family a set of cache entries holds, and how many tasks
/// they belong to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryCounts {
    /// The distinct tasks of the task records, step positions, and learned order,
    /// and the tasks taken out of the owners of step records.
    pub tasks: usize,
    /// Step records.
    pub steps: usize,
    /// Step records that are kept but lose owners, apart from the step records
    /// counted in [`EntryCounts::steps`].
    pub shared_steps: usize,
    /// Step positions.
    pub positions: usize,
    /// Task records.
    pub task_records: usize,
    /// Learned-order entries.
    pub orders: usize,
    /// Last-writer entries.
    pub writers: usize,
    /// Source records of the fetch store.
    pub sources: usize,
    /// Destination records of the fetch store.
    pub destinations: usize,
}

impl EntryCounts {
    /// Whether there is no entry at all and no step record loses an owner.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.steps == 0
            && self.shared_steps == 0
            && self.positions == 0
            && self.task_records == 0
            && self.orders == 0
            && self.writers == 0
            && self.sources == 0
            && self.destinations == 0
    }
}

/// What a whole cache holds, as [`Store::inventory`] counts it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    /// The entries of every family but the database facts: the schema version and the
    /// cache identity.
    pub entries: EntryCounts,
    /// The schema version stored in the database, or `None` when there is no
    /// database or it holds no readable version.
    pub schema_version: Option<u32>,
    /// The cache identity stored in the database, or `None` when there is no
    /// database or it holds no readable identity.
    pub identity: Option<CacheIdentity>,
    /// Whether the cache holds the fetch store's directory, `<cache>/fetch`, with its
    /// content files, which a wipe removes with the database.
    pub fetch_dir: bool,
}

/// The cache database, shared by the threads of one process.
pub struct Store {
    /// The `SurrealKV` tree. Declared before the runtime so that it is dropped first.
    tree: Tree,
    /// The runtime that drives the tree's commits and background work.
    runtime: StoreRuntime,
    /// The database directory: `db` in the cache directory, or another directory
    /// given to [`Store::open_at`].
    path: PathBuf,
    /// The cache directory, which holds `fetch/` and `outputs/`, and the canonical
    /// database directory, `db`.
    cache_dir: PathBuf,
    /// Whether every commit journals the keys it changed: true only for a store
    /// opened with [`Store::open_clone`].
    journaling: bool,
    /// Whether the tree has been closed.
    closed: bool,
}

impl std::fmt::Debug for Store {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Opens the database in the `db` directory of `cache_dir`, creating it, with the
    /// current schema version and the current [`CacheIdentity`], if it does not exist.
    ///
    /// An existing database's schema version is checked first, then its identity.
    ///
    /// # Errors
    ///
    /// [`StoreError::SchemaMismatch`] when the database has another schema version,
    /// [`StoreError::IdentityMismatch`] when it has another identity,
    /// [`StoreError::IdentityMissing`] when it has this schema version but no
    /// identity, and another [`StoreError`] when the database cannot be created or
    /// opened.
    pub fn open(cache_dir: &Path) -> Result<Self, StoreError> {
        Self::open_at(cache_dir, &cache_dir.join(DATABASE_DIR))
    }

    /// Opens the database in `database_dir`, creating it, with the current schema
    /// version and the current [`CacheIdentity`], if it does not exist, and keeps
    /// `cache_dir` as the root of the fetch store's directory, `fetch`, and of the
    /// output files, `outputs`. [`Store::open`] is `open_at` with the `db` directory
    /// of `cache_dir`; with another database directory, `open_at` does not create
    /// `db` in `cache_dir`.
    ///
    /// The schema version and the identity are checked in `database_dir`, as
    /// [`Store::open`] checks them.
    ///
    /// # Errors
    ///
    /// As for [`Store::open`].
    pub fn open_at(
        cache_dir: &Path,
        database_dir: &Path,
    ) -> Result<Self, StoreError> {
        let store = Self::open_tree(cache_dir, database_dir)?;
        store.check_stamp(&CacheIdentity::current(), true)?;
        Ok(store)
    }

    /// Opens the database of a cache clone in `database_dir`, as [`Store::open_at`]
    /// does, and journals every later commit: each commit also writes, in the same
    /// transaction, a `journal/<database key>` entry for every key it put or deleted,
    /// with whether its last change was a write or a delete. The schema version and
    /// the identity are checked before journaling starts, so a newly created
    /// database journals neither.
    ///
    /// # Errors
    ///
    /// As for [`Store::open`].
    pub fn open_clone(
        cache_dir: &Path,
        database_dir: &Path,
    ) -> Result<Self, StoreError> {
        let mut store = Self::open_at(cache_dir, database_dir)?;
        store.journaling = true;
        Ok(store)
    }

    /// Opens the database of an existing cache clone in `database_dir`, as
    /// [`Store::open_clone`] does, but never creates a database: the merge of a clone
    /// opens it with this. The schema version and the identity are checked as
    /// [`Store::open`] checks them, and nothing is written.
    ///
    /// # Errors
    ///
    /// [`StoreError::DatabaseMissing`] when `database_dir` is not a directory,
    /// [`StoreError::SchemaMissing`] when the database holds no schema version, and
    /// otherwise as for [`Store::open`].
    pub fn open_existing_clone(
        cache_dir: &Path,
        database_dir: &Path,
    ) -> Result<Self, StoreError> {
        if !database_dir.is_dir() {
            return Err(StoreError::DatabaseMissing {
                path: database_dir.to_path_buf(),
            });
        }
        let mut store = Self::open_tree(cache_dir, database_dir)?;
        store.check_stamp(&CacheIdentity::current(), false)?;
        store.journaling = true;
        Ok(store)
    }

    /// Whether this store journals its commits, because it was opened with
    /// [`Store::open_clone`].
    #[must_use]
    pub const fn is_clone(&self) -> bool {
        self.journaling
    }

    /// Every journal entry, by the full database key of the entry it names, with the
    /// stamp of the change, in key order. A store that never journaled has none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// an entry cannot be decoded.
    pub fn journal(&self) -> Result<Vec<(Vec<u8>, Stamp, JournalEntry)>, StoreError> {
        Ok(self
            .read()?
            .scan_stamped::<JournalEntry>(&[])?
            .into_iter()
            .map(|(JournalKey(key), stamp, entry)| (key, stamp, entry))
            .collect())
    }

    /// The generation of the database, `meta/generation`: the stamp written in the
    /// transaction that created it. Every database of this schema version has one;
    /// `None` only for a database that lacks it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// the generation cannot be decoded.
    pub fn generation(&self) -> Result<Option<Stamp>, StoreError> {
        Ok(self
            .read()?
            .get::<Generation>(&GenerationKey)?
            .map(|generation| generation.stamp))
    }

    /// The newest stamp of the markers that apply to the full database key `key` on
    /// this store, in a read transaction; see [`Txn::marker_for`].
    ///
    /// # Errors
    ///
    /// As for [`Txn::marker_for`].
    pub fn marker_for(
        &self,
        key: &[u8],
        record: Option<&[u8]>,
    ) -> Result<Option<Stamp>, StoreError> {
        self.read()?.marker_for(key, record)
    }

    /// Removes every delete marker and every reset marker, in one transaction, and
    /// returns how many it removed. Its caller decides when no older value can
    /// arrive any more: when no clone exists.
    ///
    /// # Errors
    ///
    /// [`StoreError::Conflict`] and [`StoreError::Database`] as for [`Txn::commit`];
    /// then nothing is removed.
    pub fn prune_markers(&self) -> Result<usize, StoreError> {
        let mut txn = self.write()?;
        let mut removed = 0_usize;
        for family in [Family::Deleted, Family::Reset] {
            for rest in txn.raw_keys(family)? {
                let mut key = family.prefix().to_vec();
                key.extend_from_slice(&rest);
                txn.inner.delete(&key)?;
                removed = removed.saturating_add(1);
            }
        }
        txn.commit()?;
        Ok(removed)
    }

    /// The table counts of the database, from its manifest, and the size on disk of
    /// every file in its directory.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the manifest cannot be read, and
    /// [`StoreError::Size`] when a file's size cannot be.
    pub fn table_counts(&self) -> Result<TableCounts, StoreError> {
        let info = inspect_db_with_options(&self.path, &tree_options(self.path.clone()))?;
        let level0 = info
            .levels
            .iter()
            .find(|level| level.level == 0)
            .map_or(0, |level| level.table_count);
        Ok(TableCounts {
            level0,
            total: info.total_tables,
            disk_bytes: disk_size(&self.path)?,
        })
    }

    /// The number of tables of the top level, L0, of the database.
    ///
    /// # Errors
    ///
    /// As for [`Store::table_counts`].
    pub fn level0_tables(&self) -> Result<usize, StoreError> {
        Ok(self.table_counts()?.level0)
    }

    /// The number of tables of every level of the database.
    ///
    /// # Errors
    ///
    /// As for [`Store::table_counts`].
    pub fn table_count(&self) -> Result<usize, StoreError> {
        Ok(self.table_counts()?.total)
    }

    /// The bytes of every file in the database directory.
    ///
    /// # Errors
    ///
    /// [`StoreError::Size`] when a file's size cannot be read.
    pub fn disk_size(&self) -> Result<u64, StoreError> {
        disk_size(&self.path)
    }

    /// When the database was last compacted, `meta/last-compacted`, in Unix
    /// milliseconds; `None` when it never was.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// the record cannot be decoded.
    pub fn last_compacted(&self) -> Result<Option<u64>, StoreError> {
        Ok(self
            .read()?
            .get::<LastCompacted>(&LastCompactedKey)?
            .map(|last| last.unix_millis))
    }

    /// Compacts the whole database: writes `meta/last-compacted` with the current
    /// time, then compacts every key down to the last level with the memory table
    /// flushed first, so the write of `last-compacted` is compacted in and the space of
    /// deleted keys is freed. Live clones keep reading their own links to the old
    /// tables. Returns the table counts and sizes before and after, and the time it
    /// took.
    ///
    /// # Errors
    ///
    /// [`StoreError::Stamp`] when the clock cannot be read, [`StoreError::Conflict`]
    /// and [`StoreError::Database`] when `last-compacted` cannot be written or the
    /// compaction fails, and the errors of [`Store::table_counts`].
    pub fn compact(&self) -> Result<CompactionReport, StoreError> {
        let before = self.table_counts()?;
        let started = Instant::now();
        self.write_last_compacted(Stamp::now()?.millis())?;
        let options = CompactRangeOptions {
            flush_memtable: true,
            target_level: None,
            rewrite_bottommost: true,
        };
        // The compaction is blocking file I/O; it runs in the store's runtime so that
        // any task it wakes has a runtime.
        wait_for(&self.runtime, async {
            self.tree.compact_range(None, None, &options)
        })??;
        let elapsed = started.elapsed();
        Ok(CompactionReport {
            before,
            after: self.table_counts()?,
            elapsed,
        })
    }

    /// The compaction check of the merge path: first removes every marker, with
    /// [`Store::prune_markers`], when `no_clone_exists` says that `<cache>/clones/`
    /// holds no clone at all, because then no older value can arrive; then compacts,
    /// with [`Store::compact`], when [`compaction_due`] says so for the L0 table count
    /// and `meta/last-compacted`.
    ///
    /// # Errors
    ///
    /// As for [`Store::prune_markers`], [`Store::last_compacted`] and
    /// [`Store::compact`].
    pub fn compact_if_due(
        &self,
        no_clone_exists: bool,
    ) -> Result<CompactionCheck, StoreError> {
        let markers_pruned = if no_clone_exists {
            self.prune_markers()?
        } else {
            0
        };
        let due = compaction_due(
            self.level0_tables()?,
            self.last_compacted()?,
            Stamp::now()?.millis(),
        );
        let compaction = if due { Some(self.compact()?) } else { None };
        Ok(CompactionCheck {
            compaction,
            markers_pruned,
        })
    }

    /// Writes `meta/last-compacted` with `unix_millis`.
    fn write_last_compacted(
        &self,
        unix_millis: u64,
    ) -> Result<(), StoreError> {
        let mut txn = self.write()?;
        txn.put(&LastCompactedKey, &LastCompacted { unix_millis })?;
        txn.commit()
    }

    /// Counts the entries of the database in the `db` directory of `cache_dir`,
    /// whatever its schema version, by their keys alone, and reads its schema version
    /// and its identity when it can, without decoding another record or changing
    /// anything. A cache without a database has no entries.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] when the database cannot be opened or read.
    pub fn inventory(cache_dir: &Path) -> Result<Inventory, StoreError> {
        let fetch_dir = fs::symlink_metadata(cache_dir.join(FETCH_DIR)).is_ok();
        if !cache_dir.join(DATABASE_DIR).is_dir() {
            return Ok(Inventory {
                fetch_dir,
                ..Inventory::default()
            });
        }
        let store = Self::open_tree(cache_dir, &cache_dir.join(DATABASE_DIR))?;
        let inventory = {
            let txn = store.read()?;
            let schema_version = txn
                .inner
                .get(database_key::<SchemaVersion>(&SchemaKey))?
                .and_then(|bytes| decode::<SchemaVersion>(&bytes).ok())
                .map(|schema| schema.version);
            let identity = txn
                .inner
                .get(database_key::<CacheIdentity>(&IdentityKey))?
                .and_then(|bytes| decode::<CacheIdentity>(&bytes).ok());
            let task_keys = txn.raw_keys(Family::Task)?;
            let position_keys = txn.raw_keys(Family::Position)?;
            let order_keys = txn.raw_keys(Family::Order)?;
            let tasks: BTreeSet<TaskId> = task_keys
                .iter()
                .chain(&order_keys)
                .filter_map(|key| TaskId::decode_key(key))
                .chain(
                    position_keys
                        .iter()
                        .filter_map(|key| PositionKey::decode_key(key))
                        .map(|key| key.task),
                )
                .collect();
            Inventory {
                entries: EntryCounts {
                    tasks: tasks.len(),
                    steps: txn.raw_keys(Family::Step)?.len(),
                    shared_steps: 0,
                    positions: position_keys.len(),
                    task_records: task_keys.len(),
                    orders: order_keys.len(),
                    writers: txn.raw_keys(Family::Writer)?.len(),
                    sources: txn.raw_keys(Family::Source)?.len(),
                    destinations: txn.raw_keys(Family::Destination)?.len(),
                },
                schema_version,
                identity,
                fetch_dir,
            }
        };
        store.close()?;
        Ok(inventory)
    }

    /// Wipes the whole cache: first the clones' directory, `clones`, unread, then
    /// the database in the `db` directory of `cache_dir`, whatever its schema version
    /// and identity, then the fetch store's directory, `fetch`, with its content
    /// files and git repositories, and the output CAS, `outputs`; the next
    /// [`Store::open`] creates an empty database, stamped with the current identity
    /// and a new generation.
    /// The caller holds `clones.lock` exclusively and the cache lock, so no clone is
    /// live and no process has the database or the fetch store open.
    ///
    /// Each directory is first renamed, in one step, so a crash during the removal
    /// leaves no partial database or fetch store behind, only a directory that the
    /// next wipe removes.
    ///
    /// # Errors
    ///
    /// [`StoreError::Wipe`] when a directory cannot be renamed or removed.
    pub fn wipe(cache_dir: &Path) -> Result<(), StoreError> {
        wipe_dir(
            &cache_dir.join(CLONES_DIR),
            &cache_dir.join(WIPED_CLONES_DIR),
        )?;
        wipe_dir(&cache_dir.join(DATABASE_DIR), &cache_dir.join(WIPED_DIR))?;
        wipe_dir(&cache_dir.join(FETCH_DIR), &cache_dir.join(WIPED_FETCH_DIR))?;
        wipe_dir(
            &cache_dir.join(OUTPUTS_DIR),
            &cache_dir.join(WIPED_OUTPUTS_DIR),
        )
    }

    /// Opens the database in `database_dir`, creating it if it does not exist,
    /// without checking or writing the schema version; `cache_dir` is the root of
    /// `fetch` and `outputs`.
    fn open_tree(
        cache_dir: &Path,
        database_dir: &Path,
    ) -> Result<Self, StoreError> {
        let path = database_dir.to_path_buf();
        fs::create_dir_all(&path).map_err(|source| {
            StoreError::CreateDir {
                path: path.clone(),
                source,
            }
        })?;
        // A current-thread runtime starts no thread: the tree's tasks run on the
        // threads that wait in `block_on`.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(StoreError::Runtime)?;
        let tree = {
            // The tree starts its background tasks on the runtime it is opened in.
            let _entered = runtime.enter();
            TreeBuilder::with_options(tree_options(path.clone())).build()?
        };
        Ok(Self {
            tree,
            runtime: StoreRuntime(Some(runtime)),
            path,
            cache_dir: cache_dir.to_path_buf(),
            closed: false,
            journaling: false,
        })
    }

    /// The database directory: `db` in the cache directory, unless the store was
    /// opened with another one by [`Store::open_at`].
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The cache directory, which holds the fetch store's directory, the output
    /// files and the canonical database directory, whatever directory this store's
    /// database is in.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Begins a read-only transaction.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the database cannot begin one.
    pub fn read(&self) -> Result<Txn<'_>, StoreError> {
        Ok(Txn {
            store: self,
            inner: self.tree.begin_with_mode(Mode::ReadOnly)?,
            changes: BTreeMap::new(),
        })
    }

    /// Begins a read-write transaction, which changes nothing until it is committed.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the database cannot begin one.
    pub fn write(&self) -> Result<Txn<'_>, StoreError> {
        Ok(Txn {
            store: self,
            inner: self.tree.begin_with_mode(Mode::ReadWrite)?,
            changes: BTreeMap::new(),
        })
    }

    /// Closes the database, after every commit that has started.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when closing fails.
    pub fn close(mut self) -> Result<(), StoreError> {
        self.close_inner()
    }

    /// Closes the tree once.
    fn close_inner(&mut self) -> Result<(), StoreError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        wait_for(&self.runtime, self.tree.close())??;
        Ok(())
    }

    /// Hands the write-ahead log to the disk and waits until it is there, so every
    /// committed record survives a crash of the machine; the merge of a clone syncs
    /// the canonical database this way before it deletes the clone.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the log cannot be written or synced.
    pub fn sync(&self) -> Result<(), StoreError> {
        self.tree.flush_wal(true)?;
        Ok(())
    }

    /// Writes the schema version, `current`, the identity of this process, and a new
    /// generation into a new database, in one transaction, when `create` is true, or
    /// checks the version of an existing one first and then its identity against
    /// `current`.
    ///
    /// A database of this schema version always gets its identity in the transaction
    /// that creates it, so one that has none is refused: kizz cannot tell whose
    /// cache it is, and only `kizz cache reset --all` makes it usable again. A
    /// database without a schema version is refused with
    /// [`StoreError::SchemaMissing`] when `create` is false, and nothing is written.
    fn check_stamp(
        &self,
        current: &CacheIdentity,
        create: bool,
    ) -> Result<(), StoreError> {
        let mut txn = self.write()?;
        match txn.get::<SchemaVersion>(&SchemaKey)? {
            Some(SchemaVersion {
                version: SCHEMA_VERSION,
            }) => {},
            Some(SchemaVersion { version }) => {
                return Err(StoreError::SchemaMismatch {
                    path: self.path.clone(),
                    found: version,
                    expected: SCHEMA_VERSION,
                });
            },
            None if !create => {
                return Err(StoreError::SchemaMissing {
                    path: self.path.clone(),
                });
            },
            None => {
                txn.put(&SchemaKey, &SchemaVersion {
                    version: SCHEMA_VERSION,
                })?;
                txn.put(&IdentityKey, current)?;
                txn.put(&GenerationKey, &Generation {
                    stamp: Stamp::now()?,
                })?;
                return txn.commit();
            },
        }
        let Some(stored) = txn.get::<CacheIdentity>(&IdentityKey)? else {
            return Err(StoreError::IdentityMissing {
                path: self.path.clone(),
            });
        };
        let differences = stored.differences(current);
        if differences.is_empty() {
            Ok(())
        } else {
            Err(StoreError::IdentityMismatch {
                path: self.path.clone(),
                differences,
            })
        }
    }
}

/// The bytes of every file under `path`, without following symbolic links;
/// saturating.
fn disk_size(path: &Path) -> Result<u64, StoreError> {
    let size_error = |path: &Path| {
        let path = path.to_path_buf();
        move |source| StoreError::Size { path, source }
    };
    let metadata = fs::symlink_metadata(path).map_err(size_error(path))?;
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path).map_err(size_error(path))? {
        let entry = entry.map_err(size_error(path))?;
        total = total.saturating_add(disk_size(&entry.path())?);
    }
    Ok(total)
}

/// Removes the directory `path`, after renaming it to `wiped`, and first removes
/// what an earlier wipe left at `wiped`. A missing directory is already wiped.
fn wipe_dir(
    path: &Path,
    wiped: &Path,
) -> Result<(), StoreError> {
    let remove = |dir: &Path| {
        match fs::remove_dir_all(dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(StoreError::Wipe {
                    path: dir.to_path_buf(),
                    source: error,
                })
            },
            _ => Ok(()),
        }
    };
    remove(wiped)?;
    match fs::rename(path, wiped) {
        Ok(()) => remove(wiped),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(StoreError::Wipe {
                path: path.to_path_buf(),
                source: error,
            })
        },
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Nothing can report a failure here; the next open recovers from the log.
        let _ignored: Result<(), StoreError> = self.close_inner();
    }
}

/// A transaction on the [`Store`]: a consistent snapshot of the records, and for a
/// write transaction, the changes to commit. Dropping it without committing discards
/// the changes.
pub struct Txn<'s> {
    /// The store.
    store: &'s Store,
    /// The `SurrealKV` transaction.
    inner: Transaction,
    /// The last change of each key the transaction put or deleted, with its stamp, by
    /// its full database key, which [`Txn::commit`] journals when the store journals.
    changes: BTreeMap<Vec<u8>, (JournalChange, Stamp)>,
}

impl std::fmt::Debug for Txn<'_> {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("Txn")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl Txn<'_> {
    /// The record of type `R` at `key`, if there is one.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// the stored record cannot be decoded.
    pub fn get<R: Record>(
        &self,
        key: &R::Key,
    ) -> Result<Option<R>, StoreError> {
        self.inner
            .get(database_key::<R>(key))?
            .map(|bytes| decode_value::<R>(&bytes).map(|(_, record)| record))
            .transpose()
    }

    /// The record of type `R` at `key`, if there is one, with the stamp of when it
    /// was written.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for a record of the `meta/` family, which carries
    /// no stamp, [`StoreError::Database`] when the read fails, and
    /// [`StoreError::Decode`] when the stored value cannot be decoded.
    pub fn get_stamped<R: Record>(
        &self,
        key: &R::Key,
    ) -> Result<Option<(Stamp, R)>, StoreError> {
        let key = database_key::<R>(key);
        if !R::FAMILY.is_stamped() {
            return Err(StoreError::NotStamped { key });
        }
        self.inner
            .get(key)?
            .map(|bytes| {
                let (stamp, record) = decode_value::<R>(&bytes)?;
                stamp
                    .map(|stamp| (stamp, record))
                    .ok_or(StoreError::NotStamped { key: Vec::new() })
            })
            .transpose()
    }

    /// The stamp and the record's bytes of the value at the full database key
    /// `key`, of any family outside `meta/`, if there is one, without decoding the
    /// record, so a caller reads the stamp of any value without knowing its type.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for a `meta/` key or a key of no family,
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// the envelope cannot be decoded.
    pub fn get_raw(
        &self,
        key: &[u8],
    ) -> Result<Option<RawValue>, StoreError> {
        let Some(family) = Family::of_key(key).filter(|family| family.is_stamped()) else {
            return Err(StoreError::NotStamped { key: key.to_vec() });
        };
        self.inner
            .get(key)?
            .map(|bytes| {
                let (stamp, record) = open_envelope(&bytes)
                    .map_err(|source| StoreError::Decode { family, source })?;
                Ok(RawValue {
                    stamp,
                    record: record.to_vec(),
                })
            })
            .transpose()
    }

    /// Writes `record` at `key`, replacing any record there, when the transaction
    /// commits. A record outside `meta/` gets its own stamp ([`Record::own_stamp`])
    /// when it holds one, and otherwise the next stamp of the process's generator.
    ///
    /// # Errors
    ///
    /// [`StoreError::Stamp`] when no stamp can be taken, [`StoreError::Encode`] when
    /// the record cannot be encoded, and [`StoreError::Database`] when the
    /// transaction is read-only.
    pub fn put<R: Record>(
        &mut self,
        key: &R::Key,
        record: &R,
    ) -> Result<(), StoreError> {
        let stamp = if R::FAMILY.is_stamped() {
            Some(match record.own_stamp() {
                Some(stamp) => stamp,
                None => Stamp::now()?,
            })
        } else {
            None
        };
        self.put_value(key, record, stamp)
    }

    /// Writes `record` at `key` with the caller's `stamp`, replacing any record
    /// there, when the transaction commits, as the merge and the step records do.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for a record of the `meta/` family, which carries
    /// no stamp, [`StoreError::Encode`] when the record cannot be encoded, and
    /// [`StoreError::Database`] when the transaction is read-only.
    pub fn put_stamped<R: Record>(
        &mut self,
        key: &R::Key,
        record: &R,
        stamp: Stamp,
    ) -> Result<(), StoreError> {
        if !R::FAMILY.is_stamped() {
            return Err(StoreError::NotStamped {
                key: database_key::<R>(key),
            });
        }
        self.put_value(key, record, Some(stamp))
    }

    /// Writes `record` at `key`, in an envelope with `stamp` when there is one. On a
    /// store that does not journal, the canonical database, the write also removes
    /// the key's delete marker, if there is one, in the same transaction.
    fn put_value<R: Record>(
        &mut self,
        key: &R::Key,
        record: &R,
        stamp: Option<Stamp>,
    ) -> Result<(), StoreError> {
        let bytes = encode_value(record, stamp)?;
        let key = database_key::<R>(key);
        self.inner.set(&key, bytes)?;
        if !self.store.journaling && is_marked_family(R::FAMILY) {
            let marker = database_key::<DeleteMarker>(&DeletedKey(key.clone()));
            if self.inner.get(&marker)?.is_some() {
                self.inner.delete(&marker)?;
            }
        }
        self.note(key, JournalChange::Written, stamp)
    }

    /// Deletes the record of type `R` at `key`, if there is one, when the transaction
    /// commits.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the transaction is read-only, and, on a store
    /// that journals, [`StoreError::Stamp`] when no stamp can be taken for the
    /// delete.
    pub fn delete<R: Record>(
        &mut self,
        key: &R::Key,
    ) -> Result<(), StoreError> {
        let key = database_key::<R>(key);
        self.inner.delete(&key)?;
        self.note(key, JournalChange::Deleted, None)
    }

    /// Deletes the record of type `R` at `key`, as [`Txn::delete`] does, and on a
    /// store that does not journal, the canonical database, writes the key's delete
    /// marker, `deleted/<database key>`, with a new stamp, in the same transaction,
    /// as `kizz cache clean` and a path reset do for every key they remove. A clone
    /// writes no marker: its journal records the delete, and the merge writes the
    /// marker of a delete it applies.
    ///
    /// # Errors
    ///
    /// [`StoreError::Stamp`] when no stamp can be taken, [`StoreError::Encode`] when
    /// the marker cannot be encoded, and [`StoreError::Database`] when the
    /// transaction is read-only.
    pub fn delete_marked<R: Record>(
        &mut self,
        key: &R::Key,
    ) -> Result<(), StoreError> {
        let database_key = database_key::<R>(key);
        self.delete::<R>(key)?;
        if !self.store.journaling {
            self.put_value(
                &DeletedKey(database_key),
                &DeleteMarker,
                Some(Stamp::now()?),
            )?;
        }
        Ok(())
    }

    /// The newest stamp of the markers that apply to the full database key `key`, or
    /// `None` when none does: the key's own delete marker, and for a key of a family
    /// keyed by absolute paths, the reset markers of the directories that a path
    /// reset of theirs would remove the key for, as `kizz_core::cleanup::plan_reset`
    /// selects them:
    ///
    /// * a step position, a task record or learned order, when the task's `kizz.md` is in
    ///   the directory or under it, compared by path components;
    /// * a last writer, when its path is under the directory, the directory itself
    ///   excluded;
    /// * a destination record, when its directory is the directory or under it;
    /// * a step record, through its owners, when it has an owner and every owner is a
    ///   task under the directory, read from `record`, the bytes of the step record whose
    ///   key it is, such as a clone's value; without `record`, only its delete marker
    ///   applies.
    ///
    /// No reset marker applies to the other families. `record` is read only for a
    /// step record.
    ///
    /// It reads every reset marker of the database for each call; the merge, which
    /// checks many keys while no reset marker can change, reads them once and checks
    /// each key by the same rule.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, [`StoreError::MalformedKey`] when
    /// a reset marker's key cannot be decoded, and [`StoreError::Decode`] when a
    /// marker or `record` cannot be decoded.
    pub fn marker_for(
        &self,
        key: &[u8],
        record: Option<&[u8]>,
    ) -> Result<Option<Stamp>, StoreError> {
        self.newest_marker(key, record, None)
    }

    /// Every reset marker of the database, with its directory and stamp, read once,
    /// for [`Txn::marker_with`]. The list stays right only while no reset marker can
    /// be written: a reset marker is written only under `kizz.lock`, so a caller
    /// that holds `kizz.lock` for as long as it uses the list, as the merge does,
    /// sees no change.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, [`StoreError::MalformedKey`] when
    /// a reset marker's key cannot be decoded, and [`StoreError::Decode`] when a
    /// marker cannot be decoded.
    pub(crate) fn reset_markers(&self) -> Result<ResetMarkers, StoreError> {
        Ok(ResetMarkers(
            self.scan_stamped::<ResetMarker>(&[])?
                .into_iter()
                .map(|(PathKey(dir), stamp, ResetMarker)| (dir, stamp))
                .collect(),
        ))
    }

    /// As [`Txn::marker_for`], with the reset markers taken from `resets`, read
    /// earlier by [`Txn::reset_markers`], instead of from the database; the key's
    /// delete marker is still read from the database. When `resets` is empty, no
    /// reset marker can apply, and a step record's `record` is not decoded.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the read fails, and [`StoreError::Decode`] when
    /// the delete marker cannot be decoded, or `record` when it is read.
    pub(crate) fn marker_with(
        &self,
        key: &[u8],
        record: Option<&[u8]>,
        resets: &ResetMarkers,
    ) -> Result<Option<Stamp>, StoreError> {
        self.newest_marker(key, record, Some(resets))
    }

    /// The rule of [`Txn::marker_for`], with the reset markers from `resets` when
    /// given, and else read from the database.
    fn newest_marker(
        &self,
        key: &[u8],
        record: Option<&[u8]>,
        resets: Option<&ResetMarkers>,
    ) -> Result<Option<Stamp>, StoreError> {
        let mut newest = self
            .get_stamped::<DeleteMarker>(&DeletedKey(key.to_vec()))?
            .map(|(stamp, DeleteMarker)| stamp);
        if resets.is_some_and(|resets| resets.0.is_empty()) {
            return Ok(newest);
        }
        let Some(family) = Family::of_key(key) else {
            return Ok(newest);
        };
        let rest = key.get(family.prefix().len()..).unwrap_or_default();
        let covered: Box<dyn Fn(&Path) -> bool + '_> = match family {
            Family::Position => {
                let Some(position) = PositionKey::decode_key(rest) else {
                    return Ok(newest);
                };
                Box::new(move |dir| position.task.file.starts_with(dir))
            },
            Family::Task | Family::Order => {
                let Some(task) = TaskId::decode_key(rest) else {
                    return Ok(newest);
                };
                Box::new(move |dir| task.file.starts_with(dir))
            },
            Family::Writer => Box::new(move |dir| rest.starts_with(&path_prefix(dir))),
            Family::Destination => {
                let Some(PathKey(path)) = PathKey::decode_key(rest) else {
                    return Ok(newest);
                };
                Box::new(move |dir| path.starts_with(dir))
            },
            Family::Step => {
                let Some(record) = record else {
                    return Ok(newest);
                };
                let owners = decode::<StepRecord>(record)?.owners;
                if owners.is_empty() {
                    return Ok(newest);
                }
                Box::new(move |dir| owners.iter().all(|owner| owner.file.starts_with(dir)))
            },
            Family::Meta | Family::Source | Family::Journal | Family::Deleted | Family::Reset => {
                return Ok(newest);
            },
        };
        let mut consider = |dir: &Path, stamp: Stamp| {
            if covered(dir) && newest.is_none_or(|newest| stamp > newest) {
                newest = Some(stamp);
            }
        };
        match resets {
            Some(resets) => {
                for (dir, stamp) in &resets.0 {
                    consider(dir, *stamp);
                }
            },
            None => {
                for (PathKey(dir), stamp, ResetMarker) in self.scan_stamped::<ResetMarker>(&[])? {
                    consider(&dir, stamp);
                }
            },
        }
        Ok(newest)
    }

    /// Writes `value`, a stamp and the bytes of a record as [`Txn::get_raw`] gives
    /// them, at the full database key `key`, replacing any value there, and removes
    /// the key's delete marker, if there is one, in the same transaction: a winning
    /// write of a merge, which keeps the clone's stamp. It writes no journal entry.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for a key of a family that the merge never writes:
    /// `meta/`, the journal, the markers, or no family; [`StoreError::Encode`] when
    /// the envelope cannot be encoded, and [`StoreError::Database`] when the
    /// transaction is read-only.
    pub(crate) fn put_raw(
        &mut self,
        key: &[u8],
        value: &RawValue,
    ) -> Result<(), StoreError> {
        let family = merged_family(key)?;
        let mut encoder = Encoder::new(Vec::new());
        encoder
            .array(2)
            .and_then(|encoder| encoder.encode(value.stamp))
            .map_err(|error| {
                StoreError::Encode {
                    family,
                    message: error.to_string(),
                }
            })?;
        let mut bytes = encoder.into_writer();
        bytes.extend_from_slice(&value.record);
        self.inner.set(key, bytes)?;
        let marker = database_key::<DeleteMarker>(&DeletedKey(key.to_vec()));
        if self.inner.get(&marker)?.is_some() {
            self.inner.delete(&marker)?;
        }
        Ok(())
    }

    /// Deletes the value at the full database key `key`, if there is one, and
    /// writes the key's delete marker with `stamp` in the same transaction: a
    /// winning delete of a merge, which keeps the stamp of the clone's delete. It
    /// writes no journal entry.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for a key of a family that the merge never
    /// deletes, as for [`Txn::put_raw`]; [`StoreError::Encode`] when the marker
    /// cannot be encoded, and [`StoreError::Database`] when the transaction is
    /// read-only.
    pub(crate) fn delete_raw(
        &mut self,
        key: &[u8],
        stamp: Stamp,
    ) -> Result<(), StoreError> {
        merged_family(key)?;
        self.inner.delete(key)?;
        let marker = encode_value(&DeleteMarker, Some(stamp))?;
        self.inner.set(
            database_key::<DeleteMarker>(&DeletedKey(key.to_vec())),
            marker,
        )?;
        Ok(())
    }

    /// Notes `change` as the last change of the full database key `key`, with
    /// `stamp`, or a new stamp when there is none, for the journal of a store that
    /// journals.
    fn note(
        &mut self,
        key: Vec<u8>,
        change: JournalChange,
        stamp: Option<Stamp>,
    ) -> Result<(), StoreError> {
        if self.store.journaling {
            let stamp = match stamp {
                Some(stamp) => stamp,
                None => Stamp::now()?,
            };
            self.changes.insert(key, (change, stamp));
        }
        Ok(())
    }

    /// Every record of type `R` whose key, after the family prefix, starts with
    /// `prefix`, in key order. An empty prefix selects the whole family.
    ///
    /// # Errors
    ///
    /// [`StoreError::Database`] when the scan fails, [`StoreError::MalformedKey`] and
    /// [`StoreError::Decode`] when a stored key or record cannot be decoded.
    pub fn scan<R: Record>(
        &self,
        prefix: &[u8],
    ) -> Result<Vec<(R::Key, R)>, StoreError> {
        let mut records = Vec::new();
        self.scan_values::<R>(prefix, |key, _, record| records.push((key, record)))?;
        Ok(records)
    }

    /// Every record of type `R` outside `meta/` whose key, after the family prefix,
    /// starts with `prefix`, with its stamp, in key order.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotStamped`] for the `meta/` family, and as for [`Txn::scan`].
    pub fn scan_stamped<R: Record>(
        &self,
        prefix: &[u8],
    ) -> Result<Vec<(R::Key, Stamp, R)>, StoreError> {
        if !R::FAMILY.is_stamped() {
            return Err(StoreError::NotStamped {
                key: R::FAMILY.prefix().to_vec(),
            });
        }
        let mut records = Vec::new();
        let mut missing = false;
        self.scan_values::<R>(prefix, |key, stamp, record| {
            match stamp {
                Some(stamp) => records.push((key, stamp, record)),
                None => missing = true,
            }
        })?;
        if missing {
            return Err(StoreError::NotStamped {
                key: R::FAMILY.prefix().to_vec(),
            });
        }
        Ok(records)
    }

    /// Calls `each` with every key, stamp and record of type `R` whose key, after the
    /// family prefix, starts with `prefix`, in key order.
    fn scan_values<R: Record>(
        &self,
        prefix: &[u8],
        mut each: impl FnMut(R::Key, Option<Stamp>, R),
    ) -> Result<(), StoreError> {
        let family = R::FAMILY.prefix();
        let mut start = family.to_vec();
        start.extend_from_slice(prefix);
        let mut options = ReadOptions::new();
        options.set_iterate_upper_bound(prefix_end(&start));
        options.set_iterate_lower_bound(Some(start));
        let mut iter = self.inner.range_with_options(&options)?;
        let mut valid = iter.seek_first()?;
        while valid {
            let key = iter
                .key()
                .user_key()
                .strip_prefix(family)
                .and_then(R::Key::decode_key)
                .ok_or(StoreError::MalformedKey { family: R::FAMILY })?;
            let (stamp, record) = decode_value::<R>(&iter.value()?)?;
            each(key, stamp, record);
            valid = iter.next()?;
        }
        Ok(())
    }

    /// The key of every entry of `family`, after the family prefix, in key order,
    /// without decoding a key or a record.
    fn raw_keys(
        &self,
        family: Family,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let start = family.prefix().to_vec();
        let mut options = ReadOptions::new();
        options.set_iterate_upper_bound(prefix_end(&start));
        options.set_iterate_lower_bound(Some(start));
        let mut iter = self.inner.range_with_options(&options)?;
        let mut keys = Vec::new();
        let mut valid = iter.seek_first()?;
        while valid {
            if let Some(key) = iter.key().user_key().strip_prefix(family.prefix()) {
                keys.push(key.to_vec());
            }
            valid = iter.next()?;
        }
        Ok(keys)
    }

    /// Commits every change of the transaction, or none of them. On a store that
    /// journals, the same commit writes a journal entry for every key the
    /// transaction put or deleted, in an envelope with the stamp of its last change.
    ///
    /// # Errors
    ///
    /// [`StoreError::Conflict`] when a concurrent transaction committed a change to a
    /// record this one wrote, [`StoreError::Encode`] when a journal entry cannot be
    /// encoded, and [`StoreError::Database`] when the commit fails; in every case
    /// nothing was written.
    pub fn commit(mut self) -> Result<(), StoreError> {
        for (key, (change, stamp)) in std::mem::take(&mut self.changes) {
            let bytes = encode_value(&JournalEntry { change }, Some(stamp))?;
            self.inner
                .set(database_key::<JournalEntry>(&JournalKey(key)), bytes)?;
        }
        self.inner.set_durability(Durability::Eventual);
        match wait_for(&self.store.runtime, self.inner.commit())? {
            Ok(()) => {},
            Err(surrealkv::Error::TransactionWriteConflict) => return Err(StoreError::Conflict),
            Err(error) => return Err(error.into()),
        }
        // Hand the log to the operating system, so the commit survives a crash of
        // this process.
        self.store.tree.flush_wal(false)?;
        Ok(())
    }
}

/// The store's runtime, which never panics when it is dropped ("Kizz never
/// panics").
///
/// Dropping a Tokio runtime waits for its blocking pool, which panics with "Cannot
/// drop a runtime in a context where blocking is not allowed" inside an
/// asynchronous context. Kizz drops no store there, but should one be dropped
/// there, its runtime shuts down in the background, with
/// `Runtime::shutdown_background`, which does not wait, instead; elsewhere it shuts
/// down as usual. The runtime is `None` only while it is dropped.
struct StoreRuntime(Option<tokio::runtime::Runtime>);

impl StoreRuntime {
    /// The runtime, until it is dropped.
    const fn get(&self) -> Option<&tokio::runtime::Runtime> {
        self.0.as_ref()
    }
}

impl Drop for StoreRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            runtime.shutdown_background();
        }
    }
}

/// Runs `future` to its end on `runtime` with `Runtime::block_on`, after checking
/// that the calling thread is in no runtime, where `block_on` would panic.
///
/// # Errors
///
/// [`StoreError::InsideRuntime`] when the calling thread is in a runtime; the
/// future is dropped without running. [`StoreError::Runtime`] for a runtime that
/// is already gone, which only a store being dropped has.
fn wait_for<F: Future>(
    runtime: &StoreRuntime,
    future: F,
) -> Result<F::Output, StoreError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(StoreError::InsideRuntime);
    }
    let Some(runtime) = runtime.get() else {
        return Err(StoreError::Runtime(io::Error::other(
            "the cache database runtime has shut down",
        )));
    };
    Ok(runtime.block_on(future))
}

/// Encodes `record` as it is stored: bare without a stamp, and in an envelope, a
/// CBOR array of `stamp` and the record, with one.
fn encode_value<R: Record>(
    record: &R,
    stamp: Option<Stamp>,
) -> Result<Vec<u8>, StoreError> {
    let encode = || {
        let mut encoder = Encoder::new(Vec::new());
        if let Some(stamp) = stamp {
            encoder.array(2)?.encode(stamp)?;
        }
        encoder.encode(record)?;
        Ok::<_, minicbor::encode::Error<std::convert::Infallible>>(encoder.into_writer())
    };
    encode().map_err(|error| {
        StoreError::Encode {
            family: R::FAMILY,
            message: error.to_string(),
        }
    })
}

/// Decodes a stored value of type `R`: with the stamp of its envelope for a family
/// outside `meta/`, and bare, with no stamp, for `meta/`.
fn decode_value<R: Record>(bytes: &[u8]) -> Result<(Option<Stamp>, R), StoreError> {
    if !R::FAMILY.is_stamped() {
        return Ok((None, decode::<R>(bytes)?));
    }
    let (stamp, record) = open_envelope(bytes).map_err(|source| {
        StoreError::Decode {
            family: R::FAMILY,
            source,
        }
    })?;
    Ok((Some(stamp), decode::<R>(record)?))
}

/// The stamp of the envelope `bytes` and the bytes of the record in it.
fn open_envelope(bytes: &[u8]) -> Result<(Stamp, &[u8]), minicbor::decode::Error> {
    let mut decoder = Decoder::new(bytes);
    if decoder.array()? != Some(2) {
        return Err(minicbor::decode::Error::message(
            "a stamped value is an array of a stamp and a record",
        ));
    }
    let stamp: Stamp = decoder.decode()?;
    let record = bytes
        .get(decoder.position()..)
        .ok_or_else(minicbor::decode::Error::end_of_input)?;
    Ok((stamp, record))
}

/// Decodes a bare stored record of type `R`.
fn decode<R: Record>(bytes: &[u8]) -> Result<R, StoreError> {
    minicbor::decode(bytes).map_err(|source| {
        StoreError::Decode {
            family: R::FAMILY,
            source,
        }
    })
}

/// The first key after every key that starts with `prefix`, or `None` when no such
/// key exists because the prefix is all `0xFF` bytes.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if let Some(next) = last.checked_add(1) {
            end.push(next);
            return Some(end);
        }
    }
    None
}

/// Whether a key of `family` can have a delete marker: the families that
/// `kizz cache clean`, a path reset and a merge remove keys of.
const fn is_marked_family(family: Family) -> bool {
    !matches!(
        family,
        Family::Meta | Family::Journal | Family::Deleted | Family::Reset
    )
}

/// The family of the full database key `key` when a merge writes or deletes keys of
/// it: every family that can have a delete marker.
fn merged_family(key: &[u8]) -> Result<Family, StoreError> {
    Family::of_key(key)
        .filter(|family| is_marked_family(*family))
        .ok_or_else(|| StoreError::NotStamped { key: key.to_vec() })
}

/// Unit tests for the parts of the store that need no database.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// The store's runtime, dropped inside an asynchronous context, where dropping a
    /// Tokio runtime panics with "Cannot drop a runtime in a context where blocking
    /// is not allowed", shuts down in the background instead, and the context goes
    /// on; dropped outside one, it shuts down as usual.
    #[test]
    fn the_runtime_drops_without_a_panic_inside_an_asynchronous_context() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let inside = StoreRuntime(Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
        ));
        assert!(inside.get().is_some());
        outer.block_on(async move { drop(inside) });
        let outside = StoreRuntime(Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
        ));
        drop(outside);
        let gone = StoreRuntime(None);
        assert!(matches!(
            wait_for(&gone, async { 5 }),
            Err(StoreError::Runtime(_))
        ));
    }

    /// Waiting for the database from inside a runtime is
    /// [`StoreError::InsideRuntime`], where `Runtime::block_on` would panic, and
    /// the future never runs; outside a runtime, it runs to its end.
    #[test]
    fn waiting_inside_a_runtime_is_an_error() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let runtime = StoreRuntime(Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
        ));
        let ran = Cell::new(false);
        let entered = outer.enter();
        let inside = wait_for(&runtime, async { ran.set(true) });
        assert!(
            matches!(inside, Err(StoreError::InsideRuntime)),
            "{inside:?}"
        );
        assert!(!ran.get());
        assert_eq!(
            StoreError::InsideRuntime.to_string(),
            "the cache database cannot be waited for from inside an asynchronous task"
        );
        drop(entered);
        assert_eq!(wait_for(&runtime, async { 5 }).unwrap(), 5);
    }

    #[test]
    fn prefix_end_is_the_first_key_after_the_prefix() {
        assert_eq!(prefix_end(b"task/"), Some(b"task0".to_vec()));
        assert_eq!(prefix_end(b"a\xFF\xFF"), Some(b"b".to_vec()));
        assert_eq!(prefix_end(b"\xFF\xFF"), None);
        assert_eq!(prefix_end(b""), None);
    }

    #[test]
    fn schema_mismatch_names_both_versions_and_the_reset_command() {
        let message = StoreError::SchemaMismatch {
            path: PathBuf::from("/cache/db"),
            found: 5,
            expected: SCHEMA_VERSION,
        }
        .to_string();
        assert!(message.contains("schema version 5"), "{message}");
        assert!(
            message.contains(&format!("schema version {SCHEMA_VERSION}")),
            "{message}"
        );
        assert!(message.contains("`kizz cache reset --all`"), "{message}");
        assert!(message.contains("/cache/db"), "{message}");
    }

    /// The identity mismatch names each difference, stored and current, says that the
    /// cache is not portable, and gives both ways on.
    #[test]
    fn identity_mismatch_names_each_difference_and_both_ways_on() {
        let message = StoreError::IdentityMismatch {
            path: PathBuf::from("/cache/db"),
            differences: vec![
                IdentityDifference {
                    part: crate::IdentityPart::Host,
                    stored: String::from(r#""old-host""#),
                    current: String::from(r#""new-host""#),
                },
                IdentityDifference {
                    part: crate::IdentityPart::Umask,
                    stored: String::from("0022"),
                    current: String::from("0077"),
                },
            ],
        }
        .to_string();
        assert_eq!(
            message,
            "the cache database at `/cache/db` belongs to another machine or user, so kizz \
             refuses to use it: host name: \"old-host\" in the cache, \"new-host\" now; umask: \
             0022 in the cache, 0077 now; the cache is not portable between machines and users; \
             run `kizz cache reset --all` to wipe the cache, or set `KIZZ_CACHE_DIR` to use \
             another cache"
        );
    }

    /// The missing-identity error says that the identity is missing, that the cache
    /// is not portable, and gives both ways on.
    #[test]
    fn identity_missing_says_so_and_gives_both_ways_on() {
        let message = StoreError::IdentityMissing {
            path: PathBuf::from("/cache/db"),
        }
        .to_string();
        assert_eq!(
            message,
            "the cache database at `/cache/db` has no cache identity, so kizz cannot tell \
             which machine and user it belongs to and refuses to use it; the cache is not \
             portable between machines and users; run `kizz cache reset --all` to wipe the \
             cache, or set `KIZZ_CACHE_DIR` to use another cache"
        );
    }

    /// The check that every open makes refuses a stored identity whose CPU models
    /// differ from the current ones, also for the lists that the joined text of earlier
    /// versions showed alike, naming the CPU model alone; its error text shows the
    /// stored and the current list differently; and it accepts the stored models
    /// themselves.
    #[test]
    fn the_open_check_refuses_and_tells_apart_cpu_models_that_once_showed_alike() {
        let base = CacheIdentity::current();
        for collision in crate::identity::colliding_cpu_models() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            let stored = CacheIdentity {
                cpu_models: collision.stored,
                ..base.clone()
            };
            let current = CacheIdentity {
                cpu_models: collision.current,
                ..base.clone()
            };
            let mut txn = store.write().unwrap();
            txn.put(&IdentityKey, &stored).unwrap();
            txn.commit().unwrap();
            store.check_stamp(&stored, true).unwrap();
            let error = store.check_stamp(&current, true).unwrap_err();
            let message = error.to_string();
            match error {
                StoreError::IdentityMismatch { path, differences } => {
                    assert_eq!(path, dir.path().join(DATABASE_DIR));
                    assert_eq!(differences, vec![IdentityDifference {
                        part: crate::IdentityPart::CpuModel,
                        stored: String::from(collision.stored_text),
                        current: String::from(collision.current_text),
                    }]);
                },
                other => panic!("expected an identity mismatch, got {other:?}"),
            }
            assert_ne!(collision.stored_text, collision.current_text);
            let shown = format!(
                "refuses to use it: CPU model: {} in the cache, {} now; the cache is not",
                collision.stored_text, collision.current_text
            );
            assert!(message.contains(&shown), "{message}");
            store.close().unwrap();
        }
    }

    /// Version 31 adds the step metadata to step records, after version 30 stored
    /// every value outside `meta/` with a stamp and added the generation.
    #[test]
    fn schema_version_31_adds_the_step_metadata() {
        assert_eq!(SCHEMA_VERSION, 31);
    }

    /// The store's thresholds keep write pacing from running: `SurrealKV` paces a
    /// write only while a count of immutable memory tables passes its threshold less
    /// 2, or a count of level-0 files its threshold less 4 (`StallThresholds::new`
    /// and `WriteStallController::check` in `vendor/surrealkv/src/stall.rs`), and
    /// both counts are lengths of collections in memory, which never pass
    /// `isize::MAX`.
    #[test]
    fn write_pacing_cannot_run_under_the_store_thresholds() {
        let options = tree_options(PathBuf::from("/cache/db"));
        assert_eq!(options.memtable_stall_threshold, STALL_THRESHOLD);
        assert_eq!(options.l0_stall_threshold, STALL_THRESHOLD);
        let memtable_soft_limit = options.memtable_stall_threshold.saturating_sub(2).max(1);
        let l0_soft_limit = options.l0_stall_threshold.saturating_sub(4).max(1);
        let longest = usize::try_from(isize::MAX).unwrap();
        assert!(memtable_soft_limit > longest);
        assert!(l0_soft_limit > longest);
    }
}
