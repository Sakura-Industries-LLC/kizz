// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The merge of cache clones into the canonical database, in temporary caches: keys
//! of two clones, the same step key in two clones in either order, hits, deletes,
//! reset and delete markers, merging again and after a stop part way, and clones of
//! another schema version, identity or generation; and finishing a clone: merged and
//! deleted, kept after a temporary failure until its third attempt, deleted at once
//! after a permanent one, never given a new database, and merged again without
//! change when it was left after its merge.
//!
//! The clones are made with the copy method, which runs on every file system.

#![allow(
    clippy::disallowed_macros,
    clippy::unwrap_used,
    reason = "test code: the helpers that the tests share unwrap and assert"
)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use kizz_store::{
    BuildId, CacheClone, CacheIdentity, Capture, CloneMethod, ContentHash, DATABASE_DIR,
    DeleteMarker, DeletedKey, FinishFailure, FinishOutcome, Generation, GenerationKey, IdentityKey,
    JournalEntry, LastWriter, LockDetails, MAX_MERGE_ATTEMPTS, MERGE_ATTEMPTS_FILE, MERGE_BATCH,
    MachineStateRecord, MergeError, MergeFailure, MergeReport, Mismatch, OrphanClone, PathKey,
    ProgramPath, RawValue, RecordedOutput, ResetMarker, RunReason, SCHEMA_VERSION, SchemaKey,
    SchemaVersion, Stamp, StepExit, StepKey, StepRecord, StepSpecRecord, Store, StoreError, TaskId,
    WrittenBy, create_clone_with, database_key, finish, merge,
    merge::testing::{stop_after_entries, stop_before_deletion},
    orphans,
};

/// The holder details of the clones.
fn details() -> LockDetails {
    LockDetails {
        pid: 7,
        user: "tester".to_owned(),
        host: "host".to_owned(),
        working_directory: "/w".to_owned(),
        command_line: vec!["kizz".to_owned(), "build".to_owned()],
        start_time_nanos: 1,
    }
}

/// A new cache in `dir`, whose canonical database holds `seed`'s writes.
fn cache(
    dir: &Path,
    seed: impl FnOnce(&Store),
) -> PathBuf {
    let cache = dir.join("cache");
    let store = Store::open(&cache).unwrap();
    seed(&store);
    store.close().unwrap();
    cache
}

/// A clone of the canonical database of `cache`, with a store opened on it that
/// journals. The canonical store must be closed.
fn take_clone(cache: &Path) -> (CacheClone, Store) {
    let clone = create_clone_with(cache, &details(), CloneMethod::Copy).unwrap();
    let store = Store::open_clone(cache, &clone.database_dir()).unwrap();
    (clone, store)
}

/// A task in `<dir>/kizz.md`.
fn task(dir: &str) -> TaskId {
    TaskId {
        file: PathBuf::from(dir).join("kizz.md"),
        index: 0,
    }
}

/// The key of the last writer of `/w/<n>`.
fn writer_key(n: usize) -> PathKey {
    PathKey(PathBuf::from(format!("/w/{n}")))
}

/// A last writer whose time is `value`.
fn writer(value: u64) -> LastWriter {
    LastWriter {
        task: task("/w"),
        by: WrittenBy::Program,
        build: BuildId::from_millis(1),
        written_at_nanos: value,
    }
}

/// Writes the last writers of `keys` with `value`, in one transaction, with the
/// stamp `stamp` or a new one.
fn put_writers(
    store: &Store,
    keys: impl IntoIterator<Item = usize>,
    value: u64,
    stamp: Option<Stamp>,
) {
    let mut txn = store.write().unwrap();
    for n in keys {
        match stamp {
            Some(stamp) => txn.put_stamped(&writer_key(n), &writer(value), stamp),
            None => txn.put(&writer_key(n), &writer(value)),
        }
        .unwrap();
    }
    txn.commit().unwrap();
}

/// The last writer of `/w/<n>` in `store` with its stamp, if there is one.
fn get_writer(
    store: &Store,
    n: usize,
) -> Option<(Stamp, LastWriter)> {
    store
        .read()
        .unwrap()
        .get_stamped::<LastWriter>(&writer_key(n))
        .unwrap()
}

