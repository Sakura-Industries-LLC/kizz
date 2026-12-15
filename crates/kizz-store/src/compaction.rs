// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The compaction check of the canonical database, after a merge and still under
//! `kizz.lock`.
//!
//! Kizz does not compact at every merge: step keys are BLAKE3 hashes, so any
//! compaction rewrites nearly the whole database, and live clones keep the old
//! tables alive through their own links. It compacts when the top-level (L0) table
//! count exceeds [`COMPACT_TABLE_LIMIT`], or when more than [`COMPACT_INTERVAL`] has
//! passed since `meta/last-compacted`. A missing stamp is overdue, and a stamp in the
//! future is due; [`compaction_due`] is a pure function, and its arithmetic is
//! checked, because kizz never panics.
//!
//! [`Store::compact`](crate::Store::compact) writes `meta/last-compacted` first and
//! then compacts the whole key range down to the last level, with the memory table
//! flushed, so its own write is compacted in.
//! [`Store::compact_if_due`](crate::Store::compact_if_due) is the check of the merge
//! path.

use std::time::Duration;

/// The top-level (L0) table count above which the compaction check compacts.
pub const COMPACT_TABLE_LIMIT: usize = 8;

/// The time after `meta/last-compacted` after which the compaction check compacts:
/// 6 hours.
pub const COMPACT_INTERVAL: Duration = Duration::from_hours(6);

/// Whether the canonical database is due for a compaction: when `level0_tables`
/// exceeds [`COMPACT_TABLE_LIMIT`], when `last_compacted` is missing or later than
/// `now`, or when more than [`COMPACT_INTERVAL`] has passed from `last_compacted` to
/// `now`. Times are Unix milliseconds. It never panics, for any inputs.
#[must_use]
pub fn compaction_due(
    level0_tables: usize,
    last_compacted: Option<u64>,
    now: u64,
) -> bool {
    if level0_tables > COMPACT_TABLE_LIMIT {
        return true;
    }
    let Some(last_compacted) = last_compacted else {
        return true;
    };
    let interval = u64::try_from(COMPACT_INTERVAL.as_millis()).unwrap_or(u64::MAX);
    now.checked_sub(last_compacted)
        .is_none_or(|elapsed| elapsed > interval)
}

/// The table counts and the size on disk of a database, before or after a
/// compaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableCounts {
    /// The tables of the top level, L0.
    pub level0: usize,
    /// The tables of every level.
    pub total: usize,
    /// The bytes of every file in the database directory.
    pub disk_bytes: u64,
}

/// What a compaction did: the tables and sizes before and after, and how long it
/// took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    /// Before the compaction.
    pub before: TableCounts,
    /// After the compaction.
    pub after: TableCounts,
    /// The time from the write of `meta/last-compacted` to the end of the
    /// compaction.
    pub elapsed: Duration,
}

/// What the compaction check of the merge path did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionCheck {
    /// The compaction, when the check found one due.
    pub compaction: Option<CompactionReport>,
    /// The markers removed, because the caller said that no clone exists; 0 when it
    /// did not.
    pub markers_pruned: usize,
}

/// Unit tests of the check.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::*;

    /// One minute, in milliseconds.
    const MINUTE: u64 = 60_000;

    /// The interval, in milliseconds.
    const INTERVAL: u64 = 6 * 60 * MINUTE;

    #[test]
    fn a_missing_stamp_is_due() {
        assert!(compaction_due(0, None, 1_000_000));
    }

    #[test]
    fn a_future_stamp_is_due() {
        assert!(compaction_due(0, Some(1_000_001), 1_000_000));
        assert!(compaction_due(0, Some(u64::MAX), 0));
    }

    #[test]
    fn an_age_over_the_interval_is_due_and_the_interval_itself_is_not() {
        let now = 100 * INTERVAL;
        assert!(compaction_due(0, Some(now - INTERVAL - 1), now));
        assert!(!compaction_due(0, Some(now - INTERVAL), now));
    }

    #[test]
    fn a_count_over_the_limit_is_due() {
        let now = 100 * INTERVAL;
        assert!(compaction_due(
            COMPACT_TABLE_LIMIT + 1,
            Some(now - MINUTE),
            now
        ));
    }

    #[test]
    fn a_count_at_the_limit_with_a_recent_stamp_is_not_due() {
        let now = 100 * INTERVAL;
        assert!(!compaction_due(
            COMPACT_TABLE_LIMIT,
            Some(now - MINUTE),
            now
        ));
    }

    #[test]
    fn extreme_inputs_never_panic() {
        let values = [0, 1, MINUTE, INTERVAL, u64::MAX - 1, u64::MAX];
        for tables in [0, COMPACT_TABLE_LIMIT, usize::MAX] {
            for &last in &values {
                for &now in &values {
                    let _ = compaction_due(tables, Some(last), now);
                    let _ = compaction_due(tables, None, now);
                }
            }
        }
        assert!(compaction_due(0, Some(0), u64::MAX));
        assert!(!compaction_due(0, Some(u64::MAX), u64::MAX));
    }
}
