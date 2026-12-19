// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Cache cleanup in temporary caches: what `clean` removes because the files are
//! gone and which owners it takes out of the records it keeps, and what
//! `plan_reset` selects for the tasks under a directory, by the owners of the step
//! records. Last writers that name a step and those that name a task program are
//! mixed, and both are cleaned and reset by path alike.
//!
//! The tests write the records straight into a store in a temporary cache, and
//! `clean` checks real paths in a temporary directory. The tests of owners that the
//! engine stores are in `tests/owners.rs`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: the tests assert, lock and print"
)]

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use kizz_core::{WorkerPool, all_mirrors, clean, plan_reset};
use kizz_store::{
    AccessBits, BuildId, Capture, ContentHash, ContentHashes, DeleteMarker, DeletedKey,
    DestinationRecord, EntryCounts, FetchDecision, FetchExplanation, FetchKind, FileContent,
    FileMeta, LastWriter, LearnedOrder, Observation, Owner, PathKey, PathState, PositionKey,
    RecordedOutput, RelativePath, ResetMarker, RunReason, Sha256Hash, SourceContent, SourceKey,
    SourceRecord, Stamp, StepExit, StepKey, StepPosition, StepRecord, StepSpecRecord, Store,
    TaskId, TaskRecord, TreeEntry, TreeEntryKind, Validator, Verdict, WrittenBy, database_key,
};

/// The result of a test.
type TestResult = Result<(), Box<dyn Error>>;

/// An observation of `path` in `state`, read.
fn observation(
    path: &Path,
    state: PathState,
) -> Observation {
    Observation {
        path: path.to_path_buf(),
        access: AccessBits(AccessBits::READ),
        tracked: false,
        state,
        attributes: None,
    }
}

/// The state of a regular file that was read.
fn file() -> PathState {
    PathState::File {
        meta: FileMeta {
            size: 1,
            mtime_nanos: 1,
            ctime_nanos: 1,
            inode: 1,
            device: 1,
            mode: 0o100_644,
            owner: Owner { uid: 1, gid: 1 },
        },
        hash: Some(ContentHash([1; 32])),
    }
}

