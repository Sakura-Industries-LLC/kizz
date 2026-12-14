// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Clones of the cache database in temporary cache directories, for each method:
//! what a store opened on a clone reads, that the clone and the canonical database
//! are independent, which files the hard-link method shares, and what an interrupted
//! creation leaves. The reflink test passes with a notice where the file system has
//! no reflink; the hard-link and copy methods are named explicitly and run
//! everywhere. Recovery and discarding of orphaned clones, with a live clone beside
//! them, and the recovery of the clone of a child process killed with `SIGKILL`.

#![allow(
    clippy::disallowed_macros,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "test code: the helpers that the tests share unwrap and assert, a test prints a \
              notice where reflink is missing, and the helper process reports on standard \
              output"
)]

use std::{
    fs,
    io::{BufRead as _, BufReader},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use kizz_store::{
    BUILDING_SUFFIX, BuildId, CLONES_DIR, CacheClone, CloneError, CloneMethod, DATABASE_DIR,
    FinishOutcome, HOLDER_FILE, LastWriter, LockDetails, PathKey, Store, TaskId, WrittenBy, clone,
    create_clone, create_clone_with, discard_orphans, orphans, recover,
};

/// The variable that makes [`helper_process`] do its work in a child process.
const HELPER_VARIABLE: &str = "KIZZ_STORE_CLONE_TEST_HELPER";

/// The prefix of the line that the helper process prints when it has committed.
const MARK: &str = "kizz-store-clone-helper\t";

/// The methods that run on every file system.
const PORTABLE: [CloneMethod; 2] = [CloneMethod::HardLink, CloneMethod::Copy];

/// The key of the record numbered `n`.
fn key(n: u64) -> PathKey {
    PathKey(PathBuf::from(format!("/w/{n}")))
}

/// Writes the record numbered `n` with `value` into `store`.
fn put(
    store: &Store,
    n: u64,
    value: u64,
) {
    let mut txn = store.write().unwrap();
    txn.put(&key(n), &LastWriter {
        task: TaskId {
            file: PathBuf::from("/w/kizz.md"),
            index: 0,
        },
        by: WrittenBy::Program,
        build: BuildId::from_millis(1),
        written_at_nanos: value,
    })
    .unwrap();
    txn.commit().unwrap();
}

/// The value of the record numbered `n` in `store`, if it has one.
fn get(
    store: &Store,
    n: u64,
) -> Option<u64> {
    let txn = store.read().unwrap();
    txn.get::<LastWriter>(&key(n))
        .unwrap()
        .map(|writer| writer.written_at_nanos)
}

/// A cache in `root` whose canonical database holds records 1 to 20, each with its
/// own number as its value, closed. The first ten are written and the store closed,
/// which flushes them into a table; the last ten stay in the log.
fn cache_with_records(root: &Path) -> PathBuf {
    let cache = root.join("cache");
    let store = Store::open(&cache).unwrap();
    for n in 1..=10 {
        put(&store, n, n);
    }
    store.close().unwrap();
    let store = Store::open(&cache).unwrap();
    for n in 11..=20 {
        put(&store, n, n);
    }
    store.close().unwrap();
    cache
}

/// The regular files under `dir`, relative to it, sorted.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path().strip_prefix(dir).unwrap().to_path_buf());
            }
        }
    }
    found.sort();
    found
}

