// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The merge of a cache clone into the canonical database.
//!
//! [`merge`] runs under `kizz.lock`. It first checks that the clone belongs to the
//! canonical database: the same schema version, the same cache identity and the
//! same generation; a clone that differs in any of them is
//! [`MergeError::Permanent`] and changes nothing, because a `kizz cache reset --all`
//! or another kizz made the database it came from.
//!
//! Then it applies the clone's journal, key by key. The clone's side of a key is its
//! value with the value's stamp, or, for a delete, the stamp of the delete. The
//! canonical side is the newest of the stamp of its value and of the markers that
//! apply to the key, by the rule of [`Txn::marker_for`](crate::Txn::marker_for): the
//! key's own delete marker, read for each key, and the reset markers, which the
//! merge reads once before the first entry, since none can be written while it
//! holds `kizz.lock`. The owners of a step record are read from the clone's value,
//! and only when a reset marker exists, so a record that a path reset covers is
//! dropped. The larger stamp wins, by byte order:
//!
//! * a winning write replaces the canonical value whole, with the clone's stamp, and
//!   removes the key's delete marker;
//! * a winning delete removes the canonical value and leaves a delete marker with the
//!   stamp of the clone's delete;
//! * a losing entry changes nothing, and is dropped;
//! * an entry whose stamp equals the canonical side's is skipped: it was applied already.
//!
//! A record is never spliced: a step record wins or loses whole, with its counters
//! and owners. The journal is applied in transactions of at most [`MERGE_BATCH`]
//! entries; because an applied entry is skipped when it is applied again, the
//! result does not depend on where an earlier attempt stopped. The canonical
//! database gets no `journal/` key. Every failure other than a mismatch is
//! [`MergeError::Temporary`]: the clone is kept for a later attempt.
//!
//! [`finish`] ends a clone under `kizz.lock`, for its owner and for a recoverer: it
//! counts the attempt in the clone's `merge-attempts` file first, opens the clone's
//! database without ever creating one ([`Store::open_existing_clone`]), merges,
//! syncs the canonical database to disk, and only then deletes the clone. It
//! returns a [`FinishOutcome`]:
//!
//! * merged, and the clone deleted;
//! * dropped for a permanent reason, at the first attempt: a [`Mismatch`] of the merge,
//!   or the same reasons found when the clone is opened (another schema version, another
//!   identity or none, or no schema version at all, since a clone's database is never
//!   created by opening it); the clone is deleted;
//! * left for a later attempt with its reason, when the failure may be temporary: a
//!   [`MergeError::Temporary`], a sync of the canonical database that fails, or a clone
//!   that cannot be opened at all (a missing or damaged database);
//! * given up, and the clone deleted, when such a failure is its [`MAX_MERGE_ATTEMPTS`]th
//!   attempt, or when a clone's count is already that many.
//!
//! [`recover`] finishes every orphan and deletes the `.tmp` directories unread; a
//! live clone is never touched.

use std::path::{Path, PathBuf};

use crate::{
    clone::{CloneError, Discarded, HeldClone, discard_building, orphans},
    identity::{CacheIdentity, IdentityKey},
    lock::LockDetails,
    records::{Family, Generation, GenerationKey, JournalChange, SchemaKey, SchemaVersion},
    stamp::Stamp,
    store::{SCHEMA_VERSION, Store, StoreError},
};

/// How many attempts to merge a clone are made before a failure that may be
/// temporary deletes it.
pub const MAX_MERGE_ATTEMPTS: u32 = 3;

/// The most journal entries that one transaction of a merge applies. Larger
/// transactions were measured against 256 with a temporary timing probe, on a
/// merge of 100,100 entries: 4,096 entries were no faster, and 65,536 and
/// 1,048,576 entries were slower. A large write set costs more to commit than
/// the commits it saves, which take no sync each.
pub const MERGE_BATCH: usize = 256;

/// What a merge did with the clone's journal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// The journal entries of the clone.
    pub entries: usize,
    /// The entries that won and changed the canonical database.
    pub applied: usize,
    /// The entries whose stamp equals the canonical side's, which were applied
    /// already, and the entries of a family that is never merged.
    pub skipped: usize,
    /// The entries that lost to a newer canonical value or marker.
    pub dropped: usize,
}