/// A step record that ran in `cwd`, made `observations`, and has no owner.
fn step(
    cwd: &Path,
    observations: Vec<Observation>,
) -> StepRecord {
    StepRecord {
        spec: StepSpecRecord {
            program_hash: ContentHash([0; 32]),
            cwd: cwd.to_path_buf(),
            argv: vec!["tool".to_owned()],
            env: [].into(),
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
        program: None,
        observations,
        ignored: 0,
        exit: StepExit::Exited { code: 0 },
        output: RecordedOutput::Split {
            stdout: Vec::new(),
            stderr: Vec::new(),
        },
        duration_nanos: 1,
        run_started: 1,
        reason: RunReason::NeverRun,
        recorded_at_nanos: 1,
        failure: None,
        not_cached: None,
        owners: BTreeSet::new(),
        unknown_system_calls: Vec::new(),
        connections: Vec::new(),
        machine: kizz_store::MachineStateRecord::default(),
        rewritten: Vec::new(),
        outputs: None,
        run_finished: kizz_store::Stamp::from_millis(1),
        last_hit: None,
        total_runs: 1,
        cumulative_run_time: 1,
        total_hits: 0,
        lookups: None,
        refused_sockets: None,
    }
}

/// `record`, owned by `owners`.
fn owned(
    mut record: StepRecord,
    owners: &[&TaskId],
) -> StepRecord {
    record.owners = owners.iter().map(|&owner| owner.clone()).collect();
    record
}

/// The owners of the step record under `key`, in order.
fn owners_of(
    store: &Store,
    key: &StepKey,
) -> Result<Vec<TaskId>, Box<dyn Error>> {
    let record = store
        .read()?
        .get::<StepRecord>(key)?
        .ok_or("no step record")?;
    Ok(record.owners.into_iter().collect())
}

/// The task with index `index` in `<dir>/kizz.md`.
fn task_at(
    dir: &Path,
    index: u32,
) -> TaskId {
    TaskId {
        file: dir.join("kizz.md"),
        index,
    }
}

/// The first task in `<dir>/kizz.md`.
fn task(dir: &Path) -> TaskId {
    TaskId {
        file: dir.join("kizz.md"),
        index: 0,
    }
}

/// A task record of one step, whose run fetched one file.
fn task_record() -> TaskRecord {
    TaskRecord {
        program_hash: [0; 32],
        succeeded: true,
        build: BuildId::from_millis(1),
        steps: 1,
        line: 3,
        name: Some("task".to_owned()),
        heading: None,
        targets: vec!["ci".to_owned()],
        block: ContentHash([0; 32]),
        modules: Vec::new(),
        fetches: vec![FetchExplanation {
            url: "https://h/data.txt".to_owned(),
            kind: FetchKind::File,
            decision: FetchDecision::Changed,
            old_revision: None,
            new_revision: Some("\"v1\"".to_owned()),
            stale: false,
            written: 1,
            removed: 0,
            adopted: 0,
        }],
    }
}

/// The step position that holds `step`.
fn position(step: StepKey) -> StepPosition {
    StepPosition {
        step,
        build: BuildId::from_millis(1),
        verdict: Verdict::Cached,
        carried: Vec::new(),
    }
}

/// A last writer that is a step of a task.
const BY_STEP: WrittenBy = WrittenBy::Step {
    step: StepKey([0; 32]),
    position: 0,
};

/// The last-writer entry of `by`, a step or the program of `task`.
fn writer(
    task: &TaskId,
    by: WrittenBy,
) -> LastWriter {
    LastWriter {
        task: task.clone(),
        by,
        build: BuildId::from_millis(1),
        written_at_nanos: 1,
    }
}

/// Writes a task record, a step position that holds `step`, and learned order for
/// `id`.
fn put_task(
    txn: &mut kizz_store::Txn<'_>,
    id: &TaskId,
    step: StepKey,
    producers: &[&TaskId],
) -> Result<(), Box<dyn Error>> {
    txn.put(id, &task_record())?;
    txn.put(
        &PositionKey {
            task: id.clone(),
            position: 0,
        },
        &position(step),
    )?;
    if !producers.is_empty() {
        txn.put(id, &LearnedOrder {
            producers: producers.iter().map(|&producer| producer.clone()).collect(),
            ..LearnedOrder::default()
        })?;
    }
    Ok(())
}

/// The keys of every entry of each family, in key order.
#[derive(Debug)]
struct Keys {
    /// Step records.
    steps: Vec<StepKey>,
    /// Step positions.
    positions: Vec<PositionKey>,
    /// Task records.
    tasks: Vec<TaskId>,
    /// Learned order.
    orders: Vec<TaskId>,
    /// The paths of last writers.
    writers: Vec<PathBuf>,
}

/// The keys of every entry in `store`.
fn keys(store: &Store) -> Result<Keys, Box<dyn Error>> {
    /// The keys of the entries of a scan.
    fn of<K, R>(entries: Vec<(K, R)>) -> Vec<K> {
        entries.into_iter().map(|(key, _)| key).collect()
    }
    let txn = store.read()?;
    Ok(Keys {
        steps: of(txn.scan::<StepRecord>(&[])?),
        positions: of(txn.scan::<StepPosition>(&[])?),
        tasks: of(txn.scan::<TaskRecord>(&[])?),
        orders: of(txn.scan::<LearnedOrder>(&[])?),
        writers: of(txn.scan::<LastWriter>(&[])?)
            .into_iter()
            .map(|key| key.0)
            .collect(),
    })
}

/// The step record of the clean test that `keep`'s task and the gone task own.
const KEPT_STEP: StepKey = StepKey([1; 32]);
/// The step record of the clean test that depends on a file of the gone project.
const ON_GONE_FILE: StepKey = StepKey([2; 32]);
/// The step record of the clean test that ran in the gone project.
const IN_GONE_DIR: StepKey = StepKey([3; 32]);
/// The step record of the clean test that depends on paths that never existed.
const ON_ABSENT_PATHS: StepKey = StepKey([4; 32]);
/// The step record of the clean test that depends on a file that is deleted.
const ON_DELETED_FILE: StepKey = StepKey([5; 32]);

/// Writes the entries of the clean test for the projects `keep` and `gone`.
fn put_clean_entries(
    store: &Store,
    keep: &Path,
    gone: &Path,
) -> TestResult {
    let mut txn = store.write()?;
    let in_keep = observation(&keep.join("in.txt"), file());
    let never = observation(&keep.join("never.txt"), PathState::Absent);
    let untracked = observation(Path::new("/proc/4294967295/stat"), PathState::Untracked);
    let both = [&task(keep), &task(gone)];
    txn.put(
        &KEPT_STEP,
        &owned(step(keep, vec![in_keep, never, untracked]), &both),
    )?;
    let on_gone = vec![observation(&gone.join("in.txt"), file())];
    txn.put(&ON_GONE_FILE, &owned(step(keep, on_gone), &[&task(keep)]))?;
    txn.put(&IN_GONE_DIR, &owned(step(gone, Vec::new()), &[&task(gone)]))?;
    let absent = vec![
        observation(&gone.join("never.txt"), PathState::Absent),
        observation(&keep.join("no/such/file"), PathState::Absent),
    ];
    txn.put(&ON_ABSENT_PATHS, &owned(step(keep, absent), &[&task(gone)]))?;
    let deleted = vec![observation(&keep.join("deleted.txt"), file())];
    txn.put(
        &ON_DELETED_FILE,
        &owned(step(keep, deleted), &[&task(keep)]),
    )?;
    put_task(&mut txn, &task(keep), KEPT_STEP, &[&task(gone)])?;
    put_task(&mut txn, &task(gone), IN_GONE_DIR, &[&task(keep)])?;
    for (path, by) in [
        (keep.join("in.txt"), WrittenBy::Program),
        (keep.join("deleted.txt"), BY_STEP),
        (gone.join("in.txt"), WrittenBy::Program),
    ] {
        txn.put(&PathKey(path), &writer(&task(keep), by))?;
    }
    txn.commit()?;
    Ok(())
}

/// `clean` removes, as whole records, the steps that depend on a path or a working
/// directory that existed and is gone, and the task records, step positions, learned
/// order, and last writers for `kizz.md` files and paths that are gone. From the step
/// records it keeps, it takes out the owners whose `kizz.md` is gone and keeps the
/// others, and it keeps a record left with no owner while its dependencies exist. It
/// keeps dependencies on paths that never existed and untracked `/proc` accesses, and
/// it changes no file.
#[test]
fn clean_removes_entries_about_gone_paths_and_keeps_the_rest() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let keep = root.join("keep");
    let gone = root.join("gone");
    for dir in [&keep, &gone] {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("kizz.md"), "# Task\n")?;
        fs::write(dir.join("in.txt"), "in\n")?;
    }
    fs::write(keep.join("deleted.txt"), "deleted\n")?;
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;

    put_clean_entries(&store, &keep, &gone)?;

    fs::remove_dir_all(&gone)?;
    fs::remove_file(keep.join("deleted.txt"))?;
    let cleaned = clean(&store, &WorkerPool::new()?)?;
    assert_eq!(cleaned.removed, EntryCounts {
        tasks: 1,
        steps: 3,
        shared_steps: 2,
        positions: 1,
        task_records: 1,
        orders: 1,
        writers: 2,
        sources: 0,
        destinations: 0,
    });
    // `gone/in.txt`, `gone/kizz.md`, `gone`, and `keep/deleted.txt`.
    assert_eq!(cleaned.gone, 4);
    assert!(cleaned.checked > cleaned.gone);

    let Keys {
        steps,
        positions,
        tasks,
        orders,
        writers,
    } = keys(&store)?;
    assert_eq!(steps, [KEPT_STEP, ON_ABSENT_PATHS]);
    // The kept records lost the owner whose `kizz.md` is gone, and the one it owned
    // alone is kept with no owner, since its dependencies exist.
    assert_eq!(owners_of(&store, &KEPT_STEP)?, [task(&keep)]);
    assert_eq!(owners_of(&store, &ON_ABSENT_PATHS)?, Vec::<TaskId>::new());
    assert_eq!(positions, [PositionKey {
        task: task(&keep),
        position: 0,
    }]);
    assert_eq!(tasks, [task(&keep)]);
    // The kept task's learned order still names the gone task: it is the kept
    // task's entry.
    assert_eq!(orders, [task(&keep)]);
    assert_eq!(writers, [keep.join("in.txt")]);
    let mut files: Vec<PathBuf> = fs::read_dir(&keep)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    files.sort();
    assert_eq!(files, [keep.join("in.txt"), keep.join("kizz.md")]);

    // Nothing is left to clean.
    assert_eq!(
        clean(&store, &WorkerPool::new()?)?.removed,
        EntryCounts::default()
    );
    store.close()?;
    Ok(())
}