/// Checks a clone made with `method` on a cache from [`cache_with_records`]: it
/// reads every record, and the two sides stay independent while both are open and
/// after each side closed and reopened.
fn check_clone(
    cache: &Path,
    clone: &CacheClone,
) {
    assert!(clone.dir.starts_with(cache.join(CLONES_DIR)));
    assert!(!clone.dir.starts_with(cache.join(DATABASE_DIR)));
    assert_eq!(
        clone.dir.file_name().unwrap(),
        clone.id.to_string().as_str()
    );
    assert_eq!(
        LockDetails::read(&clone.dir.join(HOLDER_FILE)),
        Some(details())
    );

    let copy = Store::open_at(cache, &clone.database_dir()).unwrap();
    for n in 1..=20 {
        assert_eq!(get(&copy, n), Some(n), "record {n} in the clone");
    }
    put(&copy, 1, 100);
    put(&copy, 21, 21);
    let canonical = Store::open(cache).unwrap();
    assert_eq!(get(&canonical, 1), Some(1));
    assert_eq!(get(&canonical, 21), None);
    put(&canonical, 2, 200);
    put(&canonical, 22, 22);
    assert_eq!(get(&copy, 2), Some(2));
    assert_eq!(get(&copy, 22), None);

    // Each side closes, which flushes a table, and opens again.
    copy.close().unwrap();
    let copy = Store::open_at(cache, &clone.database_dir()).unwrap();
    assert_eq!(get(&canonical, 1), Some(1));
    assert_eq!(get(&canonical, 21), None);
    canonical.close().unwrap();
    let canonical = Store::open(cache).unwrap();
    for (store, side, own, other) in [
        (&copy, "clone", [(1, 100), (21, 21)], [(2, 2), (22, 0)]),
        (&canonical, "canonical", [(2, 200), (22, 22)], [
            (1, 1),
            (21, 0),
        ]),
    ] {
        for (n, value) in own.into_iter().chain(other) {
            let expected = (value != 0).then_some(value);
            assert_eq!(get(store, n), expected, "record {n} in the {side} store");
        }
        for n in 3..=20 {
            assert_eq!(get(store, n), Some(n), "record {n} in the {side} store");
        }
    }
    copy.close().unwrap();
    canonical.close().unwrap();
}

/// The holder details the tests write.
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

#[test]
fn each_portable_method_clones_and_keeps_both_sides_independent() {
    for method in PORTABLE {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_with_records(dir.path());
        let clone = create_clone_with(&cache, &details(), method).unwrap();
        assert_eq!(clone.method, method);
        match method {
            CloneMethod::HardLink => {
                assert!(clone.counts.linked > 0, "{clone:?}");
                assert!(clone.counts.copied > 0, "{clone:?}");
            },
            CloneMethod::Copy | CloneMethod::Reflink => {
                assert_eq!(clone.counts.linked, 0, "{clone:?}");
                assert_eq!(clone.counts.reflinked, 0, "{clone:?}");
            },
        }
        check_clone(&cache, &clone);
    }
}

#[test]
fn reflink_clones_where_the_file_system_supports_it() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_records(dir.path());
    let clone = create_clone(&cache, &details()).unwrap();
    if clone.method == CloneMethod::Reflink {
        assert_eq!(clone.counts.linked, 0, "{clone:?}");
        assert_eq!(clone.counts.copied, 0, "{clone:?}");
    } else {
        eprintln!(
            "notice: the file system of {} has no reflink; the clone fell back to {:?}",
            dir.path().display(),
            clone.method
        );
        assert_eq!(clone.method, CloneMethod::HardLink);
        assert_eq!(clone.counts.reflinked, 0, "{clone:?}");
    }
    check_clone(&cache, &clone);
}

#[test]
fn the_hard_link_method_links_only_table_files() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_records(dir.path());
    let source = cache.join(DATABASE_DIR);
    // A closed database has an empty log and may have no value log, so each of
    // `wal/`, `manifest/` and `vlog/` gets a file named like a table file, which must
    // still be copied: only `sstables/*.sst` is linked.
    for kept in ["wal", "manifest", "vlog"] {
        fs::create_dir_all(source.join(kept)).unwrap();
        fs::write(source.join(kept).join("00000000000000000099.sst"), kept).unwrap();
    }
    let clone = create_clone_with(&cache, &details(), CloneMethod::HardLink).unwrap();
    let names = files(&source);
    assert_eq!(names, files(&clone.database_dir()));
    let mut tables = 0_usize;
    let mut kept_files = 0_usize;
    for name in &names {
        let from = fs::metadata(source.join(name)).unwrap();
        let to = fs::metadata(clone.database_dir().join(name)).unwrap();
        let first = name.components().next().unwrap().as_os_str();
        let table = first == "sstables" && name.extension().is_some_and(|ext| ext == "sst");
        if table {
            tables += 1;
            assert_eq!(from.ino(), to.ino(), "{} is not linked", name.display());
        } else {
            assert_ne!(from.ino(), to.ino(), "{} is linked", name.display());
        }
        for kept in ["wal", "manifest", "vlog"] {
            if first == kept {
                kept_files += 1;
                assert_ne!(from.ino(), to.ino(), "{} is linked", name.display());
            }
        }
    }
    assert!(tables > 0, "the database has no table file: {names:?}");
    assert!(kept_files >= 3, "{names:?}");
}