/// A step record owned by the task of `owner`, with `n` in its counters, that ran
/// and finished at `finished` and was last hit at `hit`.
fn step(
    owner: &str,
    n: u64,
    finished: Stamp,
    hit: Option<Stamp>,
) -> StepRecord {
    StepRecord {
        spec: StepSpecRecord {
            program_hash: ContentHash([1; 32]),
            cwd: PathBuf::from(owner),
            argv: vec!["tool".to_owned(), n.to_string()],
            env: BTreeMap::new(),
            stdin: None,
            capture: Capture::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            ignore: Vec::new(),
            track: Vec::new(),
            timestamps: false,
            expect: None,
            occurrence: 0,
            machine: Vec::new(),
            stdin_bytes: None,
            stdin_file: None,
            inline_shell_reason: None,
        },
        program: Some(ProgramPath(PathBuf::from("/bin/tool"))),
        observations: Vec::new(),
        ignored: 0,
        exit: StepExit::Exited { code: 0 },
        output: RecordedOutput::Split {
            stdout: Vec::new(),
            stderr: Vec::new(),
        },
        duration_nanos: n,
        run_started: n,
        reason: RunReason::NeverRun,
        recorded_at_nanos: n,
        failure: None,
        not_cached: None,
        owners: [task(owner)].into(),
        unknown_system_calls: Vec::new(),
        connections: Vec::new(),
        machine: MachineStateRecord::default(),
        rewritten: Vec::new(),
        outputs: None,
        run_finished: finished,
        last_hit: hit,
        total_runs: n,
        cumulative_run_time: n,
        total_hits: n,
        lookups: None,
        refused_sockets: None,
    }
}

/// Writes `record` at `key` in `store`, with the record's own stamp.
fn put_step(
    store: &Store,
    key: &StepKey,
    record: &StepRecord,
) {
    let mut txn = store.write().unwrap();
    txn.put(key, record).unwrap();
    txn.commit().unwrap();
}

/// The step record at `key` in `store` with its stamp, if there is one.
fn get_step(
    store: &Store,
    key: &StepKey,
) -> Option<(Stamp, StepRecord)> {
    store
        .read()
        .unwrap()
        .get_stamped::<StepRecord>(key)
        .unwrap()
}

/// The stored value and delete marker of every full database key of `keys`, in
/// `store`.
fn snapshot(
    store: &Store,
    keys: &[Vec<u8>],
) -> Vec<(Option<RawValue>, Option<Stamp>)> {
    let txn = store.read().unwrap();
    keys.iter()
        .map(|key| {
            let marker = txn
                .get_stamped::<DeleteMarker>(&DeletedKey(key.clone()))
                .unwrap()
                .map(|(stamp, DeleteMarker)| stamp);
            (txn.get_raw(key).unwrap(), marker)
        })
        .collect()
}

/// Asserts that `store` holds no `journal/` key.
fn assert_no_journal(store: &Store) {
    let journal = store.read().unwrap().scan::<JournalEntry>(&[]).unwrap();
    assert_eq!(journal.len(), 0, "{journal:?}");
}

/// Two clones that wrote different keys, more than one transaction's worth in one
/// of them: after both merge, in either order, the canonical store has both sets.
#[test]
fn the_keys_of_two_clones_all_arrive_in_either_order() {
    let many = MERGE_BATCH.saturating_add(10);
    for first_a in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), |store| put_writers(store, [0], 1, None));
        let (clone_a, store_a) = take_clone(&cache);
        let (clone_b, store_b) = take_clone(&cache);
        put_writers(&store_a, 1..=many, 2, None);
        put_writers(&store_b, [1_000, 1_001], 3, None);
        let canonical = Store::open(&cache).unwrap();
        let (first, second) = if first_a {
            (&store_a, &store_b)
        } else {
            (&store_b, &store_a)
        };
        merge(first, &canonical).unwrap();
        merge(second, &canonical).unwrap();
        assert_eq!(merge(&store_a, &canonical).unwrap(), MergeReport {
            entries: many,
            applied: 0,
            skipped: many,
            dropped: 0,
        });
        for n in 1..=many {
            assert_eq!(get_writer(&canonical, n).unwrap().1, writer(2));
        }
        for n in [1_000, 1_001] {
            assert_eq!(get_writer(&canonical, n).unwrap().1, writer(3));
        }
        assert_eq!(get_writer(&canonical, 0).unwrap().1, writer(1));
        assert_no_journal(&canonical);
        store_a.close().unwrap();
        store_b.close().unwrap();
        canonical.close().unwrap();
        clone_a.delete().unwrap();
        clone_b.delete().unwrap();
    }
}