/// Why a clone can never be merged into the canonical database.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Mismatch {
    /// The schema versions differ, or one database has none.
    #[error(
        "the clone has schema version {}, the cache {}",
        version_text(*clone),
        version_text(*canonical)
    )]
    SchemaVersion {
        /// The clone's version.
        clone: Option<u32>,
        /// The canonical database's version.
        canonical: Option<u32>,
    },
    /// The cache identities differ, or one database has none.
    #[error("the clone belongs to another machine or user than the cache")]
    Identity,
    /// The generations differ, or one database has none: the canonical database was
    /// wiped and created again since the clone was taken.
    #[error("the cache was wiped since the clone was taken")]
    Generation,
}

/// The text of a schema version that may be missing.
fn version_text(version: Option<u32>) -> String {
    version.map_or_else(|| "none".to_owned(), |version| version.to_string())
}

/// Why a merge failed.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    /// The clone cannot ever be merged (D16); the canonical database is unchanged.
    #[error("the clone cannot be merged: {0}")]
    Permanent(Mismatch),
    /// The merge failed, perhaps only for now (D17): the clone is kept for another
    /// attempt. The transactions committed before the failure stay applied.
    #[error("the merge failed")]
    Temporary(#[source] MergeFailure),
}

/// The cause of a [`MergeError::Temporary`].
#[derive(Debug, thiserror::Error)]
pub enum MergeFailure {
    /// A read or a commit of either database failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The test switch stopped the merge after the journal entries it allowed were
    /// applied and committed, as a failure part way would; only builds with
    /// `debug_assertions` stop on purpose.
    #[error("stopped on purpose after {applied} applied journal entries")]
    Stopped {
        /// The journal entries applied and committed before the stop.
        applied: usize,
    },
}

impl MergeError {
    /// Whether the clone can never be merged, so it is deleted.
    #[must_use]
    pub const fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent(_))
    }
}

impl From<StoreError> for MergeError {
    fn from(error: StoreError) -> Self {
        Self::Temporary(MergeFailure::Store(error))
    }
}

/// The schema version, the identity and the generation of a database, each when it
/// has one.
type Facts = (Option<u32>, Option<CacheIdentity>, Option<Stamp>);

/// The schema version, the identity and the generation of `store`.
fn facts(store: &Store) -> Result<Facts, StoreError> {
    let txn = store.read()?;
    let version = txn
        .get::<SchemaVersion>(&SchemaKey)?
        .map(|schema| schema.version);
    let identity = txn.get::<CacheIdentity>(&IdentityKey)?;
    let generation = txn
        .get::<Generation>(&GenerationKey)?
        .map(|generation| generation.stamp);
    Ok((version, identity, generation))
}

/// Checks that `clone` was taken of `canonical`: the same schema version, identity
/// and generation, each present.
fn check(
    clone: &Store,
    canonical: &Store,
) -> Result<(), MergeError> {
    let (clone_version, clone_identity, clone_generation) = facts(clone)?;
    let (version, identity, generation) = facts(canonical)?;
    if clone_version.is_none() || clone_version != version {
        return Err(MergeError::Permanent(Mismatch::SchemaVersion {
            clone: clone_version,
            canonical: version,
        }));
    }
    if clone_identity.is_none() || clone_identity != identity {
        return Err(MergeError::Permanent(Mismatch::Identity));
    }
    if clone_generation.is_none() || clone_generation != generation {
        return Err(MergeError::Permanent(Mismatch::Generation));
    }
    Ok(())
}