/// `clean` cleans the fetch store: of two content files it removes the one that no
/// source record references and keeps the one that a source record does, the content
/// of a tree's stored entry included; it removes the destination record of a mirror
/// whose directory is gone and keeps the one whose directory exists; it removes a
/// leftover temporary file; and it keeps every source record and the git
/// repositories.
#[test]
fn clean_removes_unreferenced_fetched_content_and_records_of_gone_mirrors() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let mirror = root.join("vendor/docs");
    let gone_mirror = root.join("old/docs");
    for dir in [&mirror, &gone_mirror] {
        fs::create_dir_all(dir)?;
    }
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let files = store.fetch_files();
    let referenced = files.write(&mut &b"referenced"[..])?;
    let in_tree = files.write(&mut &b"in a tree"[..])?;
    let unreferenced = files.write(&mut &b"unreferenced"[..])?;
    let leftover = files.writer()?;
    let temporary = leftover.temporary().to_path_buf();
    std::mem::forget(leftover);
    let repository = files.git_dir().join("remote.git");
    fs::create_dir_all(&repository)?;

    let file_source = SourceRecord {
        validator: Validator::none(),
        revision: None,
        checked_at_nanos: 1,
        content: SourceContent::File {
            file: FileContent {
                hashes: referenced.hashes,
                size: referenced.size,
                executable: false,
            },
        },
    };
    let entry = |stored| {
        TreeEntry {
            upstream_id: "blob".to_owned(),
            size: Some(1),
            executable: false,
            stored,
            kind: TreeEntryKind::File,
        }
    };
    let tree_source = SourceRecord {
        validator: Validator::none(),
        revision: Some("1234abcd".to_owned()),
        checked_at_nanos: 1,
        content: SourceContent::Tree {
            entries: [
                (RelativePath::new("a.md"), entry(Some(in_tree.hashes))),
                (RelativePath::new("b.md"), entry(None)),
            ]
            .into(),
        },
    };
    let destination = |source: &str| {
        DestinationRecord {
            source: source.to_owned(),
            files: [(RelativePath::new("a.md"), in_tree.hashes)].into(),
            created_dirs: [RelativePath::new("")].into(),
        }
    };
    let file_url = SourceKey("https://example.com/file.txt".to_owned());
    let tree_url = SourceKey("git+https://example.com/docs.git//?ref=main".to_owned());
    let mut txn = store.write()?;
    txn.put(&file_url, &file_source)?;
    txn.put(&tree_url, &tree_source)?;
    txn.put(&PathKey(mirror.clone()), &destination(&tree_url.0))?;
    txn.put(&PathKey(gone_mirror.clone()), &destination(&tree_url.0))?;
    txn.commit()?;
    fs::remove_dir_all(&gone_mirror)?;

    let cleaned = clean(&store, &WorkerPool::new()?)?;
    assert_eq!(cleaned.removed, EntryCounts {
        destinations: 1,
        ..EntryCounts::default()
    });
    assert_eq!(cleaned.content_files, 1);
    assert_eq!(cleaned.temporary_files, 1);
    // The two destination directories; one is gone.
    assert_eq!((cleaned.checked, cleaned.gone), (2, 1));
    assert!(files.contains(&referenced.hashes.blake3));
    assert!(files.contains(&in_tree.hashes.blake3));
    assert!(!files.contains(&unreferenced.hashes.blake3));
    assert!(!temporary.exists());
    assert!(repository.is_dir());
    let txn = store.read()?;
    let sources: Vec<SourceKey> = txn
        .scan::<SourceRecord>(&[])?
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(sources, [tree_url, file_url]);
    let destinations: Vec<PathBuf> = txn
        .scan::<DestinationRecord>(&[])?
        .into_iter()
        .map(|(key, _)| key.0)
        .collect();
    assert_eq!(destinations, [mirror]);
    drop(txn);

    // Nothing is left to clean.
    let again = clean(&store, &WorkerPool::new()?)?;
    assert!(again.removed.is_empty());
    assert_eq!((again.content_files, again.temporary_files), (0, 0));
    store.close()?;
    Ok(())
}