/// Two clones that wrote the same step key: the record with the later stamp is in
/// the canonical store, whole, with its own counters and owners, whichever merges
/// first. A hit in one clone, a later `last_hit`, wins over an older execution of
/// the same key in the other.
#[test]
fn the_later_step_record_wins_whole_in_either_order() {
    let key = StepKey([5; 32]);
    let older = step("/w/a", 1, Stamp::from_millis(10), None);
    let newer = step("/w/b", 2, Stamp::from_millis(20), None);
    let hit = step(
        "/w/c",
        3,
        Stamp::from_millis(5),
        Some(Stamp::from_millis(30)),
    );
    for (one, other, winner) in [(&older, &newer, &newer), (&newer, &hit, &hit)] {
        for one_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path(), |_| {});
            let (clone_one, store_one) = take_clone(&cache);
            let (clone_other, store_other) = take_clone(&cache);
            put_step(&store_one, &key, one);
            put_step(&store_other, &key, other);
            let canonical = Store::open(&cache).unwrap();
            let (first, second) = if one_first {
                (&store_one, &store_other)
            } else {
                (&store_other, &store_one)
            };
            let first_report = merge(first, &canonical).unwrap();
            let second_report = merge(second, &canonical).unwrap();
            assert_eq!(first_report.applied, 1);
            let winner_second = std::ptr::eq(if one_first { other } else { one }, winner);
            assert_eq!(second_report.applied, usize::from(winner_second));
            assert_eq!(second_report.dropped, usize::from(!winner_second));
            let (stamp, record) = get_step(&canonical, &key).unwrap();
            assert_eq!(&record, winner);
            assert_eq!(stamp, winner.stamp());
            assert_no_journal(&canonical);
            store_one.close().unwrap();
            store_other.close().unwrap();
            canonical.close().unwrap();
            clone_one.delete().unwrap();
            clone_other.delete().unwrap();
        }
    }
}

/// A key deleted in the clone after the canonical value was written is deleted, and
/// leaves a delete marker with the stamp of the clone's delete; a key deleted in the
/// clone before a newer canonical write stays.
#[test]
fn a_delete_wins_only_over_an_older_canonical_value() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(dir.path(), |store| put_writers(store, [1, 2], 1, None));
    let (clone, store) = take_clone(&cache);
    let mut txn = store.write().unwrap();
    txn.delete::<LastWriter>(&writer_key(1)).unwrap();
    txn.delete::<LastWriter>(&writer_key(2)).unwrap();
    txn.commit().unwrap();
    let deleted = store.journal().unwrap();
    let canonical = Store::open(&cache).unwrap();
    // Written after the clone's deletes, so newer.
    put_writers(&canonical, [2], 9, None);

    assert_eq!(merge(&store, &canonical).unwrap(), MergeReport {
        entries: 2,
        applied: 1,
        skipped: 0,
        dropped: 1,
    });
    assert_eq!(get_writer(&canonical, 1), None);
    let marker = canonical
        .read()
        .unwrap()
        .get_stamped::<DeleteMarker>(&DeletedKey(database_key::<LastWriter>(&writer_key(1))))
        .unwrap()
        .map(|(stamp, DeleteMarker)| stamp);
    let key_one = database_key::<LastWriter>(&writer_key(1));
    assert_eq!(
        marker,
        deleted
            .iter()
            .find(|(key, ..)| *key == key_one)
            .map(|(_, stamp, _)| *stamp)
    );
    assert_eq!(get_writer(&canonical, 2).unwrap().1, writer(9));
    assert_no_journal(&canonical);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();
}