/// Merges the journal of `clone`, a store opened on a clone's database, into
/// `canonical`, the canonical database, which the caller holds `kizz.lock` for, and
/// reports what it did with each journal entry (see the module documentation).
///
/// # Errors
///
/// [`MergeError::Permanent`] when the clone has another schema version, identity or
/// generation than the canonical database, before anything is changed;
/// [`MergeError::Temporary`] with its cause for any other failure, after which the
/// transactions already committed stay applied and a later merge finishes the work;
/// its cause is [`MergeFailure::Stopped`] when the test switch stopped it.
pub fn merge(
    clone: &Store,
    canonical: &Store,
) -> Result<MergeReport, MergeError> {
    check(clone, canonical)?;
    let journal = clone.journal()?;
    let mut report = MergeReport {
        entries: journal.len(),
        ..MergeReport::default()
    };
    let stop_after = hooks::stop_after();
    let source = clone.read()?;
    let mut txn = canonical.write()?;
    // Read once for the whole merge: a reset marker is written only under
    // `kizz.lock`, which the caller holds until the merge ends, so the list cannot
    // change while the journal is applied. A stopped merge reads it again.
    let resets = txn.reset_markers()?;
    let mut in_txn = 0_usize;
    for (key, stamp, entry) in &journal {
        if stop_after.is_some_and(|after| report.applied >= after) {
            txn.commit()?;
            return Err(MergeError::Temporary(MergeFailure::Stopped {
                applied: report.applied,
            }));
        }
        if in_txn >= MERGE_BATCH {
            txn.commit()?;
            txn = canonical.write()?;
            in_txn = 0;
        }
        in_txn = in_txn.saturating_add(1);
        if !Family::of_key(key).is_some_and(is_merged_family) {
            report.skipped = report.skipped.saturating_add(1);
            continue;
        }
        // The clone's side: its value, or the delete with its stamp. A written key
        // whose value is gone counts as deleted at the journal's stamp.
        let value = match entry.change {
            JournalChange::Written => source.get_raw(key)?,
            JournalChange::Deleted => None,
        };
        let clone_stamp = value.as_ref().map_or(*stamp, |value| value.stamp);
        let current = txn.get_raw(key)?.map(|current| current.stamp);
        let marker = txn.marker_with(
            key,
            value.as_ref().map(|value| value.record.as_slice()),
            &resets,
        )?;
        match current.max(marker) {
            Some(newest) if newest == clone_stamp => {
                report.skipped = report.skipped.saturating_add(1);
            },
            Some(newest) if newest > clone_stamp => {
                report.dropped = report.dropped.saturating_add(1);
            },
            _ => {
                match &value {
                    Some(value) => txn.put_raw(key, value)?,
                    None => txn.delete_raw(key, clone_stamp)?,
                }
                report.applied = report.applied.saturating_add(1);
            },
        }
    }
    txn.commit()?;
    Ok(report)
}

/// Whether the merge applies journal entries of `family`: every family that holds
/// records of a build, and none of `meta/`, the journal or the markers.
const fn is_merged_family(family: Family) -> bool {
    !matches!(
        family,
        Family::Meta | Family::Journal | Family::Deleted | Family::Reset
    )
}