#[test]
fn the_copy_method_shares_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_records(dir.path());
    let clone = create_clone_with(&cache, &details(), CloneMethod::Copy).unwrap();
    let source = cache.join(DATABASE_DIR);
    let names = files(&source);
    assert_eq!(names, files(&clone.database_dir()));
    for name in &names {
        let from = fs::metadata(source.join(name)).unwrap();
        let to = fs::metadata(clone.database_dir().join(name)).unwrap();
        assert_ne!(from.ino(), to.ino(), "{} is linked", name.display());
    }
}

#[test]
fn an_interrupted_creation_leaves_only_its_tmp_directory() {
    for stop_after in [0, 2, usize::MAX] {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_with_records(dir.path());
        clone::testing::stop_after_files(Some(stop_after));
        let result = create_clone_with(&cache, &details(), CloneMethod::Copy);
        clone::testing::stop_after_files(None);
        let Err(CloneError::Interrupted { path }) = result else {
            panic!("the creation was not interrupted: {result:?}");
        };
        let clones = cache.join(CLONES_DIR);
        let left: Vec<PathBuf> = fs::read_dir(&clones)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, vec![path.clone()], "after {stop_after} files");
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with(BUILDING_SUFFIX), "{name}");
        // The canonical database is untouched and a later creation succeeds.
        let clone = create_clone_with(&cache, &details(), CloneMethod::Copy).unwrap();
        check_clone(&cache, &clone);
    }
}

#[test]
fn a_cache_without_a_database_has_nothing_to_clone() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    fs::create_dir(&cache).unwrap();
    let result = create_clone(&cache, &details());
    assert!(
        matches!(result, Err(CloneError::MissingDatabase { ref path }) if *path == cache.join(DATABASE_DIR)),
        "{result:?}"
    );
    assert!(!cache.join(CLONES_DIR).exists());
}

/// A clone, made by any portable method, has the generation of its source.
#[test]
fn a_clone_has_the_generation_of_its_source() {
    for method in PORTABLE {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache_with_records(dir.path());
        let canonical = Store::open(&cache).unwrap();
        let generation = canonical.generation().unwrap();
        canonical.close().unwrap();
        assert!(generation.is_some());
        let clone = create_clone_with(&cache, &details(), method).unwrap();
        let copy = Store::open_clone(&cache, &clone.database_dir()).unwrap();
        assert_eq!(copy.generation().unwrap(), generation, "{method:?}");
        copy.close().unwrap();
    }
}

/// The work of the helper process, run by this test executable when a test starts it
/// with [`HELPER_VARIABLE`] set; in a normal test run it does nothing. It clones the
/// cache in `KIZZ_CACHE_DIR`, commits record 40 in its clone, reports the clone's
/// directory, and waits to be killed.
#[test]
fn helper_process() {
    if std::env::var_os(HELPER_VARIABLE).is_none() {
        return;
    }
    let cache = PathBuf::from(std::env::var_os("KIZZ_CACHE_DIR").unwrap());
    let clone = create_clone_with(&cache, &details(), CloneMethod::Copy).unwrap();
    let store = Store::open_clone(&cache, &clone.database_dir()).unwrap();
    put(&store, 40, 40);
    println!("{MARK}{}", clone.dir.display());
    loop {
        thread::park();
    }
}

/// A cache from [`cache_with_records`] in `root` with a live clone, which the
/// returned [`CacheClone`] holds and which wrote record 31, an orphaned clone, whose
/// directory is returned and which wrote record 30, and a `.tmp` directory of a
/// creation that stopped, whose path is returned.
fn cache_with_clones(root: &Path) -> (PathBuf, CacheClone, PathBuf, PathBuf) {
    let cache = cache_with_records(root);
    let live = create_clone_with(&cache, &details(), CloneMethod::Copy).unwrap();
    let store = Store::open_clone(&cache, &live.database_dir()).unwrap();
    put(&store, 31, 31);
    store.close().unwrap();
    let orphan = create_clone_with(&cache, &details(), CloneMethod::Copy).unwrap();
    let store = Store::open_clone(&cache, &orphan.database_dir()).unwrap();
    put(&store, 30, 30);
    store.close().unwrap();
    let orphan_dir = orphan.dir.clone();
    orphan.release();
    clone::testing::stop_after_files(Some(1));
    let stopped = create_clone_with(&cache, &details(), CloneMethod::Copy);
    clone::testing::stop_after_files(None);
    assert!(
        matches!(stopped, Err(CloneError::Interrupted { .. })),
        "the creation was not interrupted: {stopped:?}"
    );
    let mut building = orphans(&cache).unwrap().building;
    assert_eq!(building.len(), 1, "{building:?}");
    (cache, live, orphan_dir, building.pop().unwrap())
}