/// A clone's record under a path that was reset in the canonical store after the
/// clone was taken is dropped, a step record created in the clone included, through
/// its owners; so is one whose key `clean` removed after the clone was taken. A
/// record that no marker covers arrives.
#[test]
fn records_that_a_later_reset_or_clean_removed_are_dropped() {
    let cleaned = StepKey([1; 32]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(dir.path(), |store| {
        put_step(
            store,
            &cleaned,
            &step("/w/x", 1, Stamp::now().unwrap(), None),
        );
    });
    let (clone, store) = take_clone(&cache);
    let reset_step = StepKey([2; 32]);
    let kept_step = StepKey([3; 32]);
    put_step(
        &store,
        &reset_step,
        &step("/r/a", 2, Stamp::now().unwrap(), None),
    );
    put_step(
        &store,
        &kept_step,
        &step("/k", 3, Stamp::now().unwrap(), None),
    );
    put_step(
        &store,
        &cleaned,
        &step("/w/x", 4, Stamp::now().unwrap(), None),
    );
    let written = PathKey(PathBuf::from("/r/out"));
    let mut txn = store.write().unwrap();
    txn.put(&written, &writer(5)).unwrap();
    txn.commit().unwrap();

    let canonical = Store::open(&cache).unwrap();
    let mut txn = canonical.write().unwrap();
    txn.put(&PathKey(PathBuf::from("/r")), &ResetMarker)
        .unwrap();
    txn.delete_marked::<StepRecord>(&cleaned).unwrap();
    txn.commit().unwrap();

    assert_eq!(merge(&store, &canonical).unwrap(), MergeReport {
        entries: 4,
        applied: 1,
        skipped: 0,
        dropped: 3,
    });
    assert_eq!(get_step(&canonical, &reset_step), None);
    assert_eq!(get_step(&canonical, &cleaned), None);
    assert_eq!(
        canonical
            .read()
            .unwrap()
            .get::<LastWriter>(&written)
            .unwrap(),
        None
    );
    assert_eq!(get_step(&canonical, &kept_step).unwrap().1.total_runs, 3);
    assert_no_journal(&canonical);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();
}

/// The key of the `n`th step record that fills the first transaction of the reset
/// test: it sorts before the keys of that test's other step records.
fn filler_key(n: usize) -> StepKey {
    let mut key = [0_u8; 32];
    for (byte, value) in key.iter_mut().skip(1).zip(n.to_be_bytes()) {
        *byte = value;
    }
    StepKey(key)
}

/// The reset markers, read once at the start of the merge, still drop a covered
/// step record that lies after the first transaction: a clone that wrote more
/// than one transaction's worth of step records outside `/r`, whose keys sort
/// first in the journal, then a step record of a task under `/r`, then one of a
/// task outside it; the canonical store gets a reset marker of `/r` after them,
/// and the clone then writes another step record under `/r`, newer than the
/// marker. Only the record that the marker covers is dropped.
#[test]
fn the_reset_markers_read_once_drop_a_covered_record_in_a_later_transaction() {
    let many = MERGE_BATCH.saturating_add(10);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(dir.path(), |_| {});
    let (clone, store) = take_clone(&cache);
    let mut txn = store.write().unwrap();
    for n in 1..=many {
        txn.put(&filler_key(n), &step("/k", 5, Stamp::now().unwrap(), None))
            .unwrap();
    }
    txn.commit().unwrap();
    let covered = StepKey([0xF2; 32]);
    let outside = StepKey([0xF3; 32]);
    let newer = StepKey([0xF4; 32]);
    put_step(
        &store,
        &covered,
        &step("/r/a", 2, Stamp::now().unwrap(), None),
    );
    put_step(
        &store,
        &outside,
        &step("/k", 3, Stamp::now().unwrap(), None),
    );
    let canonical = Store::open(&cache).unwrap();
    let mut txn = canonical.write().unwrap();
    txn.put(&PathKey(PathBuf::from("/r")), &ResetMarker)
        .unwrap();
    txn.commit().unwrap();
    put_step(
        &store,
        &newer,
        &step("/r/b", 4, Stamp::now().unwrap(), None),
    );
    let covered_key = database_key::<StepRecord>(&covered);
    let position = store
        .journal()
        .unwrap()
        .iter()
        .position(|(key, ..)| *key == covered_key)
        .unwrap();
    assert!(position >= MERGE_BATCH, "{position}");

    assert_eq!(merge(&store, &canonical).unwrap(), MergeReport {
        entries: many.saturating_add(3),
        applied: many.saturating_add(2),
        skipped: 0,
        dropped: 1,
    });
    assert_eq!(get_step(&canonical, &covered), None);
    assert_eq!(get_step(&canonical, &outside).unwrap().1.total_runs, 3);
    assert_eq!(get_step(&canonical, &newer).unwrap().1.total_runs, 4);
    for n in 1..=many {
        assert_eq!(
            get_step(&canonical, &filler_key(n)).unwrap().1.total_runs,
            5
        );
    }
    assert_no_journal(&canonical);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();
}

/// A merge into a canonical store with no reset marker at all applies the clone's
/// step records, and a delete marker still drops the key it marks.
#[test]
fn without_reset_markers_step_records_arrive_and_a_delete_marker_drops_its_key() {
    let cleaned = StepKey([1; 32]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(dir.path(), |store| {
        put_step(
            store,
            &cleaned,
            &step("/w/x", 1, Stamp::now().unwrap(), None),
        );
    });
    let (clone, store) = take_clone(&cache);
    let first = StepKey([2; 32]);
    let second = StepKey([3; 32]);
    let first_record = step("/r/a", 2, Stamp::now().unwrap(), None);
    let second_record = step("/k", 3, Stamp::now().unwrap(), None);
    put_step(&store, &first, &first_record);
    put_step(&store, &second, &second_record);
    put_step(
        &store,
        &cleaned,
        &step("/w/x", 4, Stamp::now().unwrap(), None),
    );
    let canonical = Store::open(&cache).unwrap();
    let mut txn = canonical.write().unwrap();
    txn.delete_marked::<StepRecord>(&cleaned).unwrap();
    txn.commit().unwrap();
    assert_eq!(
        canonical
            .read()
            .unwrap()
            .scan::<ResetMarker>(&[])
            .unwrap()
            .len(),
        0
    );

    assert_eq!(merge(&store, &canonical).unwrap(), MergeReport {
        entries: 3,
        applied: 2,
        skipped: 0,
        dropped: 1,
    });
    assert_eq!(get_step(&canonical, &first).unwrap().1, first_record);
    assert_eq!(get_step(&canonical, &second).unwrap().1, second_record);
    assert_eq!(get_step(&canonical, &cleaned), None);
    assert_no_journal(&canonical);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();
}

/// Builds the cache of the stop test in `dir`: a canonical newer value for one key,
/// and a clone that wrote five keys with given stamps, two of them deleted again.
fn stop_scenario(dir: &Path) -> (PathBuf, CacheClone, Store) {
    let cache = cache(dir, |store| {
        put_writers(store, [1, 7], 1, Some(Stamp::from_millis(5)));
    });
    let (clone, store) = take_clone(&cache);
    for n in 1..=5 {
        put_writers(&store, [n], 2, Some(Stamp::from_millis(10)));
    }
    let mut txn = store.write().unwrap();
    txn.delete::<LastWriter>(&writer_key(7)).unwrap();
    txn.commit().unwrap();
    let canonical = Store::open(&cache).unwrap();
    put_writers(&canonical, [3], 9, Some(Stamp::from_millis(50)));
    canonical.close().unwrap();
    (cache, clone, store)
}

/// Merging the same clone twice, or merging again after a merge that was stopped
/// halfway, gives a canonical store with the same keys, values and stamps as one
/// whole merge.
#[test]
fn merging_again_or_after_a_stop_gives_the_same_store() {
    let keys: Vec<Vec<u8>> = (1..=7)
        .map(|n| database_key::<LastWriter>(&writer_key(n)))
        .collect();

    let whole_dir = tempfile::tempdir().unwrap();
    let (cache, clone, store) = stop_scenario(whole_dir.path());
    let canonical = Store::open(&cache).unwrap();
    let report = merge(&store, &canonical).unwrap();
    assert_eq!(report, MergeReport {
        entries: 6,
        applied: 5,
        skipped: 0,
        dropped: 1,
    });
    let whole = snapshot(&canonical, &keys);
    assert_eq!(merge(&store, &canonical).unwrap(), MergeReport {
        entries: 6,
        applied: 0,
        skipped: 5,
        dropped: 1,
    });
    assert_eq!(snapshot(&canonical, &keys), whole);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();

    let stopped_dir = tempfile::tempdir().unwrap();
    let (cache, clone, store) = stop_scenario(stopped_dir.path());
    let canonical = Store::open(&cache).unwrap();
    stop_after_entries(Some(2));
    let stopped = merge(&store, &canonical);
    stop_after_entries(None);
    match stopped {
        Err(MergeError::Temporary(MergeFailure::Stopped { applied: 2 })) => {},
        other => panic!("expected a stop after 2 entries, got {other:?}"),
    }
    assert_eq!(merge(&store, &canonical).unwrap().applied, 3);
    // The deleted key's marker keeps the stamp of the clone's delete, which the
    // scenarios took each at its own time; every other part is equal.
    let mut again = snapshot(&canonical, &keys);
    let mut expected = whole.clone();
    assert!(again[6].1.is_some() && expected[6].1.is_some());
    again[6].1 = None;
    expected[6].1 = None;
    assert_eq!(again, expected);
    assert_no_journal(&canonical);
    store.close().unwrap();
    canonical.close().unwrap();
    clone.delete().unwrap();
}

/// A clone of another schema version, identity or generation gives `Permanent` and
/// changes nothing.
#[test]
fn a_clone_of_another_database_is_refused_and_changes_nothing() {
    let other_identity = {
        let mut identity = CacheIdentity::current();
        identity.host.push_str(".elsewhere");
        identity
    };
    for change in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), |_| {});
        let (clone, store) = take_clone(&cache);
        put_writers(&store, [1], 2, None);
        let mut txn = store.write().unwrap();
        match change {
            0 => {
                txn.put(&SchemaKey, &SchemaVersion {
                    version: SCHEMA_VERSION.saturating_add(1),
                })
            },
            1 => txn.put(&IdentityKey, &other_identity),
            _ => {
                txn.put(&GenerationKey, &Generation {
                    stamp: Stamp::now().unwrap(),
                })
            },
        }
        .unwrap();
        txn.commit().unwrap();
        let canonical = Store::open(&cache).unwrap();
        let expected = match change {
            0 => {
                Mismatch::SchemaVersion {
                    clone: Some(SCHEMA_VERSION.saturating_add(1)),
                    canonical: Some(SCHEMA_VERSION),
                }
            },
            1 => Mismatch::Identity,
            _ => Mismatch::Generation,
        };
        let error = merge(&store, &canonical).unwrap_err();
        assert!(error.is_permanent());
        match &error {
            MergeError::Permanent(mismatch) => assert_eq!(mismatch, &expected),
            other @ MergeError::Temporary(_) => {
                panic!("expected a permanent failure, got {other:?}")
            },
        }
        assert_eq!(get_writer(&canonical, 1), None);
        assert_no_journal(&canonical);
        store.close().unwrap();
        canonical.close().unwrap();
        clone.delete().unwrap();
    }
}