/// The reset test's record of the task in `sub`, which its position holds.
const SUB_STEP: StepKey = StepKey([1; 32]);
/// The reset test's record of the top task that ran in `sub`.
const TOP_STEP_IN_SUB: StepKey = StepKey([2; 32]);
/// The reset test's record shared by the tasks in `sub` and at the top.
const SHARED_STEP: StepKey = StepKey([3; 32]);
/// The reset test's historical record of the task in `sub`, which ran elsewhere.
const SUB_HISTORY_ELSEWHERE: StepKey = StepKey([4; 32]);
/// The reset test's record owned only by tasks under `sub` without other entries.
const OWNED_ONLY_UNDER_SUB: StepKey = StepKey([5; 32]);
/// The reset test's record with no owner, which ran in `sub`.
const UNOWNED_IN_SUB: StepKey = StepKey([6; 32]);
/// The reset test's record of the task in `subway`.
const SUBWAY_STEP: StepKey = StepKey([7; 32]);
/// The reset test's historical record of the top task, which ran under `sub`.
const TOP_HISTORY_IN_SUB: StepKey = StepKey([8; 32]);

/// Writes the entries of the reset test under `root`.
fn put_reset_entries(
    store: &Store,
    root: &Path,
) -> TestResult {
    let sub = root.join("sub");
    let subway = root.join("subway");
    let (top, in_sub, in_subway) = (task(root), task(&sub), task(&subway));
    let only = task_at(&sub.join("only"), 0);
    let deep_owner = task_at(&sub.join("deep"), 2);
    let mut txn = store.write()?;
    let records = [
        (SUB_STEP, step(&sub, Vec::new()), vec![&in_sub]),
        (TOP_STEP_IN_SUB, step(&sub, Vec::new()), vec![&top]),
        (SHARED_STEP, step(&root.join("common"), Vec::new()), vec![
            &in_sub, &top,
        ]),
        (
            SUB_HISTORY_ELSEWHERE,
            step(Path::new("/elsewhere"), Vec::new()),
            vec![&in_sub],
        ),
        (OWNED_ONLY_UNDER_SUB, step(root, Vec::new()), vec![
            &only,
            &deep_owner,
        ]),
        (UNOWNED_IN_SUB, step(&sub, Vec::new()), Vec::new()),
        (SUBWAY_STEP, step(&subway, Vec::new()), vec![&in_subway]),
        (TOP_HISTORY_IN_SUB, step(&sub.join("x"), Vec::new()), vec![
            &top,
        ]),
    ];
    for (key, record, owners) in records {
        txn.put(&key, &owned(record, &owners))?;
    }
    put_task(&mut txn, &in_sub, SUB_STEP, &[&top])?;
    put_task(&mut txn, &top, TOP_STEP_IN_SUB, &[&in_sub])?;
    put_task(&mut txn, &in_subway, SUBWAY_STEP, &[])?;
    txn.put(
        &PositionKey {
            task: task(&sub.join("deep")),
            position: 3,
        },
        &position(SUB_STEP),
    )?;
    for (path, by) in [
        (sub.join("out"), WrittenBy::Program),
        (subway.join("out"), BY_STEP),
        (root.join("out"), WrittenBy::Program),
    ] {
        txn.put(&PathKey(path), &writer(&in_sub, by))?;
    }
    txn.commit()?;
    Ok(())
}