/// Recovery merges and deletes the orphaned clone, deletes the `.tmp` directory
/// unread, and leaves the live clone alone; a second recovery finds nothing.
#[test]
fn recovery_merges_orphans_and_leaves_a_live_clone_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, live, orphan_dir, building) = cache_with_clones(dir.path());
    let canonical = Store::open(&cache).unwrap();
    let recovery = recover(&cache, &canonical).unwrap();
    assert_eq!(recovery.clones.len(), 1, "{recovery:?}");
    let finished = &recovery.clones[0];
    assert_eq!(finished.dir, orphan_dir);
    assert!(
        matches!(finished.outcome, FinishOutcome::Merged(report) if report.applied == 1),
        "{finished:?}"
    );
    assert_eq!(recovery.building.removed, vec![building.clone()]);
    assert!(recovery.building.failed.is_empty(), "{recovery:?}");
    assert!(!orphan_dir.exists());
    assert!(!building.exists());
    assert!(live.dir.join(DATABASE_DIR).is_dir());
    assert_eq!(get(&canonical, 30), Some(30));
    assert_eq!(get(&canonical, 31), None);

    let again = recover(&cache, &canonical).unwrap();
    assert!(again.clones.is_empty(), "{again:?}");
    assert!(again.building.removed.is_empty(), "{again:?}");
    assert!(live.dir.join(DATABASE_DIR).is_dir());
    canonical.close().unwrap();
    live.delete().unwrap();
}

/// Discarding deletes the orphaned clone and the `.tmp` directory unread, and leaves
/// the live clone alone.
#[test]
fn discarding_deletes_orphans_unread_and_leaves_a_live_clone_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, live, orphan_dir, building) = cache_with_clones(dir.path());
    let discarded = discard_orphans(&cache).unwrap();
    assert_eq!(discarded.removed, vec![
        building.clone(),
        orphan_dir.clone()
    ]);
    assert!(discarded.failed.is_empty(), "{discarded:?}");
    assert!(!orphan_dir.exists());
    assert!(!building.exists());
    assert!(live.dir.join(DATABASE_DIR).is_dir());
    let canonical = Store::open(&cache).unwrap();
    assert_eq!(get(&canonical, 30), None);
    assert_eq!(get(&canonical, 31), None);
    canonical.close().unwrap();
    assert!(
        discard_orphans(&cache).unwrap().removed.is_empty(),
        "the live clone was discarded"
    );
    live.delete().unwrap();
}

/// The clone of a process killed with `SIGKILL` after its last commit is live while
/// the process runs; then recovery merges it, and a second recovery finds nothing.
#[test]
fn recovery_merges_the_clone_of_a_killed_process() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_records(dir.path());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
            "--quiet",
        ])
        .env_clear()
        .env(HELPER_VARIABLE, "1")
        .env("KIZZ_CACHE_DIR", &cache)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let reported = stdout
        .lines()
        .map(Result::unwrap)
        .find_map(|line| line.strip_prefix(MARK).map(PathBuf::from));
    let Some(clone_dir) = reported else {
        child.kill().ok();
        child.wait().ok();
        panic!("the helper process reported no clone");
    };
    let while_running = orphans(&cache).unwrap();
    assert!(while_running.clones.is_empty(), "{while_running:?}");
    // `Child::kill` sends SIGKILL: the clone's store is never closed.
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(clone_dir.is_dir());

    let canonical = Store::open(&cache).unwrap();
    let recovery = recover(&cache, &canonical).unwrap();
    assert_eq!(recovery.clones.len(), 1, "{recovery:?}");
    assert_eq!(recovery.clones[0].dir, clone_dir);
    assert!(
        matches!(recovery.clones[0].outcome, FinishOutcome::Merged(report) if report.applied == 1),
        "{recovery:?}"
    );
    assert!(!clone_dir.exists());
    assert_eq!(get(&canonical, 40), Some(40));
    let again = recover(&cache, &canonical).unwrap();
    assert!(again.clones.is_empty(), "{again:?}");
    assert!(again.building.removed.is_empty(), "{again:?}");
    canonical.close().unwrap();
}