/// The one clone under `<cache>/clones/` that no process holds, locked.
fn only_orphan(cache: &Path) -> OrphanClone {
    let mut found = orphans(cache).unwrap();
    assert_eq!(found.clones.len(), 1, "{found:?}");
    found.clones.pop().unwrap()
}

/// A cache in `dir` and a clone of it that wrote the last writer of `/w/1`, with its
/// store closed.
fn written_clone(dir: &Path) -> (PathBuf, CacheClone) {
    let cache = cache(dir, |_| {});
    let (clone, store) = take_clone(&cache);
    put_writers(&store, [1], 2, None);
    store.close().unwrap();
    (cache, clone)
}

/// A finish merges the clone's changes into the canonical store, then deletes the
/// clone.
#[test]
fn a_finish_merges_the_clone_and_then_deletes_it() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, clone) = written_clone(dir.path());
    let clone_dir = clone.dir.clone();
    let canonical = Store::open(&cache).unwrap();
    let finished = finish(clone, &canonical);
    assert!(finished.delete_error.is_none(), "{finished:?}");
    assert_eq!(finished.dir, clone_dir);
    assert_eq!(finished.holder, Some(details()));
    match finished.outcome {
        FinishOutcome::Merged(report) => assert_eq!(report.applied, 1),
        other => panic!("expected a merge, got {other:?}"),
    }
    assert!(!clone_dir.exists());
    assert_eq!(get_writer(&canonical, 1).unwrap().1, writer(2));
    assert_no_journal(&canonical);
    canonical.close().unwrap();
}