/// `plan_reset` selects the task records, step positions, learned order, and last
/// writers under the directory, and the step records by their owners alone: a record
/// whose owners are all under the directory is removed, whatever its working
/// directory and whether or not a step position holds it; a record that also has an
/// owner outside it only loses the owners under it; and a record with no owner, or
/// owned only by tasks outside, is kept unchanged even when it ran under the
/// directory. It selects nothing for a sibling whose name only starts with the
/// directory's. Its counts count the removed step records and, apart from them, the
/// shared records, and every task under the directory, those that only own step
/// records included. Applying the plan removes and changes exactly those, and the
/// fetch explanations of the removed task records go with them.
#[test]
fn a_reset_plan_selects_exactly_the_entries_for_tasks_under_the_directory() -> TestResult {
    let root = Path::new("/w");
    let sub = root.join("sub");
    let subway = root.join("subway");
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    put_reset_entries(&store, root)?;

    let plan = plan_reset(&store, &sub)?;
    assert_eq!(plan.dir(), sub.as_path());
    // The tasks: `sub`, the task in `sub/deep` with a position, and the two tasks
    // that only own a step record.
    assert_eq!(plan.counts(), EntryCounts {
        tasks: 4,
        steps: 3,
        shared_steps: 1,
        positions: 2,
        task_records: 1,
        orders: 1,
        writers: 1,
        sources: 0,
        destinations: 0,
    });
    // Planning changes nothing.
    assert_eq!(keys(&store)?.steps.len(), 8);
    assert_eq!(owners_of(&store, &SHARED_STEP)?, [task(root), task(&sub)]);

    plan.apply(&store)?;
    let Keys {
        steps,
        positions,
        tasks,
        orders,
        writers,
    } = keys(&store)?;
    assert_eq!(steps, [
        TOP_STEP_IN_SUB,
        SHARED_STEP,
        UNOWNED_IN_SUB,
        SUBWAY_STEP,
        TOP_HISTORY_IN_SUB
    ]);
    assert_eq!(owners_of(&store, &SHARED_STEP)?, [task(root)]);
    assert_eq!(owners_of(&store, &TOP_STEP_IN_SUB)?, [task(root)]);
    assert_eq!(owners_of(&store, &TOP_HISTORY_IN_SUB)?, [task(root)]);
    assert_eq!(owners_of(&store, &UNOWNED_IN_SUB)?, Vec::<TaskId>::new());
    assert_eq!(positions, [
        PositionKey {
            task: task(root),
            position: 0,
        },
        PositionKey {
            task: task(&subway),
            position: 0,
        },
    ]);
    assert_eq!(tasks, [task(root), task(&subway)]);
    assert_eq!(orders, [task(root)]);
    assert_eq!(writers, [root.join("out"), subway.join("out")]);
    // The fetch explanations live in the task records, so those of the task under
    // the directory went with its record, and those of the tasks outside stay.
    let txn = store.read()?;
    assert!(txn.get::<TaskRecord>(&task(&sub))?.is_none());
    assert_eq!(
        txn.get::<TaskRecord>(&task(root))?
            .map(|record| record.fetches),
        Some(task_record().fetches)
    );
    drop(txn);

    // Nothing is left under the directory: the record with no owner that ran in it
    // is no task's entry.
    assert_eq!(plan_reset(&store, &sub)?.counts(), EntryCounts::default());

    // A reset of the parent removes the records its tasks own, and still keeps the
    // record with no owner.
    plan_reset(&store, root)?.apply(&store)?;
    assert_eq!(keys(&store)?.steps, [UNOWNED_IN_SUB]);
    assert_eq!(plan_reset(&store, root)?.counts(), EntryCounts::default());
    store.close()?;
    Ok(())
}

/// A reset whose only change is to the owners of a shared step record is not
/// empty: it counts the shared record and the task under the directory, and
/// applying it takes only that task out of the owners.
#[test]
fn a_reset_that_only_changes_owners_is_not_empty() -> TestResult {
    let root = Path::new("/w");
    let sub = root.join("sub");
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let shared = StepKey([1; 32]);
    let mut txn = store.write()?;
    txn.put(
        &shared,
        &owned(step(&sub, Vec::new()), &[&task(&sub), &task(root)]),
    )?;
    txn.commit()?;

    let plan = plan_reset(&store, &sub)?;
    let counts = plan.counts();
    assert_eq!(counts, EntryCounts {
        tasks: 1,
        shared_steps: 1,
        ..EntryCounts::default()
    });
    assert!(!counts.is_empty());
    plan.apply(&store)?;
    assert_eq!(keys(&store)?.steps, [shared]);
    assert_eq!(owners_of(&store, &shared)?, [task(root)]);
    assert!(plan_reset(&store, &sub)?.counts().is_empty());
    store.close()?;
    Ok(())
}

/// The hashes of `content`: its real BLAKE3 hash, which tells whether a mirrored
/// file changed, and a SHA-256 hash that no check reads.
fn hashes_of(content: &[u8]) -> ContentHashes {
    ContentHashes {
        blake3: ContentHash(*blake3::hash(content).as_bytes()),
        sha256: Sha256Hash([0; 32]),
    }
}

/// Writes `content` to `path`, creating its parents.
fn write_file(
    path: &Path,
    content: &str,
) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

/// The destination record of a mirror of `source` that wrote `files`, with their
/// content, and created `dirs`.
fn mirror_record(
    source: &str,
    files: &[(&str, &str)],
    dirs: &[&str],
) -> DestinationRecord {
    DestinationRecord {
        source: source.to_owned(),
        files: files
            .iter()
            .map(|&(path, content)| (RelativePath::new(path), hashes_of(content.as_bytes())))
            .collect(),
        created_dirs: dirs.iter().map(|&dir| RelativePath::new(dir)).collect(),
    }
}

