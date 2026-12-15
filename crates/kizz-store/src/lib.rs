// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The kizz cache: its location, its lock file, and the store of typed records.
//!
//! * [`location`]: the cache is `KIZZ_CACHE_DIR` when set, otherwise
//!   `$XDG_CACHE_HOME/kizz`, otherwise `~/.cache/kizz`.
//! * [`lock`]: one process at a time holds `kizz.lock` in the cache directory, and any
//!   other waits and says what it is waiting for; runs share `clones.lock`, which `clean`
//!   and `reset` take alone.
//! * [`store`]: the records live in `SurrealKV`, embedded, in the `db` directory of the
//!   cache, or in another database directory that the store is opened with, as CBOR
//!   encoded with `minicbor`; the store starts no thread of its own.
//! * [`identity`]: the stamp of the machine and user that the cache belongs to, which the
//!   store writes into a new database and compares on every later open.
//! * [`records`]: the record families, their key layout, and their typed records.
//! * [`step`]: the contents of step records: the step specification, the observations
//!   with their path states, and how the step ended.
//! * [`machine`]: the machine state that each step record keeps, and how the parts that a
//!   step names are compared and shown.
//! * [`explanation`]: the contents of explanations: why a step ran, or that it was
//!   cached, as the step-position records keep them for `kizz why`.
//! * [`fetched`]: the records of the fetch store: one per fetched source, by its
//!   canonical URL, and one per mirror that is not vendored, by its destination
//!   directory.
//! * [`content`]: the content files of the fetch store under `<cache>/fetch/`, named by
//!   their BLAKE3 hash and written through a temporary file.
//! * [`stamp`]: `UUIDv7` stamps of when a value was written, strictly increasing within
//!   the process.
//! * [`clone`]: clones of the database under `<cache>/clones/`, made by reflink, hard
//!   link or copy, which a build or a run uses as its private database and holds locked;
//!   [`orphans`] finds the clones that no process holds, and [`discard_orphans`] deletes
//!   them unread.
//! * [`merge`](mod@merge): the merge of a clone's journal into the canonical database,
//!   where the newest stamp of each key wins; [`finish`] ends a clone, counting its
//!   failed attempts, and [`recover`] finishes every clone that no process holds.
//! * [`compaction`]: the compaction check of the canonical database after a merge,
//!   [`compaction_due`], with `meta/last-compacted` and the table limit and interval.

pub mod clone;
pub mod compaction;
pub mod content;
pub mod explanation;
pub mod fetched;
pub mod identity;
pub mod location;
pub mod lock;
pub mod machine;
pub mod merge;
pub mod outputs;
pub mod records;
pub mod stamp;
pub mod step;
pub mod store;

pub use clone::{
    BUILDING_SUFFIX, CLONES_DIR, CacheClone, CloneCounts, CloneError, CloneMethod, Discarded,
    HOLDER_FILE, HeldClone, MERGE_ATTEMPTS_FILE, OrphanClone, Orphans, clones_dir, create_clone,
    create_clone_with, discard_orphans, live_clone_holders, orphans,
};
pub use compaction::{
    COMPACT_INTERVAL, COMPACT_TABLE_LIMIT, CompactionCheck, CompactionReport, TableCounts,
    compaction_due,
};
pub use content::{
    COPY_BUFFER_SIZE, ContentError, ContentWriter, FETCH_DIR, FetchFiles, StoredContent,
};
pub use explanation::{
    BuildId, ChangedInput, EnvChange, Explanation, ModuleChange, ModuleChangeKind, Reason,
    SelfInflicted, TaskLabel, Verdict, Writer,
};
pub use fetched::{
    ContentHashes, DestinationRecord, FileContent, RelativePath, Sha256Hash, SourceContent,
    SourceKey, SourceKind, SourceRecord, TreeEntry, TreeEntryKind,
};
pub use identity::{
    CacheIdentity, IdentityDifference, IdentityKey, IdentityPart, identity_differences_text,
};
/// The validator that a source record keeps, from the fetch interface, so the users
/// of the records need no second import.
pub use kizz_fetch::{Validator, ValidatorKind};
pub use location::{LocationError, cache_dir, cache_dir_from_env};
pub use lock::{
    CLONES_LOCK_FILE_NAME, CacheLock, ClonesLock, ClonesLockMode, LOCK_FILE_NAME, LockDetails,
    LockError, LockOptions,
};
pub use machine::{
    DiskRecord, FileSystemRecord, KernelRecord, LimitRecord, MachineChange, MachinePart,
    MachineStateRecord, MemoryRecord, machine_changes, machine_changes_text,
};
pub use merge::{
    FinishFailure, FinishOutcome, Finished, MAX_MERGE_ATTEMPTS, MERGE_BATCH, MergeError,
    MergeFailure, MergeReport, Mismatch, Recovery, finish, merge, recover,
};
pub use outputs::{OUTPUTS_DIR, OutputFiles};
pub use records::{
    DeleteMarker, DeletedKey, Family, FetchDecision, FetchExplanation, FetchKind, Generation,
    GenerationKey, JournalChange, JournalEntry, JournalKey, LastCompacted, LastCompactedKey,
    LastWriter, LearnedOrder, ModuleHash, ModuleName, PathKey, PositionKey, Record, RecordKey,
    ResetMarker, SchemaKey, SchemaVersion, StepKey, StepPosition, TaskId, TaskRecord, WrittenBy,
    database_key, path_prefix,
};
pub use stamp::{MAX_COUNTER, MAX_MILLIS, ParseStampError, Stamp, StampError, StampGenerator};
pub use step::{
    AccessBits, Attribute, Attributes, Capture, Change, ChangedRead, Connection, ContentHash,
    Difference, DirEntry, EntryKind, FieldChange, FileMeta, Listing, MAX_LISTED_NAMES,
    NotCachedReason, Observation, OutputKind, Owner, PERMISSION_BITS, PathState, PathType,
    ProgramPath, RecordedOutput, RestorableOutput, RunReason, SpecialKind, StepExit, StepRecord,
    StepSpecRecord, Times, changed_reads_head, connections_text, permission_bits, run_millis,
    system_call_numbers, time_text, unknown_calls_head,
};
pub use store::{
    DATABASE_DIR, EntryCounts, Inventory, RawValue, SCHEMA_VERSION, STALL_THRESHOLD, Store,
    StoreError, Txn,
};