/// A merge that fails, perhaps only for now, keeps the clone with its journal and
/// its count; the third failed attempt deletes it and says so. A clone whose count
/// is already used up is deleted without an attempt.
#[test]
fn a_temporary_failure_keeps_the_clone_until_its_third_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, clone) = written_clone(dir.path());
    let clone_dir = clone.dir.clone();
    let canonical = Store::open(&cache).unwrap();
    stop_after_entries(Some(0));
    let mut outcomes = vec![finish(clone, &canonical)];
    for _ in 1..MAX_MERGE_ATTEMPTS {
        let attempts = std::fs::read_to_string(clone_dir.join(MERGE_ATTEMPTS_FILE)).unwrap();
        assert_eq!(attempts, outcomes.len().to_string());
        let kept = Store::open_existing_clone(&cache, &clone_dir.join(DATABASE_DIR)).unwrap();
        assert_eq!(kept.journal().unwrap().len(), 1);
        kept.close().unwrap();
        outcomes.push(finish(only_orphan(&cache), &canonical));
    }
    stop_after_entries(None);
    for (n, finished) in outcomes.iter().enumerate() {
        let attempts = u32::try_from(n).unwrap().saturating_add(1);
        match &finished.outcome {
            FinishOutcome::Left {
                attempts: counted,
                reason: FinishFailure::Merge(MergeFailure::Stopped { applied: 0 }),
            } if attempts < MAX_MERGE_ATTEMPTS => assert_eq!(*counted, attempts),
            FinishOutcome::GaveUp {
                attempts: counted,
                reason: Some(FinishFailure::Merge(MergeFailure::Stopped { applied: 0 })),
            } if attempts == MAX_MERGE_ATTEMPTS => assert_eq!(*counted, attempts),
            other => panic!("unexpected outcome of attempt {attempts}: {other:?}"),
        }
    }
    assert!(!clone_dir.exists());
    assert_eq!(get_writer(&canonical, 1), None);
    canonical.close().unwrap();

    let (clone, store) = take_clone(&cache);
    put_writers(&store, [1], 2, None);
    store.close().unwrap();
    let clone_dir = clone.dir.clone();
    std::fs::write(
        clone_dir.join(MERGE_ATTEMPTS_FILE),
        MAX_MERGE_ATTEMPTS.to_string(),
    )
    .unwrap();
    let canonical = Store::open(&cache).unwrap();
    let finished = finish(clone, &canonical);
    assert!(
        matches!(finished.outcome, FinishOutcome::GaveUp {
            attempts: MAX_MERGE_ATTEMPTS,
            reason: None
        }),
        "{finished:?}"
    );
    assert!(!clone_dir.exists());
    assert_eq!(get_writer(&canonical, 1), None);
    canonical.close().unwrap();
}