/// `plan_reset` selects the destination records of the mirrors under the directory
/// and at the directory itself, and none beside it; for each it tells the recorded
/// files with their fetched content from those changed since they were fetched,
/// skips a recorded file that is gone, and lists the created directories that end
/// up empty, never one that holds a file no fetch wrote. Planning changes no file.
/// `MirrorFiles::remove` deletes exactly those files and directories, and applying
/// the plan removes the destination records and keeps the source record and the
/// fetched content. `all_mirrors` lists every mirror of the cache.
#[test]
fn a_reset_plan_selects_mirrors_and_what_removing_them_deletes() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let sub = root.join("sub");
    let docs = sub.join("docs");
    let beside = root.join("subway/docs");
    let url = "git+https://example.com/docs.git//?ref=main";
    for (path, content) in [("a.md", "a\n"), ("deep/b.md", "b\n"), ("keep/c.md", "c\n")] {
        write_file(&docs.join(path), content)?;
    }
    write_file(&docs.join("edited.md"), "mine\n")?;
    write_file(&docs.join("keep/stray.txt"), "no fetch wrote this\n")?;
    write_file(&beside.join("a.md"), "a\n")?;
    let record = mirror_record(
        url,
        &[
            ("a.md", "a\n"),
            ("deep/b.md", "b\n"),
            ("keep/c.md", "c\n"),
            ("edited.md", "fetched\n"),
            ("gone.md", "gone\n"),
        ],
        &["", "deep", "keep"],
    );
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let stored = store.fetch_files().write(&mut &b"a\n"[..])?;
    let source = SourceRecord {
        validator: Validator::none(),
        revision: None,
        checked_at_nanos: 1,
        content: SourceContent::File {
            file: FileContent {
                hashes: stored.hashes,
                size: stored.size,
                executable: false,
            },
        },
    };
    let mut txn = store.write()?;
    txn.put(&SourceKey(url.to_owned()), &source)?;
    txn.put(&PathKey(docs.clone()), &record)?;
    txn.put(
        &PathKey(beside.clone()),
        &mirror_record(url, &[("a.md", "a\n")], &[""]),
    )?;
    txn.commit()?;

    assert_eq!(all_mirrors(&store)?.len(), 2);
    let at_dir = plan_reset(&store, &docs)?;
    assert_eq!(at_dir.counts().destinations, 1);
    assert_eq!(at_dir.mirrors().len(), 1);

    let plan = plan_reset(&store, &sub)?;
    assert_eq!(plan.counts(), EntryCounts {
        destinations: 1,
        ..EntryCounts::default()
    });
    let [mirror] = plan.mirrors() else {
        return Err(format!("not one mirror: {:?}", plan.mirrors()).into());
    };
    assert_eq!(mirror.dir(), docs.as_path());
    assert_eq!(mirror.source(), url);
    assert_eq!(mirror.unchanged(), [
        docs.join("a.md"),
        docs.join("deep/b.md"),
        docs.join("keep/c.md")
    ]);
    assert_eq!(mirror.changed(), [docs.join("edited.md")]);
    assert_eq!(mirror.emptied(), [docs.join("deep")]);
    assert!(mirror.leaves_files());
    assert!(docs.join("edited.md").is_file());

    let removed = mirror.remove()?;
    assert_eq!((removed.files, removed.dirs), (4, 1));
    assert!(!docs.join("deep").exists());
    assert!(!docs.join("a.md").exists() && !docs.join("edited.md").exists());
    assert_eq!(fs::read_dir(&docs)?.count(), 1);
    assert_eq!(fs::read_dir(docs.join("keep"))?.count(), 1);
    assert!(docs.join("keep/stray.txt").is_file());
    assert!(beside.join("a.md").is_file());

    plan.apply(&store)?;
    let txn = store.read()?;
    let destinations: Vec<PathBuf> = txn
        .scan::<DestinationRecord>(&[])?
        .into_iter()
        .map(|(key, _)| key.0)
        .collect();
    assert_eq!(destinations, [beside]);
    assert_eq!(txn.scan::<SourceRecord>(&[])?.len(), 1);
    drop(txn);
    assert!(store.fetch_files().contains(&stored.hashes.blake3));
    store.close()?;
    Ok(())
}

/// A mirror whose created directories all end up empty is removed whole, its own
/// directory included; a mirror whose files are all gone leaves nothing behind,
/// and removing it deletes nothing.
#[test]
fn removing_a_whole_mirror_removes_its_directory() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let docs = root.join("docs");
    let gone = root.join("gone");
    write_file(&docs.join("sub/a.md"), "a\n")?;
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let url = "git+https://example.com/docs.git//?ref=main";
    let mut txn = store.write()?;
    txn.put(
        &PathKey(docs.clone()),
        &mirror_record(url, &[("sub/a.md", "a\n")], &["", "sub"]),
    )?;
    txn.put(
        &PathKey(gone.clone()),
        &mirror_record(url, &[("a.md", "a\n")], &[""]),
    )?;
    txn.commit()?;

    let mirrors = plan_reset(&store, &root)?.mirrors().to_vec();
    let [whole, empty] = mirrors.as_slice() else {
        return Err(format!("not two mirrors: {mirrors:?}").into());
    };
    assert_eq!(whole.emptied(), [docs.join("sub"), docs.clone()]);
    assert!(!empty.leaves_files());
    let removed = whole.remove()?;
    assert_eq!((removed.files, removed.dirs), (1, 2));
    assert!(!docs.exists());
    assert_eq!(empty.remove()?.files, 0);
    store.close()?;
    Ok(())
}

