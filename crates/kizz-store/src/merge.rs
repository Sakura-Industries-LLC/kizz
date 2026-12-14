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
//! apply to the key ([`Txn::marker_for`](crate::Txn::marker_for)), which reads the
//! owners of a step record from the clone's value, so a record that a path reset
//! covers is dropped. The larger stamp wins, by byte order:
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

use crate::{
    identity::{CacheIdentity, IdentityKey},
    records::{Family, Generation, GenerationKey, JournalChange, SchemaKey, SchemaVersion},
    stamp::Stamp,
    store::{Store, StoreError},
};

/// The most journal entries that one transaction of a merge applies.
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
        let marker = txn.marker_for(key, value.as_ref().map(|value| value.record.as_slice()))?;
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

/// The switch that lets tests stop a merge part way.
#[cfg(debug_assertions)]
mod hooks {
    use std::cell::Cell;

    thread_local! {
        /// How many journal entries the next merges on this thread may apply before
        /// they stop.
        pub(super) static STOP_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// How many journal entries a merge on this thread may apply before it stops,
    /// if a test set it.
    pub(super) fn stop_after() -> Option<usize> {
        STOP_AFTER.with(Cell::get)
    }
}

/// A release build cannot stop a merge on purpose.
#[cfg(not(debug_assertions))]
mod hooks {
    /// Never set in a release build.
    pub(super) const fn stop_after() -> Option<usize> {
        None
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
}