/// A clone of another schema version, identity (another one or none) or generation
/// is deleted at the first attempt with the reason, whether the opening of the clone
/// or the merge finds it, and the canonical store is unchanged.
#[test]
fn a_permanent_failure_deletes_the_clone_at_the_first_attempt() {
    let other_identity = {
        let mut identity = CacheIdentity::current();
        identity.host.push_str(".elsewhere");
        identity
    };
    for change in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), |_| {});
        let (clone, store) = take_clone(&cache);
        put_writers(&store, [1], 2, None);
        let mut txn = store.write().unwrap();
        match change {
            0 => {
                txn.put(&SchemaKey, &SchemaVersion {
                    version: SCHEMA_VERSION.saturating_add(1),
                })
            },
            1 => txn.put(&IdentityKey, &other_identity),
            2 => txn.delete::<CacheIdentity>(&IdentityKey),
            _ => {
                txn.put(&GenerationKey, &Generation {
                    stamp: Stamp::now().unwrap(),
                })
            },
        }
        .unwrap();
        txn.commit().unwrap();
        store.close().unwrap();
        let expected = match change {
            0 => {
                Mismatch::SchemaVersion {
                    clone: Some(SCHEMA_VERSION.saturating_add(1)),
                    canonical: Some(SCHEMA_VERSION),
                }
            },
            1 | 2 => Mismatch::Identity,
            _ => Mismatch::Generation,
        };
        let clone_dir = clone.dir.clone();
        let canonical = Store::open(&cache).unwrap();
        let finished = finish(clone, &canonical);
        match &finished.outcome {
            FinishOutcome::Dropped(mismatch) => assert_eq!(mismatch, &expected),
            other => panic!("expected a permanent failure, got {other:?}"),
        }
        assert!(finished.delete_error.is_none(), "{finished:?}");
        assert!(!clone_dir.exists());
        assert_eq!(get_writer(&canonical, 1), None);
        assert_no_journal(&canonical);
        canonical.close().unwrap();
    }
}