/// A destination record that names an absolute path or a path with a `..`
/// component is checked by the rule mirroring applies to stored paths: the mirror
/// lists none of its files, names every rejected path, leaves files behind, and
/// removing it deletes nothing, so the files those paths point at, outside the
/// mirror, stay.
#[test]
fn a_mirror_with_rejected_recorded_paths_deletes_nothing() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let docs = root.join("docs");
    let outside = root.join("outside");
    write_file(&docs.join("a.md"), "a\n")?;
    write_file(&outside.join("abs.md"), "abs\n")?;
    write_file(&outside.join("up.md"), "up\n")?;
    let absolute = outside.join("abs.md");
    let absolute_text = absolute.to_str().ok_or("not UTF-8")?;
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let url = "git+https://example.com/docs.git//?ref=main";
    let mut txn = store.write()?;
    txn.put(
        &PathKey(docs.clone()),
        &mirror_record(
            url,
            &[
                ("a.md", "a\n"),
                (absolute_text, "abs\n"),
                ("../outside/up.md", "up\n"),
            ],
            &["", "../outside"],
        ),
    )?;
    txn.commit()?;

    let plan = plan_reset(&store, &docs)?;
    let [mirror] = plan.mirrors() else {
        return Err(format!("not one mirror: {:?}", plan.mirrors()).into());
    };
    let rejected = mirror.rejected().join("; ");
    assert_eq!(mirror.rejected().len(), 3, "{rejected}");
    assert!(rejected.contains(absolute_text), "{rejected}");
    assert!(rejected.contains("../outside/up.md"), "{rejected}");
    assert!(
        rejected.contains("the recorded created directory \"../outside\""),
        "{rejected}"
    );
    assert_eq!(mirror.unchanged(), Vec::<PathBuf>::new());
    assert_eq!(mirror.changed(), Vec::<PathBuf>::new());
    assert_eq!(mirror.emptied(), Vec::<PathBuf>::new());
    assert!(mirror.leaves_files());
    let removed = mirror.remove()?;
    assert_eq!((removed.files, removed.dirs), (0, 0));
    assert!(absolute.is_file());
    assert!(outside.join("up.md").is_file());
    assert!(docs.join("a.md").is_file());
    store.close()?;
    Ok(())
}

/// A created directory that is replaced by a symbolic link to a directory outside
/// the mirror is never deleted through: the recorded file below it is not listed,
/// and when the link appears only after the plan was made, removing the mirror
/// still leaves the file it points at in place.
#[test]
fn a_mirror_never_deletes_through_a_symbolic_link() -> TestResult {
    let root_dir = tempfile::tempdir()?;
    let root = root_dir.path().canonicalize()?;
    let docs = root.join("docs");
    let outside = root.join("outside");
    write_file(&docs.join("a.md"), "a\n")?;
    write_file(&outside.join("b.md"), "b\n")?;
    std::os::unix::fs::symlink(&outside, docs.join("deep"))?;
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let url = "git+https://example.com/docs.git//?ref=main";
    let mut txn = store.write()?;
    txn.put(
        &PathKey(docs.clone()),
        &mirror_record(url, &[("a.md", "a\n"), ("deep/b.md", "b\n")], &["", "deep"]),
    )?;
    txn.commit()?;

    let plan = plan_reset(&store, &docs)?;
    let [mirror] = plan.mirrors() else {
        return Err(format!("not one mirror: {:?}", plan.mirrors()).into());
    };
    assert_eq!(mirror.rejected(), Vec::<String>::new());
    assert_eq!(mirror.unchanged(), [docs.join("a.md")]);
    assert_eq!(mirror.changed(), Vec::<PathBuf>::new());
    assert_eq!(mirror.emptied(), Vec::<PathBuf>::new());
    let removed = mirror.remove()?;
    assert_eq!((removed.files, removed.dirs), (1, 0));
    assert!(outside.join("b.md").is_file());
    assert!(docs.join("deep").is_symlink());

    // The link appears after the plan listed the file below a real directory.
    fs::remove_file(docs.join("deep"))?;
    write_file(&docs.join("deep/b.md"), "b\n")?;
    write_file(&docs.join("a.md"), "a\n")?;
    let plan = plan_reset(&store, &docs)?;
    let [mirror] = plan.mirrors() else {
        return Err(format!("not one mirror: {:?}", plan.mirrors()).into());
    };
    assert_eq!(mirror.unchanged(), [
        docs.join("a.md"),
        docs.join("deep/b.md")
    ]);
    fs::remove_dir_all(docs.join("deep"))?;
    std::os::unix::fs::symlink(&outside, docs.join("deep"))?;
    let removed = mirror.remove()?;
    assert_eq!(removed.files, 1);
    assert!(outside.join("b.md").is_file());
    store.close()?;
    Ok(())
}

/// The stamp of the delete marker of the full database key `key`, if there is one.
fn delete_marker(
    store: &Store,
    key: &[u8],
) -> Result<Option<Stamp>, Box<dyn Error>> {
    Ok(store
        .read()?
        .get_stamped::<DeleteMarker>(&DeletedKey(key.to_vec()))?
        .map(|(stamp, DeleteMarker)| stamp))
}