/// Why an attempt to finish a clone failed, perhaps only for now (D17): the clone is
/// kept for another attempt until it has had [`MAX_MERGE_ATTEMPTS`].
#[derive(Debug, thiserror::Error)]
pub enum FinishFailure {
    /// The clone's database cannot be opened at all: it is missing or damaged.
    #[error("cannot open the clone's database")]
    Open(#[source] StoreError),
    /// The merge failed part way.
    #[error(transparent)]
    Merge(MergeFailure),
    /// The canonical database could not be synced to disk after the merge.
    #[error("cannot sync the cache database after the merge")]
    Sync(#[source] StoreError),
    /// The clone's attempt count could not be written, so the attempt was not made.
    #[error("cannot count the merge attempt")]
    Count(#[source] CloneError),
    /// The test switch stopped the finish after the merge and the sync, before the
    /// clone was deleted, as if the process had ended there; only builds with
    /// `debug_assertions` stop on purpose.
    #[error("stopped on purpose before the clone was deleted")]
    Stopped,
}

/// What [`finish`] did with a clone.
#[derive(Debug)]
pub enum FinishOutcome {
    /// The clone was merged; it is deleted.
    Merged(MergeReport),
    /// The clone can never be merged (D16); it is deleted at the first attempt.
    Dropped(Mismatch),
    /// The attempt failed, perhaps only for now (D17); the clone is kept with its
    /// count for a later attempt.
    Left {
        /// The attempts counted so far, this one included when it was counted.
        attempts: u32,
        /// Why the attempt failed.
        reason: FinishFailure,
    },
    /// The clone had its [`MAX_MERGE_ATTEMPTS`]; it is deleted without a merge (D17).
    GaveUp {
        /// The attempts counted.
        attempts: u32,
        /// Why the last attempt failed; `None` when the count was already used up,
        /// so no attempt was made.
        reason: Option<FinishFailure>,
    },
}

/// The result of [`finish`] for one clone.
#[derive(Debug)]
pub struct Finished {
    /// The clone's directory.
    pub dir: PathBuf,
    /// The details of the run that made the clone, if its `holder` file holds them.
    pub holder: Option<LockDetails>,
    /// What happened.
    pub outcome: FinishOutcome,
    /// Set when the outcome deletes the clone and the deletion failed: the clone is
    /// still there, and a later attempt finds it again.
    pub delete_error: Option<CloneError>,
}

/// Why one attempt to finish a clone failed.
enum Failed {
    /// The clone can never be merged.
    Permanent(Mismatch),
    /// The failure may be temporary.
    Temporary(FinishFailure),
}

/// The permanent reason of an error that opening a clone's database gave, if it is
/// one: another schema version, none, or another identity or none. Every other
/// error, a missing or damaged database included, may be temporary.
fn open_mismatch(error: &StoreError) -> Option<Mismatch> {
    match error {
        StoreError::SchemaMismatch { found, .. } => {
            Some(Mismatch::SchemaVersion {
                clone: Some(*found),
                canonical: Some(SCHEMA_VERSION),
            })
        },
        StoreError::SchemaMissing { .. } => {
            Some(Mismatch::SchemaVersion {
                clone: None,
                canonical: Some(SCHEMA_VERSION),
            })
        },
        StoreError::IdentityMismatch { .. } | StoreError::IdentityMissing { .. } => {
            Some(Mismatch::Identity)
        },
        _ => None,
    }
}

/// Opens the clone's database, merges it into `canonical`, closes it, and syncs
/// `canonical` to disk.
fn attempt(
    clone: &HeldClone,
    canonical: &Store,
) -> Result<MergeReport, Failed> {
    let store = Store::open_existing_clone(canonical.cache_dir(), &clone.database_dir()).map_err(
        |error| {
            open_mismatch(&error).map_or_else(
                || Failed::Temporary(FinishFailure::Open(error)),
                Failed::Permanent,
            )
        },
    )?;
    let merged = merge(&store, canonical);
    // The clone is deleted or kept whatever its close reports: every commit of the
    // merge went to the canonical database.
    let _closed: Result<(), StoreError> = store.close();
    let report = merged.map_err(|error| {
        match error {
            MergeError::Permanent(mismatch) => Failed::Permanent(mismatch),
            MergeError::Temporary(failure) => Failed::Temporary(FinishFailure::Merge(failure)),
        }
    })?;
    canonical
        .sync()
        .map_err(|error| Failed::Temporary(FinishFailure::Sync(error)))?;
    Ok(report)
}

/// Finishes `clone`, the run's own clone or an orphan, into `canonical`, the
/// canonical database, which the caller holds `kizz.lock` for (D12, D16, D17).
///
/// It counts the attempt in the clone's `merge-attempts` file first (Q19): a clone
/// whose count is already [`MAX_MERGE_ATTEMPTS`] is deleted without a merge. Then it
/// opens the clone's database, without ever creating one, merges it, syncs the canonical
/// database to disk, and only then deletes the clone. A permanent failure deletes
/// the clone at once; a failure that may be temporary keeps it, with its count,
/// unless this was its last attempt. A clone that is kept is released, so the next
/// holder of `kizz.lock` finds it as an orphan. The module documentation lists the
/// outcomes.
pub fn finish(
    clone: impl Into<HeldClone>,
    canonical: &Store,
) -> Finished {
    let clone = clone.into();
    let dir = clone.dir.clone();
    let holder = clone.holder();
    let counted = clone.merge_attempts();
    let finished = |outcome, delete_error| {
        Finished {
            dir: dir.clone(),
            holder: holder.clone(),
            outcome,
            delete_error,
        }
    };
    if counted >= MAX_MERGE_ATTEMPTS {
        let deleted = clone.delete().err();
        return finished(
            FinishOutcome::GaveUp {
                attempts: counted,
                reason: None,
            },
            deleted,
        );
    }
    let attempts = counted.saturating_add(1);
    if let Err(error) = clone.record_merge_attempts(attempts) {
        return finished(
            FinishOutcome::Left {
                attempts: counted,
                reason: FinishFailure::Count(error),
            },
            None,
        );
    }
    match attempt(&clone, canonical) {
        Ok(_) if hooks::stop_before_deletion() => {
            finished(
                FinishOutcome::Left {
                    attempts,
                    reason: FinishFailure::Stopped,
                },
                None,
            )
        },
        Ok(report) => finished(FinishOutcome::Merged(report), clone.delete().err()),
        Err(Failed::Permanent(mismatch)) => {
            finished(FinishOutcome::Dropped(mismatch), clone.delete().err())
        },
        Err(Failed::Temporary(reason)) if attempts >= MAX_MERGE_ATTEMPTS => {
            finished(
                FinishOutcome::GaveUp {
                    attempts,
                    reason: Some(reason),
                },
                clone.delete().err(),
            )
        },
        Err(Failed::Temporary(reason)) => finished(FinishOutcome::Left { attempts, reason }, None),
    }
}

/// What [`recover`] did.
#[derive(Debug, Default)]
pub struct Recovery {
    /// One result for each orphaned clone, in the order of their names.
    pub clones: Vec<Finished>,
    /// The `.tmp` directories deleted unread, and those that could not be deleted.
    pub building: Discarded,
}

/// Recovers the cache in `cache_dir` into `canonical`, its canonical database, which
/// the caller holds `kizz.lock` for (D1, D19): every clone that no process holds is
/// finished as [`finish`] does, and every `.tmp` directory is deleted unread. A live
/// clone is never touched.
///
/// # Errors
///
/// As for [`orphans`], before any clone is finished.
pub fn recover(
    cache_dir: &Path,
    canonical: &Store,
) -> Result<Recovery, CloneError> {
    let found = orphans(cache_dir)?;
    let building = discard_building(found.building);
    let clones = found
        .clones
        .into_iter()
        .map(|clone| finish(clone, canonical))
        .collect();
    Ok(Recovery { clones, building })
}

/// The switches that let tests stop a merge part way, or a finish before it deletes
/// the clone.
#[cfg(debug_assertions)]
mod hooks {
    use std::cell::Cell;

    thread_local! {
        /// How many journal entries the next merges on this thread may apply before
        /// they stop.
        pub(super) static STOP_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
        /// Whether the next finishes on this thread stop before they delete the clone.
        pub(super) static STOP_BEFORE_DELETION: Cell<bool> = const { Cell::new(false) };
    }

    /// How many journal entries a merge on this thread may apply before it stops,
    /// if a test set it.
    pub(super) fn stop_after() -> Option<usize> {
        STOP_AFTER.with(Cell::get)
    }

    /// Whether a finish on this thread stops before it deletes the clone.
    pub(super) fn stop_before_deletion() -> bool {
        STOP_BEFORE_DELETION.with(Cell::get)
    }
}

/// A release build cannot stop a merge on purpose.
#[cfg(not(debug_assertions))]
mod hooks {
    /// Never set in a release build.
    pub(super) const fn stop_after() -> Option<usize> {
        None
    }

    /// Never set in a release build.
    pub(super) const fn stop_before_deletion() -> bool {
        false
    }
}

/// In builds with `debug_assertions`, which tests use and release builds lack: stops
/// merges on the calling thread part way, as a failure would, so tests can check
/// that a later merge finishes the work.
#[cfg(debug_assertions)]
pub mod testing {
    /// Makes every later merge on the calling thread stop, with
    /// [`MergeFailure::Stopped`](super::MergeFailure::Stopped), once it has applied
    /// `entries` journal entries, after committing them; `None` lets merges finish
    /// again.
    pub fn stop_after_entries(entries: Option<usize>) {
        super::hooks::STOP_AFTER.with(|cell| cell.set(entries));
    }

    /// Makes every later finish on the calling thread stop after its merge and the
    /// sync, before it deletes the clone, as if the process had ended there, with
    /// [`FinishFailure::Stopped`](super::FinishFailure::Stopped); `false` lets
    /// finishes delete again.
    pub fn stop_before_deletion(stop: bool) {
        super::hooks::STOP_BEFORE_DELETION.with(|cell| cell.set(stop));
    }
}