/// Opening a clone never creates a database in it: a clone whose database holds no
/// schema version is a permanent failure, and the database stays without one. A
/// clone without a database directory cannot be opened at all, which counts as a
/// temporary failure, so it is deleted at its third attempt.
#[test]
fn a_clone_without_a_database_is_never_given_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, clone) = written_clone(dir.path());
    let database = clone.database_dir();
    std::fs::remove_dir_all(&database).unwrap();
    std::fs::create_dir(&database).unwrap();
    for _ in 0..2 {
        match Store::open_existing_clone(&cache, &database) {
            Err(StoreError::SchemaMissing { path }) => assert_eq!(path, database),
            other => panic!("expected a missing schema version, got {other:?}"),
        }
    }
    let clone_dir = clone.dir.clone();
    let canonical = Store::open(&cache).unwrap();
    let finished = finish(clone, &canonical);
    assert!(
        matches!(
            finished.outcome,
            FinishOutcome::Dropped(Mismatch::SchemaVersion {
                clone: None,
                canonical: Some(SCHEMA_VERSION),
            })
        ),
        "{finished:?}"
    );
    assert!(!clone_dir.exists());
    canonical.close().unwrap();

    let (clone, store) = take_clone(&cache);
    store.close().unwrap();
    let clone_dir = clone.dir.clone();
    let database = clone.database_dir();
    std::fs::remove_dir_all(&database).unwrap();
    std::fs::write(&database, "damaged").unwrap();
    let canonical = Store::open(&cache).unwrap();
    let mut finished = finish(clone, &canonical);
    for attempts in 1..=MAX_MERGE_ATTEMPTS {
        match &finished.outcome {
            FinishOutcome::Left {
                attempts: counted,
                reason: FinishFailure::Open(StoreError::DatabaseMissing { .. }),
            } if attempts < MAX_MERGE_ATTEMPTS => assert_eq!(*counted, attempts),
            FinishOutcome::GaveUp {
                attempts: counted,
                reason: Some(FinishFailure::Open(StoreError::DatabaseMissing { .. })),
            } if attempts == MAX_MERGE_ATTEMPTS => assert_eq!(*counted, attempts),
            other => panic!("unexpected outcome of attempt {attempts}: {other:?}"),
        }
        if attempts < MAX_MERGE_ATTEMPTS {
            assert!(database.is_file());
            finished = finish(only_orphan(&cache), &canonical);
        }
    }
    assert!(!clone_dir.exists());
    canonical.close().unwrap();
}

/// A finish stopped between the merge and the deletion leaves a clone that the next
/// finish merges again, with no change to the canonical store, and then deletes.
#[test]
fn a_clone_left_after_its_merge_is_merged_again_without_change() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, clone) = written_clone(dir.path());
    let clone_dir = clone.dir.clone();
    let keys = vec![database_key::<LastWriter>(&writer_key(1))];
    let canonical = Store::open(&cache).unwrap();
    stop_before_deletion(true);
    let stopped = finish(clone, &canonical);
    stop_before_deletion(false);
    assert!(
        matches!(stopped.outcome, FinishOutcome::Left {
            attempts: 1,
            reason: FinishFailure::Stopped,
        }),
        "{stopped:?}"
    );
    assert!(clone_dir.exists());
    let merged = snapshot(&canonical, &keys);
    assert_eq!(get_writer(&canonical, 1).unwrap().1, writer(2));

    let again = finish(only_orphan(&cache), &canonical);
    match again.outcome {
        FinishOutcome::Merged(report) => {
            assert_eq!(report, MergeReport {
                entries: 1,
                applied: 0,
                skipped: 1,
                dropped: 0,
            });
        },
        other => panic!("expected a merge, got {other:?}"),
    }
    assert!(!clone_dir.exists());
    assert_eq!(snapshot(&canonical, &keys), merged);
    canonical.close().unwrap();
}