/// `clean` leaves a delete marker for every key it removes, with a stamp later than
/// the removed value's, and none for a key it keeps; writing a removed key again
/// removes its marker. Its counts are unchanged by the markers.
#[test]
fn clean_leaves_a_delete_marker_for_every_key_it_removes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let kept = dir.path().join("kept");
    fs::create_dir(&kept)?;
    fs::write(kept.join("kizz.md"), "")?;
    let gone = dir.path().join("gone");
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let gone_task = task(&gone);
    let gone_step = StepKey([1; 32]);
    let mut txn = store.write()?;
    put_task(&mut txn, &gone_task, gone_step, &[])?;
    put_task(&mut txn, &task(&kept), gone_step, &[])?;
    txn.put(&gone_step, &step(&gone, Vec::new()))?;
    txn.put(&PathKey(gone.join("out")), &writer(&gone_task, BY_STEP))?;
    txn.commit()?;
    let written = store
        .read()?
        .get_stamped::<TaskRecord>(&gone_task)?
        .ok_or("no task record")?
        .0;

    let cleaned = clean(&store, &WorkerPool::new()?)?;
    assert_eq!(cleaned.removed, EntryCounts {
        tasks: 1,
        steps: 1,
        shared_steps: 0,
        positions: 1,
        task_records: 1,
        orders: 0,
        writers: 1,
        sources: 0,
        destinations: 0,
    });
    let removed = [
        database_key::<TaskRecord>(&gone_task),
        database_key::<StepPosition>(&PositionKey {
            task: gone_task.clone(),
            position: 0,
        }),
        database_key::<StepRecord>(&gone_step),
        database_key::<LastWriter>(&PathKey(gone.join("out"))),
    ];
    for key in removed {
        let marker = delete_marker(&store, &key)?.ok_or("no delete marker")?;
        assert!(marker > written, "{key:?}");
        assert_eq!(store.marker_for(&key, None)?, Some(marker));
    }
    assert_eq!(
        delete_marker(&store, &database_key::<TaskRecord>(&task(&kept)))?,
        None
    );

    let mut txn = store.write()?;
    txn.put(&gone_task, &task_record())?;
    txn.commit()?;
    let key = database_key::<TaskRecord>(&gone_task);
    assert_eq!(delete_marker(&store, &key)?, None);
    assert_eq!(store.marker_for(&key, None)?, None);
    store.close()?;
    Ok(())
}

/// A path reset leaves a delete marker for every key it removes and the reset
/// marker of its directory, whose stamp `marker_for` gives for the keys under the
/// directory and not for a sibling whose name only starts with the directory's, or
/// for the parent. A step record that only loses owners gets no delete marker. The
/// counts of the plan are unchanged by the markers.
#[test]
fn a_path_reset_leaves_delete_markers_and_its_reset_marker() -> TestResult {
    let root = Path::new("/a");
    let sub = root.join("b");
    let sibling = root.join("bc");
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let removed_step = StepKey([1; 32]);
    let shared_step = StepKey([2; 32]);
    let mut txn = store.write()?;
    put_task(&mut txn, &task(&sub), removed_step, &[])?;
    put_task(&mut txn, &task(&sibling), shared_step, &[])?;
    txn.put(
        &removed_step,
        &owned(step(&sub, Vec::new()), &[&task(&sub)]),
    )?;
    txn.put(
        &shared_step,
        &owned(step(&sub, Vec::new()), &[&task(&sub), &task(&sibling)]),
    )?;
    txn.put(&PathKey(sub.join("out")), &writer(&task(&sub), BY_STEP))?;
    txn.commit()?;

    let plan = plan_reset(&store, &sub)?;
    assert_eq!(plan.counts(), EntryCounts {
        tasks: 1,
        steps: 1,
        shared_steps: 1,
        positions: 1,
        task_records: 1,
        orders: 0,
        writers: 1,
        sources: 0,
        destinations: 0,
    });
    // A step record is covered through the owners of a value, such as a clone's: the
    // value the reset removed.
    let step_key = database_key::<StepRecord>(&removed_step);
    let removed_value = store
        .read()?
        .get_raw(&step_key)?
        .ok_or("no step record")?
        .record;
    plan.apply(&store)?;
    let (reset, ResetMarker) = store
        .read()?
        .get_stamped::<ResetMarker>(&PathKey(sub.clone()))?
        .ok_or("no reset marker")?;
    for key in [
        database_key::<TaskRecord>(&task(&sub)),
        database_key::<StepPosition>(&PositionKey {
            task: task(&sub),
            position: 0,
        }),
        step_key.clone(),
        database_key::<LastWriter>(&PathKey(sub.join("out"))),
    ] {
        let marker = delete_marker(&store, &key)?.ok_or("no delete marker")?;
        assert!(marker < reset, "{key:?}");
        let value = (key == step_key).then_some(removed_value.as_slice());
        assert_eq!(store.marker_for(&key, value)?, Some(reset), "{key:?}");
    }
    // Without a value, only a step record's delete marker applies.
    assert_eq!(
        store.marker_for(&step_key, None)?,
        delete_marker(&store, &step_key)?
    );
    assert_eq!(
        delete_marker(&store, &database_key::<StepRecord>(&shared_step))?,
        None
    );
    for key in [
        database_key::<TaskRecord>(&task(&sub.join("deep"))),
        database_key::<LearnedOrder>(&task(&sub)),
        database_key::<LastWriter>(&PathKey(sub.join("deep/out"))),
        database_key::<DestinationRecord>(&PathKey(sub.clone())),
    ] {
        assert_eq!(store.marker_for(&key, None)?, Some(reset), "{key:?}");
    }
    for key in [
        database_key::<TaskRecord>(&task(&sibling)),
        database_key::<TaskRecord>(&task(root)),
        database_key::<LastWriter>(&PathKey(sibling.join("out"))),
        database_key::<LastWriter>(&PathKey(sub.clone())),
        database_key::<DestinationRecord>(&PathKey(root.to_path_buf())),
    ] {
        assert_eq!(store.marker_for(&key, None)?, None, "{key:?}");
    }
    store.close()?;
    Ok(())
}
