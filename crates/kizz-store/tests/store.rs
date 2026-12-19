// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The record store in temporary cache directories: persistence across closing,
//! reopening, and crashes; transactions; prefix scans; the schema version; the cache
//! identity; and sharing between threads.
//!
//! The crash test and the umask test run this test executable again in a helper
//! mode: [`helper_process`] does nothing in a normal test run, and opens the cache
//! that its explicit environment names when started with the helper variable set. It
//! reports on its standard output, in lines that start with [`MARK`].

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: threads of a scope share the store, and the tests assert, lock and \
              print"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CStr,
    fs,
    io::{BufRead as _, BufReader},
    mem::MaybeUninit,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use kizz_store::{
    AccessBits, Attribute, Attributes, BuildId, CacheIdentity, Capture, ContentHash, DATABASE_DIR,
    DeleteMarker, DeletedKey, DestinationRecord, EntryCounts, Family, FileMeta, IdentityDifference,
    IdentityKey, IdentityPart, Inventory, JournalChange, JournalEntry, KernelRecord, LastWriter,
    LearnedOrder, MachineStateRecord, MemoryRecord, Observation, Owner, PathKey, PathState,
    PositionKey, ProgramPath, Record, RecordedOutput, ResetMarker, RunReason, SCHEMA_VERSION,
    SchemaKey, SchemaVersion, SourceContent, SourceKey, SourceRecord, Stamp, StepExit, StepKey,
    StepPosition, StepRecord, StepSpecRecord, Store, StoreError, TaskId, TaskRecord, Times,
    Validator, Verdict, WrittenBy, database_key, path_prefix,
};

/// The variable that selects the helper mode of this test executable.
const HELPER_VARIABLE: &str = "KIZZ_STORE_TEST_HELPER";
/// The variable that names the cache directory of a helper.
const CACHE_VARIABLE: &str = "KIZZ_STORE_TEST_CACHE";
/// The start of every line a helper reports.
const MARK: &str = "kizz-store-helper\t";

/// A step record whose fields all derive from `n`, owned by two tasks.
fn step_record(n: u8) -> StepRecord {
    StepRecord {
        spec: StepSpecRecord {
            program_hash: ContentHash([n; 32]),
            cwd: PathBuf::from(format!("/w/{n}")),
            argv: vec!["tool".to_owned(), n.to_string()],
            env: [("N".to_owned(), n.to_string())].into(),
            stdin: None,
            capture: Capture::Split,
            stream: false,
            always: false,
            untraced: false,
            interactive: false,
            ignore: Vec::new(),
            track: Vec::new(),
            timestamps: n % 2 == 1,
            expect: None,
            occurrence: u32::from(n),
            machine: if n % 2 == 1 {
                vec!["kernel".to_owned()]
            } else {
                Vec::new()
            },
            stdin_bytes: None,
            stdin_file: None,
            inline_shell_reason: None,
        },
        program: Some(ProgramPath(PathBuf::from("/bin/tool"))),
        observations: vec![
            Observation {
                path: PathBuf::from(format!("/w/{n}/input")),
                access: AccessBits(AccessBits::READ | AccessBits::XATTR),
                tracked: false,
                state: PathState::File {
                    meta: FileMeta {
                        size: u64::from(n),
                        mtime_nanos: i64::from(n),
                        ctime_nanos: i64::from(n),
                        inode: u64::from(n),
                        device: 1,
                        mode: 0o100_644,
                        owner: Owner {
                            uid: u32::from(n),
                            gid: 100,
                        },
                    },
                    hash: Some(ContentHash([n; 32])),
                },
                attributes: Some(Attributes {
                    own: Some(vec![Attribute {
                        name: format!("user.{n}").into_bytes(),
                        hash: ContentHash([n; 32]),
                    }]),
                    pointee: None,
                }),
            },
            Observation {
                path: PathBuf::from(format!("/w/{n}")),
                access: AccessBits(AccessBits::PROBE),
                tracked: false,
                state: PathState::Directory {
                    mode: 0o040_755,
                    owner: Owner {
                        uid: u32::from(n),
                        gid: 100,
                    },
                    listing: None,
                    times: Times {
                        mtime_nanos: i64::from(n),
                        ctime_nanos: -1,
                    },
                },
                attributes: None,
            },
        ],
        ignored: u64::from(n),
        exit: StepExit::Exited { code: i32::from(n) },
        output: RecordedOutput::Split {
            stdout: vec![n; 3],
            stderr: Vec::new(),
        },
        duration_nanos: u64::from(n),
        run_started: u64::from(n),
        reason: RunReason::NeverRun,
        recorded_at_nanos: u64::from(n),
        failure: None,
        not_cached: None,
        owners: [task(&format!("/w/{n}"), u32::from(n)), task("/w/shared", 0)].into(),
        unknown_system_calls: Vec::new(),
        connections: Vec::new(),
        machine: machine_state(n),
        rewritten: Vec::new(),
        outputs: None,
        run_finished: Stamp::from_millis(u64::from(n)),
        last_hit: None,
        total_runs: u64::from(n),
        cumulative_run_time: u64::from(n),
        total_hits: u64::from(n),
        lookups: None,
        refused_sockets: None,
    }
}

/// A machine state with the kernel and the memory, which vary with `n`.
fn machine_state(n: u8) -> MachineStateRecord {
    MachineStateRecord {
        kernel: Some(KernelRecord {
            release: format!("6.{n}.0"),
            version: "#1".to_owned(),
        }),
        memory: Some(MemoryRecord {
            total: u64::from(n),
            available: u64::from(n),
        }),
        ..MachineStateRecord::default()
    }
}

/// A task in `<dir>/kizz.md`.
fn task(
    dir: &str,
    index: u32,
) -> TaskId {
    TaskId {
        file: PathBuf::from(dir).join("kizz.md"),
        index,
    }
}

/// A task record whose hash derives from `n`.
fn task_record(n: u8) -> TaskRecord {
    TaskRecord {
        program_hash: [n; 32],
        succeeded: n.is_multiple_of(2),
        build: BuildId::from_millis(u64::from(n)),
        steps: 1,
        line: u32::from(n),
        heading: None,
        targets: vec!["ci".to_owned()],
        block: ContentHash([n; 32]),
        modules: Vec::new(),
        fetches: Vec::new(),
        name: Some(format!("task-{n}")),
    }
}

/// The step position of the step whose key derives from `n`, found cached.
fn step_position(n: u8) -> StepPosition {
    StepPosition {
        step: StepKey([n; 32]),
        build: BuildId::from_millis(u64::from(n)),
        verdict: Verdict::Cached,
        carried: Vec::new(),
    }
}

/// The work of a helper mode, run by this test executable when a test starts it with
/// [`HELPER_VARIABLE`] set. In a normal test run it does nothing.
///
/// The mode `crash` commits three step records, writes a fourth without committing
/// it, reports `committed`, and then waits to be killed. The mode `stamp` opens the
/// cache, which creates and stamps a new database, closes it, and reports `stamped`.
#[test]
fn helper_process() {
    let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
        return;
    };
    let cache = PathBuf::from(std::env::var_os(CACHE_VARIABLE).unwrap());
    let store = Store::open(&cache).unwrap();
    if mode == "stamp" {
        store.close().unwrap();
        println!("{MARK}stamped");
        return;
    }
    assert_eq!(mode, "crash");
    let mut txn = store.write().unwrap();
    for n in 1..=3 {
        txn.put(&StepKey([n; 32]), &step_record(n)).unwrap();
    }
    txn.commit().unwrap();
    let mut pending = store.write().unwrap();
    pending.put(&StepKey([4; 32]), &step_record(4)).unwrap();
    println!("{MARK}committed");
    loop {
        thread::park();
    }
}

#[test]
fn records_survive_closing_and_reopening_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let store = Store::open(&cache).unwrap();
    assert_eq!(store.path(), cache.join(DATABASE_DIR));
    let mut txn = store.write().unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    let mut unowned = step_record(2);
    unowned.owners.clear();
    txn.put(&StepKey([2; 32]), &unowned).unwrap();
    txn.put(&task("/w/a", 0), &task_record(2)).unwrap();
    txn.put(&PathKey(PathBuf::from("/w/a/out")), &LastWriter {
        task: task("/w/a", 0),
        by: WrittenBy::Step {
            step: StepKey([1; 32]),
            position: 0,
        },
        build: BuildId::from_millis(1),
        written_at_nanos: 1,
    })
    .unwrap();
    txn.put(&PathKey(PathBuf::from("/w/a/notes")), &LastWriter {
        task: task("/w/a", 0),
        by: WrittenBy::Program,
        build: BuildId::from_millis(1),
        written_at_nanos: 2,
    })
    .unwrap();
    txn.put(&task("/w/b", 0), &LearnedOrder {
        producers: [task("/w/a", 0)].into(),
        ..LearnedOrder::default()
    })
    .unwrap();
    txn.put(
        &PositionKey {
            task: task("/w/a", 0),
            position: 0,
        },
        &step_position(1),
    )
    .unwrap();
    txn.commit().unwrap();
    store.close().unwrap();

    let store = Store::open(&cache).unwrap();
    let txn = store.read().unwrap();
    let owned = txn.get::<StepRecord>(&StepKey([1; 32])).unwrap();
    assert_eq!(owned, Some(step_record(1)));
    assert_eq!(
        owned.map(|record| record.owners.into_iter().collect::<Vec<_>>()),
        Some(vec![task("/w/1", 1), task("/w/shared", 0)])
    );
    assert_eq!(txn.get(&StepKey([2; 32])).unwrap(), Some(unowned));
    assert_eq!(txn.get(&task("/w/a", 0)).unwrap(), Some(task_record(2)));
    assert_eq!(
        txn.get::<LastWriter>(&PathKey(PathBuf::from("/w/a/out")))
            .unwrap()
            .map(|writer| writer.by),
        Some(WrittenBy::Step {
            step: StepKey([1; 32]),
            position: 0,
        })
    );
    assert_eq!(
        txn.get::<LastWriter>(&PathKey(PathBuf::from("/w/a/notes")))
            .unwrap(),
        Some(LastWriter {
            task: task("/w/a", 0),
            by: WrittenBy::Program,
            build: BuildId::from_millis(1),
            written_at_nanos: 2,
        })
    );
    assert_eq!(
        txn.get::<LearnedOrder>(&task("/w/b", 0)).unwrap(),
        Some(LearnedOrder {
            producers: [task("/w/a", 0)].into(),
            ..LearnedOrder::default()
        })
    );
    assert_eq!(
        txn.get::<StepPosition>(&PositionKey {
            task: task("/w/a", 0),
            position: 0,
        })
        .unwrap(),
        Some(step_position(1))
    );
    assert_eq!(
        txn.get::<SchemaVersion>(&SchemaKey).unwrap(),
        Some(SchemaVersion {
            version: SCHEMA_VERSION,
        })
    );
    drop(txn);
    store.close().unwrap();
}

#[test]
fn committed_records_survive_a_crash_and_uncommitted_ones_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
            "--quiet",
        ])
        .env_clear()
        .env(HELPER_VARIABLE, "crash")
        .env(CACHE_VARIABLE, &cache)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let reported = stdout
        .lines()
        .map(Result::unwrap)
        .find_map(|line| line.strip_prefix(MARK).map(str::to_owned));
    assert_eq!(reported.as_deref(), Some("committed"));
    // `Child::kill` sends SIGKILL: the store is never closed.
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Store::open(&cache).unwrap();
    let txn = store.read().unwrap();
    for n in 1..=3 {
        assert_eq!(txn.get(&StepKey([n; 32])).unwrap(), Some(step_record(n)));
    }
    assert_eq!(txn.get::<StepRecord>(&StepKey([4; 32])).unwrap(), None);
    drop(txn);
    store.close().unwrap();
}

#[test]
fn an_uncommitted_transaction_leaves_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.put(&task("/w/a", 0), &task_record(1)).unwrap();
    // A transaction sees its own writes before it commits.
    assert_eq!(txn.get(&StepKey([1; 32])).unwrap(), Some(step_record(1)));
    drop(txn);

    let txn = store.read().unwrap();
    assert_eq!(txn.get::<StepRecord>(&StepKey([1; 32])).unwrap(), None);
    assert_eq!(txn.get::<TaskRecord>(&task("/w/a", 0)).unwrap(), None);
    drop(txn);
    store.close().unwrap();

    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(txn.scan::<StepRecord>(b"").unwrap(), Vec::new());
    assert_eq!(txn.scan::<TaskRecord>(b"").unwrap(), Vec::new());
}

#[test]
fn a_committed_transaction_is_all_or_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();

    // Both transactions start from the same snapshot and write the same step record.
    let mut first = store.write().unwrap();
    let mut second = store.write().unwrap();
    first.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    first.put(&task("/w/a", 0), &task_record(1)).unwrap();
    second.put(&StepKey([1; 32]), &step_record(2)).unwrap();
    second.put(&task("/w/b", 0), &task_record(2)).unwrap();
    second.put(&StepKey([2; 32]), &step_record(2)).unwrap();

    first.commit().unwrap();
    assert!(matches!(second.commit(), Err(StoreError::Conflict)));

    // Every record of the first is there, and none of the second.
    let txn = store.read().unwrap();
    assert_eq!(txn.get(&StepKey([1; 32])).unwrap(), Some(step_record(1)));
    assert_eq!(txn.get(&task("/w/a", 0)).unwrap(), Some(task_record(1)));
    assert_eq!(txn.get::<TaskRecord>(&task("/w/b", 0)).unwrap(), None);
    assert_eq!(txn.get::<StepRecord>(&StepKey([2; 32])).unwrap(), None);
    drop(txn);
    store.close().unwrap();

    // The same holds after reopening.
    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(txn.scan::<StepRecord>(b"").unwrap(), vec![(
        StepKey([1; 32]),
        step_record(1)
    )]);
    assert_eq!(txn.scan::<TaskRecord>(b"").unwrap(), vec![(
        task("/w/a", 0),
        task_record(1)
    )]);
}

#[test]
fn a_prefix_scan_returns_exactly_the_records_under_the_prefix_in_key_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    // Written out of order, with neighbors that share a textual prefix, and records
    // of other families keyed by the same paths.
    let tasks = [
        task("/w/b", 0),
        task("/w/a/sub", 1),
        task("/w/ab", 0),
        task("/w/a", 2),
        task("/w", 0),
        task("/w/a", 0),
        task("/w/a/sub", 0),
    ];
    for (n, id) in (1..).zip(&tasks) {
        txn.put(id, &task_record(n)).unwrap();
        txn.put(id, &LearnedOrder {
            producers: [id.clone()].into(),
            ..LearnedOrder::default()
        })
        .unwrap();
    }
    txn.put(&task("/w/a", 1), &task_record(99)).unwrap();
    txn.commit().unwrap();
    let mut txn = store.write().unwrap();
    txn.delete::<TaskRecord>(&task("/w/a", 1)).unwrap();
    txn.commit().unwrap();

    let txn = store.read().unwrap();
    let under_a: Vec<TaskId> = txn
        .scan::<TaskRecord>(&path_prefix(Path::new("/w/a")))
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(under_a, vec![
        task("/w/a", 0),
        task("/w/a", 2),
        task("/w/a/sub", 0),
        task("/w/a/sub", 1),
    ]);

    let all: Vec<(TaskId, TaskRecord)> = txn.scan::<TaskRecord>(b"").unwrap();
    let mut expected: Vec<(TaskId, TaskRecord)> = (1..)
        .zip(&tasks)
        .map(|(n, id)| (id.clone(), task_record(n)))
        .collect();
    // Keys sort by their bytes.
    expected.sort_by_key(|(id, _)| id.key_prefix());
    assert_eq!(all, expected);

    // The positions of one task, and nothing of a task whose path extends it.
    let mut write = store.write().unwrap();
    for (position, step) in [(2, 3), (0, 1), (256, 4), (1, 2)] {
        write
            .put(
                &PositionKey {
                    task: task("/w/a", 0),
                    position,
                },
                &step_position(step),
            )
            .unwrap();
    }
    write
        .put(
            &PositionKey {
                task: task("/w/a", 1),
                position: 0,
            },
            &step_position(9),
        )
        .unwrap();
    write.commit().unwrap();
    let txn = store.read().unwrap();
    let positions: Vec<(u32, u8)> = txn
        .scan::<StepPosition>(&task("/w/a", 0).key_prefix())
        .unwrap()
        .into_iter()
        .map(|(key, record)| (key.position, record.step.0[0]))
        .collect();
    assert_eq!(positions, vec![(0, 1), (1, 2), (2, 3), (256, 4)]);
}

#[test]
fn a_schema_version_mismatch_is_refused_and_the_cache_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    let other = SCHEMA_VERSION.checked_add(1).unwrap();
    txn.put(&SchemaKey, &SchemaVersion { version: other })
        .unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.commit().unwrap();
    store.close().unwrap();

    for _ in 0..2 {
        match Store::open(dir.path()) {
            Err(StoreError::SchemaMismatch {
                path,
                found,
                expected,
            }) => {
                assert_eq!(path, dir.path().join(DATABASE_DIR));
                assert_eq!(found, other);
                assert_eq!(expected, SCHEMA_VERSION);
            },
            other => panic!("expected a schema mismatch, got {other:?}"),
        }
    }
    let message = Store::open(dir.path()).unwrap_err().to_string();
    assert!(
        message.contains(&format!("schema version {other}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("schema version {SCHEMA_VERSION}")),
        "{message}"
    );
    assert!(message.contains("kizz cache reset --all"), "{message}");
}

/// A cache of version 30, the version before step records carried their step
/// metadata, is refused by this kizz with the message that names both versions and
/// the reset command, and it is kept; the inventory of `kizz cache reset --all`
/// still counts it, and a wipe empties it.
#[test]
fn a_version_30_cache_is_refused_with_both_versions_and_the_reset_command() {
    assert_eq!(SCHEMA_VERSION, 31);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    txn.put(&SchemaKey, &SchemaVersion { version: 30 }).unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.commit().unwrap();
    store.close().unwrap();

    let error = Store::open(dir.path()).unwrap_err();
    let message = error.to_string();
    assert!(
        matches!(error, StoreError::SchemaMismatch {
            found: 30,
            expected: 31,
            ..
        }),
        "{error:?}"
    );
    assert_eq!(
        message,
        format!(
            "the cache database at `{}` has schema version 30, but this kizz uses schema \
             version 31; run `kizz cache reset --all` to wipe the cache",
            dir.path().join(DATABASE_DIR).display()
        )
    );
    let inventory = Store::inventory(dir.path()).unwrap();
    assert_eq!(inventory.schema_version, Some(30));
    assert_eq!(inventory.entries.steps, 1);
    Store::wipe(dir.path()).unwrap();
    assert_eq!(Store::inventory(dir.path()).unwrap(), Inventory::default());
    Store::open(dir.path()).unwrap().close().unwrap();
}

/// The inventory counts every family and the distinct tasks of a cache of another
/// schema version without decoding a record, and a wipe empties it, so the next open
/// creates an empty database with the current version. A cache without a database
/// has no entries, and neither the inventory nor the wipe creates one.
#[test]
fn the_inventory_counts_any_cache_and_a_wipe_empties_it() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Store::inventory(dir.path()).unwrap(), Inventory::default());
    Store::wipe(dir.path()).unwrap();
    assert!(!dir.path().join(DATABASE_DIR).exists());

    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    let other = SCHEMA_VERSION.checked_add(1).unwrap();
    txn.put(&SchemaKey, &SchemaVersion { version: other })
        .unwrap();
    for n in 1..=3 {
        txn.put(&StepKey([n; 32]), &step_record(n)).unwrap();
    }
    txn.put(&task("/w/a", 0), &task_record(1)).unwrap();
    txn.put(&task("/w/b", 0), &LearnedOrder {
        producers: [task("/w/a", 0)].into(),
        ..LearnedOrder::default()
    })
    .unwrap();
    for (id, position) in [
        (task("/w/a", 0), 0),
        (task("/w/a", 0), 1),
        (task("/w/c", 2), 0),
    ] {
        txn.put(&PositionKey { task: id, position }, &step_position(1))
            .unwrap();
    }
    txn.put(&PathKey(PathBuf::from("/w/a/out")), &LastWriter {
        task: task("/w/a", 0),
        by: WrittenBy::Step {
            step: StepKey([1; 32]),
            position: 0,
        },
        build: BuildId::from_millis(1),
        written_at_nanos: 1,
    })
    .unwrap();
    txn.commit().unwrap();
    store.close().unwrap();

    let inventory = Store::inventory(dir.path()).unwrap();
    assert_eq!(inventory, Inventory {
        entries: EntryCounts {
            tasks: 3,
            steps: 3,
            shared_steps: 0,
            positions: 3,
            task_records: 1,
            orders: 1,
            writers: 1,
            sources: 0,
            destinations: 0,
        },
        schema_version: Some(other),
        identity: Some(CacheIdentity::current()),
        fetch_dir: false,
    });
    assert!(!inventory.entries.is_empty());
    // Counting changed nothing: the cache is still refused.
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::SchemaMismatch { .. })
    ));

    Store::wipe(dir.path()).unwrap();
    assert!(!dir.path().join(DATABASE_DIR).exists());
    assert_eq!(Store::inventory(dir.path()).unwrap(), Inventory::default());
    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(
        txn.get::<SchemaVersion>(&SchemaKey).unwrap(),
        Some(SchemaVersion {
            version: SCHEMA_VERSION,
        })
    );
    assert_eq!(txn.scan::<StepRecord>(b"").unwrap(), Vec::new());
    drop(txn);
    store.close().unwrap();
    assert_eq!(Store::inventory(dir.path()).unwrap(), Inventory {
        entries: EntryCounts::default(),
        schema_version: Some(SCHEMA_VERSION),
        identity: Some(CacheIdentity::current()),
        fetch_dir: false,
    });
}

#[test]
fn threads_of_one_process_share_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    thread::scope(|scope| {
        for worker in 0..4_u8 {
            let store = &store;
            scope.spawn(move || {
                for n in 0..25_u8 {
                    let mut key = [worker; 32];
                    key[1] = n;
                    let mut txn = store.write().unwrap();
                    txn.put(&StepKey(key), &step_record(n)).unwrap();
                    txn.commit().unwrap();
                }
            });
        }
    });
    let txn = store.read().unwrap();
    let records = txn.scan::<StepRecord>(b"").unwrap();
    assert_eq!(records.len(), 100);
    for (key, record) in records {
        assert_eq!(record, step_record(key.0[1]));
    }
}

/// Two stores on one cache root, one with the canonical database and one with its
/// database in a sibling directory, see each other's content files and output files
/// under the cache root and not each other's records; opening the sibling store
/// creates no `db` directory.
#[test]
fn a_database_apart_from_the_cache_root_shares_its_files_and_not_its_records() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let sibling = dir.path().join("clone").join("db");

    let apart = Store::open_at(&cache, &sibling).unwrap();
    assert_eq!(apart.path(), sibling);
    assert_eq!(apart.cache_dir(), cache);
    assert!(!cache.join(DATABASE_DIR).exists());
    assert_eq!(apart.fetch_files().root(), cache.join("fetch"));
    let fetched = apart
        .fetch_files()
        .write(&mut &b"fetched by the sibling"[..])
        .unwrap();
    let source = dir.path().join("output");
    fs::write(&source, b"written by the sibling").unwrap();
    let (output, _) = apart.output_files().store_file(&source).unwrap();
    assert!(
        apart
            .output_files()
            .content_path(&output)
            .starts_with(cache.join("outputs"))
    );
    let mut txn = apart.write().unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.commit().unwrap();

    let canonical = Store::open(&cache).unwrap();
    assert_eq!(canonical.path(), cache.join(DATABASE_DIR));
    assert!(canonical.fetch_files().contains(&fetched.hashes.blake3));
    assert!(canonical.output_files().has(&output));
    let mut txn = canonical.write().unwrap();
    assert_eq!(txn.get::<StepRecord>(&StepKey([1; 32])).unwrap(), None);
    txn.put(&StepKey([2; 32]), &step_record(2)).unwrap();
    txn.commit().unwrap();

    let txn = apart.read().unwrap();
    assert_eq!(
        txn.get::<StepRecord>(&StepKey([1; 32])).unwrap(),
        Some(step_record(1))
    );
    assert_eq!(txn.get::<StepRecord>(&StepKey([2; 32])).unwrap(), None);
    drop(txn);
    canonical.close().unwrap();
    apart.close().unwrap();

    let apart = Store::open_at(&cache, &sibling).unwrap();
    let txn = apart.read().unwrap();
    assert_eq!(
        txn.get::<StepRecord>(&StepKey([1; 32])).unwrap(),
        Some(step_record(1))
    );
    drop(txn);
    apart.close().unwrap();
}

/// The pairs of full database keys and changes of a journal.
fn changes(journal: Vec<(Vec<u8>, Stamp, JournalEntry)>) -> Vec<(Vec<u8>, JournalChange)> {
    journal
        .into_iter()
        .map(|(key, _, JournalEntry { change })| (key, change))
        .collect()
}

/// A clone's commit journals exactly the keys it put and deleted, in key order; a
/// transaction dropped without a commit adds nothing.
#[test]
fn a_clone_journals_exactly_the_keys_a_commit_put_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let clone = Store::open_clone(&cache, &dir.path().join("clone").join("db")).unwrap();
    assert!(clone.is_clone());
    assert_eq!(changes(clone.journal().unwrap()), Vec::new());

    let mut txn = clone.write().unwrap();
    txn.put(&StepKey([2; 32]), &step_record(2)).unwrap();
    txn.put(&task("/w/a", 0), &task_record(1)).unwrap();
    txn.delete::<StepRecord>(&StepKey([1; 32])).unwrap();
    txn.commit().unwrap();

    let mut dropped = clone.write().unwrap();
    dropped.put(&StepKey([3; 32]), &step_record(3)).unwrap();
    dropped.delete::<TaskRecord>(&task("/w/b", 0)).unwrap();
    drop(dropped);

    let mut expected = vec![
        (
            database_key::<StepRecord>(&StepKey([1; 32])),
            JournalChange::Deleted,
        ),
        (
            database_key::<StepRecord>(&StepKey([2; 32])),
            JournalChange::Written,
        ),
        (
            database_key::<TaskRecord>(&task("/w/a", 0)),
            JournalChange::Written,
        ),
    ];
    expected.sort();
    assert_eq!(changes(clone.journal().unwrap()), expected);
    clone.close().unwrap();
}

/// A key written and later deleted has one entry that says deleted, and the
/// reverse says written, whether the changes are in one transaction or in two.
#[test]
fn the_journal_keeps_the_last_change_of_each_key() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let clone = Store::open_clone(&cache, &dir.path().join("clone").join("db")).unwrap();
    let written_then_deleted = database_key::<StepRecord>(&StepKey([1; 32]));
    let deleted_then_written = database_key::<StepRecord>(&StepKey([2; 32]));
    let across_then_deleted = database_key::<StepRecord>(&StepKey([3; 32]));
    let across_then_written = database_key::<StepRecord>(&StepKey([4; 32]));

    let mut txn = clone.write().unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.delete::<StepRecord>(&StepKey([1; 32])).unwrap();
    txn.delete::<StepRecord>(&StepKey([2; 32])).unwrap();
    txn.put(&StepKey([2; 32]), &step_record(2)).unwrap();
    txn.put(&StepKey([3; 32]), &step_record(3)).unwrap();
    txn.delete::<StepRecord>(&StepKey([4; 32])).unwrap();
    txn.commit().unwrap();
    let mut txn = clone.write().unwrap();
    txn.delete::<StepRecord>(&StepKey([3; 32])).unwrap();
    txn.put(&StepKey([4; 32]), &step_record(4)).unwrap();
    txn.commit().unwrap();

    assert_eq!(changes(clone.journal().unwrap()), vec![
        (written_then_deleted, JournalChange::Deleted),
        (deleted_then_written, JournalChange::Written),
        (across_then_deleted, JournalChange::Deleted),
        (across_then_written, JournalChange::Written),
    ]);
    clone.close().unwrap();
}

/// A clone that is dropped without `close`, the stand-in for a crash, still has
/// every journal entry of every committed transaction when it is reopened.
#[test]
fn the_journal_survives_a_clone_dropped_without_closing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let database = dir.path().join("clone").join("db");
    let clone = Store::open_clone(&cache, &database).unwrap();
    for n in 1..=3 {
        let mut txn = clone.write().unwrap();
        txn.put(&StepKey([n; 32]), &step_record(n)).unwrap();
        txn.commit().unwrap();
    }
    let mut txn = clone.write().unwrap();
    txn.delete::<StepRecord>(&StepKey([2; 32])).unwrap();
    txn.commit().unwrap();
    drop(clone);

    let clone = Store::open_clone(&cache, &database).unwrap();
    assert_eq!(changes(clone.journal().unwrap()), vec![
        (
            database_key::<StepRecord>(&StepKey([1; 32])),
            JournalChange::Written,
        ),
        (
            database_key::<StepRecord>(&StepKey([2; 32])),
            JournalChange::Deleted,
        ),
        (
            database_key::<StepRecord>(&StepKey([3; 32])),
            JournalChange::Written,
        ),
    ]);
    clone.close().unwrap();
}

/// A store on the canonical database, or on another directory opened with
/// `open_at`, writes no journal entry after any sequence of commits.
#[test]
fn a_canonical_store_writes_no_journal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    for store in [
        Store::open(&cache).unwrap(),
        Store::open_at(&cache, &dir.path().join("apart")).unwrap(),
    ] {
        assert!(!store.is_clone());
        let mut txn = store.write().unwrap();
        txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
        txn.put(&task("/w/a", 0), &task_record(1)).unwrap();
        txn.commit().unwrap();
        let mut txn = store.write().unwrap();
        txn.delete::<StepRecord>(&StepKey([1; 32])).unwrap();
        txn.put(&StepKey([2; 32]), &step_record(2)).unwrap();
        txn.commit().unwrap();
        assert_eq!(changes(store.journal().unwrap()), Vec::new());
        store.close().unwrap();
    }
}

/// Journaling changes no record's bytes and no schema version, and the inventory
/// counts no journal entry.
#[test]
fn the_journal_changes_no_record_and_no_count() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let plain = Store::open(&dir.path().join("plain")).unwrap();
    let clone = Store::open_clone(&cache, &cache.join(DATABASE_DIR)).unwrap();
    for store in [&plain, &clone] {
        let mut txn = store.write().unwrap();
        txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
        txn.put(&task("/w/a", 0), &task_record(1)).unwrap();
        txn.commit().unwrap();
    }
    for store in [&plain, &clone] {
        let txn = store.read().unwrap();
        assert_eq!(txn.get(&StepKey([1; 32])).unwrap(), Some(step_record(1)));
        assert_eq!(
            txn.get::<SchemaVersion>(&SchemaKey).unwrap(),
            Some(SchemaVersion {
                version: SCHEMA_VERSION,
            })
        );
    }
    assert_eq!(changes(clone.journal().unwrap()).len(), 2);
    plain.close().unwrap();
    clone.close().unwrap();

    let inventory = Store::inventory(&cache).unwrap();
    assert_eq!(inventory.entries.steps, 1);
    assert_eq!(inventory.entries.task_records, 1);
    assert_eq!(inventory.entries.tasks, 1);
    assert_eq!(
        inventory.entries,
        Store::inventory(&dir.path().join("plain")).unwrap().entries
    );
}

/// Writes `record` at `key` twice, in two transactions, and checks that it
/// round-trips with a stamp each time, that the raw read gives the same stamp and
/// the record's own bytes without decoding it, and that the two values differ only
/// in their stamps, the second larger.
fn check_stamped<R: Record + PartialEq + std::fmt::Debug>(
    store: &Store,
    key: &R::Key,
    record: &R,
) -> HelperResult {
    let full_key = database_key::<R>(key);
    let mut values = Vec::new();
    for _ in 0..2 {
        let mut txn = store.write()?;
        txn.put(key, record)?;
        txn.commit()?;
        let txn = store.read()?;
        let (stamp, read) = txn.get_stamped::<R>(key)?.ok_or("no stamped record")?;
        assert_eq!(&read, record, "{}", R::FAMILY);
        assert_eq!(txn.get::<R>(key)?.as_ref(), Some(record));
        let raw = txn.get_raw(&full_key)?.ok_or("no raw value")?;
        assert_eq!(raw.stamp, stamp, "{}", R::FAMILY);
        assert_eq!(raw.record, minicbor::to_vec(record)?, "{}", R::FAMILY);
        values.push(raw);
    }
    let [first, second] = values.as_slice() else {
        return Err(format!("two values of a {}", R::FAMILY).into());
    };
    assert!(first.stamp < second.stamp, "{}", R::FAMILY);
    assert_eq!(first.record, second.record, "{}", R::FAMILY);
    Ok(())
}

/// Every record of every family outside `meta/` round-trips with a stamp, and two
/// puts of the same record differ only in their stamps, except a step record,
/// whose stamp is always the later of its `run_finished` and `last_hit`; the
/// journal's entries carry stamps too.
#[test]
fn every_value_outside_meta_round_trips_with_a_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let store = Store::open_clone(&cache, &dir.path().join("clone").join("db")).unwrap();
    let mut step = step_record(1);
    for hit in [None, Some(Stamp::from_millis(7))] {
        step.last_hit = hit;
        let mut txn = store.write().unwrap();
        txn.put(&StepKey([1; 32]), &step).unwrap();
        txn.commit().unwrap();
        let txn = store.read().unwrap();
        let (stamp, read) = txn
            .get_stamped::<StepRecord>(&StepKey([1; 32]))
            .unwrap()
            .unwrap();
        assert_eq!(read, step);
        assert_eq!(stamp, hit.unwrap_or(step.run_finished));
        assert_eq!(stamp, step.stamp());
    }
    check_stamped(
        &store,
        &PositionKey {
            task: task("/w/a", 0),
            position: 0,
        },
        &step_position(1),
    )
    .unwrap();
    check_stamped(&store, &task("/w/a", 0), &task_record(1)).unwrap();
    check_stamped(&store, &PathKey(PathBuf::from("/w/a/out")), &LastWriter {
        task: task("/w/a", 0),
        by: WrittenBy::Program,
        build: BuildId::from_millis(1),
        written_at_nanos: 1,
    })
    .unwrap();
    check_stamped(&store, &task("/w/b", 0), &LearnedOrder {
        producers: [task("/w/a", 0)].into(),
        ..LearnedOrder::default()
    })
    .unwrap();
    check_stamped(
        &store,
        &SourceKey("https://example.com/a.txt".to_owned()),
        &SourceRecord {
            validator: Validator::none(),
            revision: Some("v1".to_owned()),
            checked_at_nanos: 1,
            content: SourceContent::Tree {
                entries: BTreeMap::new(),
            },
        },
    )
    .unwrap();
    check_stamped(
        &store,
        &PathKey(PathBuf::from("/w/mirror")),
        &DestinationRecord {
            source: "https://example.com/a.txt".to_owned(),
            files: BTreeMap::new(),
            created_dirs: BTreeSet::new(),
        },
    )
    .unwrap();
    let txn = store.read().unwrap();
    let journal = txn.scan_stamped::<JournalEntry>(b"").unwrap();
    assert_eq!(journal.len(), 7);
    drop(txn);
    store.close().unwrap();
}

/// A caller's stamp is kept; the `meta/` family carries none, so asking for its
/// stamp, or giving it one, is an error; a raw read of a missing key is `None`.
#[test]
fn a_given_stamp_is_kept_and_meta_values_have_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let given = Stamp::from_millis(5);
    let mut txn = store.write().unwrap();
    txn.put_stamped(&StepKey([1; 32]), &step_record(1), given)
        .unwrap();
    assert!(matches!(
        txn.put_stamped(&SchemaKey, &SchemaVersion { version: 1 }, given),
        Err(StoreError::NotStamped { .. })
    ));
    txn.commit().unwrap();

    let txn = store.read().unwrap();
    assert_eq!(
        txn.get_stamped::<StepRecord>(&StepKey([1; 32])).unwrap(),
        Some((given, step_record(1)))
    );
    assert_eq!(
        txn.get_raw(&database_key::<StepRecord>(&StepKey([1; 32])))
            .unwrap()
            .map(|raw| raw.stamp),
        Some(given)
    );
    assert_eq!(
        txn.get_raw(&database_key::<StepRecord>(&StepKey([2; 32])))
            .unwrap(),
        None
    );
    assert!(matches!(
        txn.get_stamped::<SchemaVersion>(&SchemaKey),
        Err(StoreError::NotStamped { .. })
    ));
    assert!(matches!(
        txn.get_raw(&database_key::<SchemaVersion>(&SchemaKey)),
        Err(StoreError::NotStamped { .. })
    ));
    assert!(matches!(
        txn.get_raw(b"nothing/1"),
        Err(StoreError::NotStamped { .. })
    ));
    assert!(matches!(
        txn.scan_stamped::<SchemaVersion>(b""),
        Err(StoreError::NotStamped { .. })
    ));
    // The schema version is still stored bare.
    assert_eq!(
        txn.get::<SchemaVersion>(&SchemaKey).unwrap(),
        Some(SchemaVersion {
            version: SCHEMA_VERSION,
        })
    );
    drop(txn);
    store.close().unwrap();
}

/// A journal entry of a write has the stamp of the value written, and one of a
/// delete a stamp taken for the delete, later than every earlier one.
#[test]
fn the_journal_carries_the_stamp_of_each_change() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let clone = Store::open_clone(&cache, &dir.path().join("clone").join("db")).unwrap();
    let given = Stamp::from_millis(7);
    let mut txn = clone.write().unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.put_stamped(&StepKey([2; 32]), &step_record(2), given)
        .unwrap();
    txn.commit().unwrap();
    let written = clone
        .read()
        .unwrap()
        .get_stamped::<StepRecord>(&StepKey([1; 32]))
        .unwrap()
        .unwrap()
        .0;
    let mut txn = clone.write().unwrap();
    txn.delete::<StepRecord>(&StepKey([3; 32])).unwrap();
    txn.commit().unwrap();

    let journal = clone.journal().unwrap();
    let [one, two, three] = journal.as_slice() else {
        panic!("three journal entries: {journal:?}");
    };
    assert_eq!(one.0, database_key::<StepRecord>(&StepKey([1; 32])));
    assert_eq!(one.1, written);
    assert_eq!(one.2.change, JournalChange::Written);
    assert_eq!(two.0, database_key::<StepRecord>(&StepKey([2; 32])));
    assert_eq!(two.1, given);
    assert_eq!(three.0, database_key::<StepRecord>(&StepKey([3; 32])));
    assert_eq!(three.2.change, JournalChange::Deleted);
    assert!(three.1 > written);
    clone.close().unwrap();
}

/// A new database has a generation, which reopening keeps; two databases created
/// one after the other, the second after a wipe, have different generations.
#[test]
fn each_new_database_has_its_own_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let first = store.generation().unwrap().unwrap();
    store.close().unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.generation().unwrap(), Some(first));
    store.close().unwrap();

    Store::wipe(dir.path()).unwrap();
    let store = Store::open(dir.path()).unwrap();
    let second = store.generation().unwrap().unwrap();
    store.close().unwrap();
    assert_ne!(first, second);

    let other = Store::open(&dir.path().join("other")).unwrap();
    let third = other.generation().unwrap().unwrap();
    other.close().unwrap();
    assert_ne!(third, first);
    assert_ne!(third, second);
}

/// The schema version and the identity are checked in the database directory that
/// was opened, not in the canonical one.
#[test]
fn the_schema_and_identity_checks_apply_to_the_database_directory_opened() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    Store::open(&cache).unwrap().close().unwrap();

    let other_schema = dir.path().join("schema");
    let store = Store::open_at(&cache, &other_schema).unwrap();
    let mut txn = store.write().unwrap();
    let other = SCHEMA_VERSION.checked_add(1).unwrap();
    txn.put(&SchemaKey, &SchemaVersion { version: other })
        .unwrap();
    txn.commit().unwrap();
    store.close().unwrap();
    match Store::open_at(&cache, &other_schema) {
        Err(StoreError::SchemaMismatch { path, found, .. }) => {
            assert_eq!(path, other_schema);
            assert_eq!(found, other);
        },
        other => panic!("expected a schema mismatch, got {other:?}"),
    }

    let other_identity = dir.path().join("identity");
    let store = Store::open_at(&cache, &other_identity).unwrap();
    let mut txn = store.write().unwrap();
    txn.put(
        &IdentityKey,
        &with_another(IdentityPart::Host, &CacheIdentity::current()),
    )
    .unwrap();
    txn.commit().unwrap();
    store.close().unwrap();
    match Store::open_at(&cache, &other_identity) {
        Err(StoreError::IdentityMismatch { path, .. }) => assert_eq!(path, other_identity),
        other => panic!("expected an identity mismatch, got {other:?}"),
    }

    Store::open(&cache).unwrap().close().unwrap();
}

/// The result of a test helper that can fail.
type HelperResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The identity of this process as the test reads it itself: the host name, the
/// credentials, and the machine architecture through `libc`, the umask from the
/// `Umask` line of `/proc/self/status`, and the CPU models from `/proc/cpuinfo`.
fn identity_read_by_the_test() -> HelperResult<CacheIdentity> {
    let mut host = [0_u8; 256];
    // SAFETY: the pointer and length describe `host`, which outlives the call.
    let status = unsafe { libc::gethostname(host.as_mut_ptr().cast(), host.len()) };
    assert_eq!(status, 0);
    let host = CStr::from_bytes_until_nul(&host)?
        .to_string_lossy()
        .into_owned();
    // SAFETY: a size of zero only counts the groups and writes nothing.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let mut groups: Vec<libc::gid_t> = vec![0; usize::try_from(count)?];
    // SAFETY: the buffer holds `count` group IDs, the size passed.
    let filled = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(filled)?);
    let groups: BTreeSet<u32> = groups.into_iter().collect();
    let mut names = MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: the pointer is valid for writing a `utsname`.
    assert_eq!(unsafe { libc::uname(names.as_mut_ptr()) }, 0);
    // SAFETY: `uname` succeeded, so it initialized `names`.
    let names = unsafe { names.assume_init() };
    // SAFETY: `uname` ends every field with a zero byte within the field.
    let machine = unsafe { CStr::from_ptr(names.machine.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let status = fs::read_to_string("/proc/self/status")?;
    let umask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .map(|value| u32::from_str_radix(value.trim(), 8))
        .transpose()?;
    let cpu_models: BTreeSet<String> = fs::read_to_string("/proc/cpuinfo")?
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        })
        .collect();
    Ok(CacheIdentity {
        host,
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        user: unsafe { libc::geteuid() },
        // SAFETY: `getegid` has no preconditions and cannot fail.
        group: unsafe { libc::getegid() },
        groups: groups.into_iter().collect(),
        umask,
        machine,
        cpu_models: cpu_models.into_iter().collect(),
    })
}

/// `identity` with the value `part` changed, and every other value kept.
fn with_another(
    part: IdentityPart,
    identity: &CacheIdentity,
) -> CacheIdentity {
    let mut other = identity.clone();
    match part {
        IdentityPart::Host => other.host.push_str(".elsewhere"),
        IdentityPart::User => other.user ^= 1,
        IdentityPart::Group => other.group ^= 1,
        IdentityPart::Groups => {
            if other.groups.is_empty() {
                other.groups.push(4_000_000_000);
            } else {
                other.groups.clear();
            }
        },
        IdentityPart::Umask => {
            other.umask = Some(other.umask.map_or(0o022, |umask| umask ^ 0o007));
        },
        IdentityPart::Machine => other.machine = String::from("other-architecture"),
        IdentityPart::CpuModel => other.cpu_models.push(String::from("Other CPU")),
    }
    other
}

/// Opens a new store in `cache`, which stamps it with the current identity, then
/// replaces the stamp with `identity` and writes one step record.
fn stamp_with(
    cache: &Path,
    identity: &CacheIdentity,
) -> HelperResult {
    let store = Store::open(cache)?;
    let mut txn = store.write()?;
    txn.put(&IdentityKey, identity)?;
    txn.put(&StepKey([1; 32]), &step_record(1))?;
    txn.commit()?;
    store.close()?;
    Ok(())
}

/// A new database holds the identity of the process that created it, which equals
/// what the test reads itself, and the same process opens it again.
#[test]
fn a_new_database_holds_the_current_identity() {
    let dir = tempfile::tempdir().unwrap();
    let expected = identity_read_by_the_test().unwrap();
    assert_eq!(CacheIdentity::current(), expected);

    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(
        txn.get::<CacheIdentity>(&IdentityKey).unwrap(),
        Some(expected.clone())
    );
    drop(txn);
    store.close().unwrap();

    Store::open(dir.path()).unwrap().close().unwrap();
    assert_eq!(
        Store::inventory(dir.path()).unwrap().identity,
        Some(expected)
    );
}

/// A stored identity that differs in any one value is refused with an error that
/// names that value, stored and current, shown differently, says that the cache is not
/// portable, and gives both ways on. The cache is kept: the next open refuses it
/// again, and the inventory reports the stored identity and the entries.
#[test]
fn a_stored_identity_that_differs_in_any_value_is_refused() {
    let current = CacheIdentity::current();
    for part in IdentityPart::ALL {
        let dir = tempfile::tempdir().unwrap();
        let stored = with_another(part, &current);
        stamp_with(dir.path(), &stored).unwrap();
        assert_ne!(part.value(&stored), part.value(&current), "{part}");
        let expected = vec![IdentityDifference {
            part,
            stored: part.value(&stored),
            current: part.value(&current),
        }];
        for _ in 0..2 {
            match Store::open(dir.path()) {
                Err(StoreError::IdentityMismatch { path, differences }) => {
                    assert_eq!(path, dir.path().join(DATABASE_DIR), "{part}");
                    assert_eq!(differences, expected, "{part}");
                },
                other => panic!("{part}: expected an identity mismatch, got {other:?}"),
            }
        }
        let message = Store::open(dir.path()).unwrap_err().to_string();
        for text in [
            format!(
                "{part}: {} in the cache, {} now",
                part.value(&stored),
                part.value(&current)
            ),
            String::from("the cache is not portable between machines and users"),
            String::from("run `kizz cache reset --all` to wipe the cache"),
            String::from("or set `KIZZ_CACHE_DIR` to use another cache"),
        ] {
            assert!(message.contains(&text), "{part}: {message}");
        }
        let inventory = Store::inventory(dir.path()).unwrap();
        assert_eq!(inventory.identity, Some(stored), "{part}");
        assert_eq!(inventory.entries.steps, 1, "{part}");
    }
}

/// Opening checks the schema version first, then the identity: a cache whose schema
/// version and identity both differ reports the schema mismatch.
#[test]
fn the_schema_version_is_checked_before_the_identity() {
    let dir = tempfile::tempdir().unwrap();
    let other = SCHEMA_VERSION.checked_add(1).unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    txn.put(
        &IdentityKey,
        &with_another(IdentityPart::Host, &CacheIdentity::current()),
    )
    .unwrap();
    txn.put(&SchemaKey, &SchemaVersion { version: other })
        .unwrap();
    txn.commit().unwrap();
    store.close().unwrap();
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::SchemaMismatch { found, .. }) if found == other
    ));
}

/// A wiped database opens again, stamped with the current identity.
#[test]
fn a_wiped_database_opens_again_with_the_current_identity() {
    let dir = tempfile::tempdir().unwrap();
    let current = CacheIdentity::current();
    stamp_with(dir.path(), &with_another(IdentityPart::Machine, &current)).unwrap();
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::IdentityMismatch { .. })
    ));

    Store::wipe(dir.path()).unwrap();
    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(
        txn.get::<CacheIdentity>(&IdentityKey).unwrap(),
        Some(current.clone())
    );
    assert_eq!(txn.scan::<StepRecord>(b"").unwrap(), Vec::new());
    drop(txn);
    store.close().unwrap();
    assert_eq!(
        Store::inventory(dir.path()).unwrap().identity,
        Some(current)
    );
}

/// An existing database of this schema version whose identity was removed, and
/// which still holds a step record, is refused with the missing-identity error
/// rather than stamped with the current identity: the refusal changes nothing, so
/// the next open refuses it again and the inventory still shows the record and no
/// identity. A wipe, which `kizz cache reset --all` makes, lets it open again, empty
/// and stamped with the current identity.
#[test]
fn a_database_without_an_identity_is_refused_until_it_is_wiped() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    txn.delete::<CacheIdentity>(&IdentityKey).unwrap();
    txn.put(&StepKey([1; 32]), &step_record(1)).unwrap();
    txn.commit().unwrap();
    store.close().unwrap();

    for _ in 0..2 {
        match Store::open(dir.path()) {
            Err(StoreError::IdentityMissing { path }) => {
                assert_eq!(path, dir.path().join(DATABASE_DIR));
            },
            other => panic!("expected a missing identity, got {other:?}"),
        }
        let inventory = Store::inventory(dir.path()).unwrap();
        assert_eq!(inventory.schema_version, Some(SCHEMA_VERSION));
        assert_eq!(inventory.identity, None);
        assert_eq!(inventory.entries.steps, 1);
    }
    let message = Store::open(dir.path()).unwrap_err().to_string();
    assert!(
        message.contains("has no cache identity, so kizz cannot tell which machine and user"),
        "{message}"
    );
    assert!(
        message.contains("the cache is not portable between machines and users"),
        "{message}"
    );
    assert!(message.contains("`kizz cache reset --all`"), "{message}");
    assert!(message.contains("`KIZZ_CACHE_DIR`"), "{message}");

    Store::wipe(dir.path()).unwrap();
    let store = Store::open(dir.path()).unwrap();
    let txn = store.read().unwrap();
    assert_eq!(
        txn.get::<CacheIdentity>(&IdentityKey).unwrap(),
        Some(CacheIdentity::current())
    );
    assert_eq!(txn.scan::<StepRecord>(b"").unwrap(), Vec::new());
    drop(txn);
    store.close().unwrap();
}

/// A process started with another umask, set in the child through `libc` before it
/// runs, stamps a new cache with that umask, and this process is refused that cache
/// for the umask alone.
#[test]
fn a_process_with_another_umask_stamps_it_and_is_refused_here() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let current = CacheIdentity::current();
    let umask: libc::mode_t = if current.umask == Some(0o027) {
        0o077
    } else {
        0o027
    };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "helper_process",
            "--nocapture",
            "--test-threads=1",
            "--quiet",
        ])
        .env_clear()
        .env(HELPER_VARIABLE, "stamp")
        .env(CACHE_VARIABLE, &cache)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    // SAFETY: the closure runs in the child between `fork` and `exec`, and calls only
    // `umask`, which is async-signal-safe and cannot fail.
    unsafe {
        command.pre_exec(move || {
            libc::umask(umask);
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line == format!("{MARK}stamped")),
        "{stdout}"
    );

    let stored = Store::inventory(&cache).unwrap().identity.unwrap();
    assert_eq!(stored, CacheIdentity {
        umask: Some(umask),
        ..current.clone()
    });
    match Store::open(&cache) {
        Err(StoreError::IdentityMismatch { differences, .. }) => {
            assert_eq!(differences, vec![IdentityDifference {
                part: IdentityPart::Umask,
                stored: format!("{umask:04o}"),
                current: IdentityPart::Umask.value(&current),
            }]);
        },
        other => panic!("expected an identity mismatch, got {other:?}"),
    }
}

/// The stamp of the delete marker of the full database key `key`, if there is one.
fn delete_marker(
    store: &Store,
    key: &[u8],
) -> Result<Option<Stamp>, StoreError> {
    Ok(store
        .read()?
        .get_stamped::<DeleteMarker>(&DeletedKey(key.to_vec()))?
        .map(|(stamp, DeleteMarker)| stamp))
}

/// Writes the reset marker of `dir` and returns its stamp.
fn put_reset_marker(
    store: &Store,
    dir: &str,
) -> Result<Option<Stamp>, StoreError> {
    let key = PathKey(PathBuf::from(dir));
    let mut txn = store.write()?;
    txn.put(&key, &ResetMarker)?;
    txn.commit()?;
    Ok(store
        .read()?
        .get_stamped::<ResetMarker>(&key)?
        .map(|(stamp, ResetMarker)| stamp))
}

/// On the canonical store, a marked delete leaves a delete marker with a stamp later
/// than the removed value's, in the same transaction, and a later put of the key
/// removes it; a plain delete leaves none. The markers count as no entries.
#[test]
fn a_marked_delete_leaves_a_marker_that_a_later_put_removes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let id = task("/w/a", 0);
    let key = database_key::<TaskRecord>(&id);
    let mut txn = store.write().unwrap();
    txn.put(&id, &task_record(1)).unwrap();
    txn.put(&task("/w/b", 0), &task_record(2)).unwrap();
    txn.commit().unwrap();
    let (written, _) = store
        .read()
        .unwrap()
        .get_stamped::<TaskRecord>(&id)
        .unwrap()
        .unwrap();

    let mut txn = store.write().unwrap();
    txn.delete_marked::<TaskRecord>(&id).unwrap();
    txn.delete::<TaskRecord>(&task("/w/b", 0)).unwrap();
    drop(txn);
    assert_eq!(delete_marker(&store, &key).unwrap(), None);

    let mut txn = store.write().unwrap();
    txn.delete_marked::<TaskRecord>(&id).unwrap();
    txn.delete::<TaskRecord>(&task("/w/b", 0)).unwrap();
    txn.commit().unwrap();
    let marked = delete_marker(&store, &key).unwrap().unwrap();
    assert!(marked > written);
    assert_eq!(store.marker_for(&key, None).unwrap(), Some(marked));
    assert_eq!(
        delete_marker(&store, &database_key::<TaskRecord>(&task("/w/b", 0))).unwrap(),
        None
    );

    let mut txn = store.write().unwrap();
    txn.put(&id, &task_record(3)).unwrap();
    txn.commit().unwrap();
    assert_eq!(delete_marker(&store, &key).unwrap(), None);
    assert_eq!(store.marker_for(&key, None).unwrap(), None);
    let mut txn = store.write().unwrap();
    txn.delete_marked::<TaskRecord>(&id).unwrap();
    txn.commit().unwrap();
    store.close().unwrap();
    assert_eq!(
        Store::inventory(dir.path()).unwrap().entries,
        EntryCounts::default()
    );
}

/// A clone writes no delete marker: its journal records the delete.
#[test]
fn a_clone_writes_no_marker() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let clone = Store::open_clone(&cache, &dir.path().join("clone").join("db")).unwrap();
    let id = task("/w/a", 0);
    let mut txn = clone.write().unwrap();
    txn.put(&id, &task_record(1)).unwrap();
    txn.commit().unwrap();
    let mut txn = clone.write().unwrap();
    txn.delete_marked::<TaskRecord>(&id).unwrap();
    txn.commit().unwrap();
    assert_eq!(
        delete_marker(&clone, &database_key::<TaskRecord>(&id)).unwrap(),
        None
    );
    assert_eq!(changes(clone.journal().unwrap()), vec![(
        database_key::<TaskRecord>(&id),
        JournalChange::Deleted
    )]);
    clone.close().unwrap();
}

/// After a reset marker of `/a/b`, `marker_for` gives its stamp for the keys of every
/// family keyed by paths that a path reset of `/a/b` removes, and nothing for
/// `/a/bc`, for `/a`, or for a last writer of `/a/b` itself.
#[test]
fn reset_markers_cover_the_keys_under_their_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let reset = put_reset_marker(&store, "/a/b").unwrap().unwrap();
    let position = |dir: &str| {
        database_key::<StepPosition>(&PositionKey {
            task: task(dir, 0),
            position: 1,
        })
    };
    let path = |path: &str| PathKey(PathBuf::from(path));
    let covered = [
        position("/a/b"),
        position("/a/b/c"),
        database_key::<TaskRecord>(&task("/a/b", 0)),
        database_key::<LearnedOrder>(&task("/a/b/c", 2)),
        database_key::<LastWriter>(&path("/a/b/out")),
        database_key::<DestinationRecord>(&path("/a/b")),
        database_key::<DestinationRecord>(&path("/a/b/docs")),
    ];
    for key in &covered {
        assert_eq!(store.marker_for(key, None).unwrap(), Some(reset), "{key:?}");
    }
    let uncovered = [
        position("/a/bc"),
        position("/a"),
        database_key::<TaskRecord>(&task("/a/bc", 0)),
        database_key::<TaskRecord>(&task("/a", 0)),
        database_key::<LearnedOrder>(&task("/a/bc", 0)),
        database_key::<LastWriter>(&path("/a/b")),
        database_key::<LastWriter>(&path("/a/bc/out")),
        database_key::<LastWriter>(&path("/a/out")),
        database_key::<DestinationRecord>(&path("/a/bc")),
        database_key::<DestinationRecord>(&path("/a")),
        database_key::<SourceRecord>(&SourceKey("https://h/a/b".to_owned())),
    ];
    for key in &uncovered {
        assert_eq!(store.marker_for(key, None).unwrap(), None, "{key:?}");
    }
    store.close().unwrap();
}

/// A reset marker covers a step record through the owners of the value given: when
/// it has an owner and every owner is under the directory. Without a value, only
/// the step record's delete marker applies. The newest marker wins, and pruning
/// removes every marker of both families.
#[test]
fn reset_markers_cover_step_records_through_their_owners() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let reset = put_reset_marker(&store, "/a/b").unwrap().unwrap();
    let step = StepKey([9; 32]);
    let step_key = database_key::<StepRecord>(&step);
    let value = |owners: BTreeSet<TaskId>| {
        let mut record = step_record(9);
        record.owners = owners;
        let mut txn = store.write().unwrap();
        txn.put(&step, &record).unwrap();
        txn.commit().unwrap();
        store
            .read()
            .unwrap()
            .get_raw(&step_key)
            .unwrap()
            .unwrap()
            .record
    };
    let inside = value([task("/a/b", 0), task("/a/b/c", 1)].into());
    let shared = value([task("/a/b", 0), task("/a/bc", 0)].into());
    let unowned = value(BTreeSet::new());
    let marker = |record: Option<&Vec<u8>>| {
        store
            .marker_for(&step_key, record.map(Vec::as_slice))
            .unwrap()
    };
    assert_eq!(marker(Some(&inside)), Some(reset));
    assert_eq!(marker(Some(&shared)), None);
    assert_eq!(marker(Some(&unowned)), None);
    assert_eq!(marker(None), None);

    // A later reset of `/a` covers `/a/b` too, and the newest stamp wins: a delete
    // marker older than it does not.
    let mut txn = store.write().unwrap();
    txn.delete_marked::<StepRecord>(&step).unwrap();
    txn.commit().unwrap();
    let deleted = delete_marker(&store, &step_key).unwrap().unwrap();
    assert_eq!(marker(None), Some(deleted));
    let later = put_reset_marker(&store, "/a").unwrap().unwrap();
    assert!(later > deleted);
    assert_eq!(marker(Some(&inside)), Some(later));
    assert_eq!(marker(Some(&unowned)), Some(deleted));

    assert_eq!(store.prune_markers().unwrap(), 3);
    assert_eq!(marker(Some(&inside)), None);
    assert_eq!(marker(None), None);
    let txn = store.read().unwrap();
    assert_eq!(txn.scan::<ResetMarker>(&[]).unwrap().len(), 0);
    assert_eq!(txn.scan::<DeleteMarker>(&[]).unwrap().len(), 0);
    drop(txn);
    assert_eq!(store.prune_markers().unwrap(), 0);
    assert_eq!(Family::of_key(b"reset//a"), Some(Family::Reset));
    store.close().unwrap();
}

/// The last writer of `/c/<n>` that [`compacted_records`] writes, with `n` as its
/// time.
fn compacted_writer(n: u64) -> LastWriter {
    LastWriter {
        task: TaskId {
            file: PathBuf::from("/c/kizz.md"),
            index: 0,
        },
        by: WrittenBy::Program,
        build: BuildId::from_millis(1),
        written_at_nanos: n,
    }
}

/// The key of the last writer of `/c/<n>`.
fn compacted_key(n: u64) -> PathKey {
    PathKey(PathBuf::from(format!("/c/{n}")))
}

/// Writes records 1 to 200 into the canonical database of `cache` in four
/// sessions, each closed, so each flushes a table, and deletes every third record
/// in a fifth session.
fn compacted_records(cache: &Path) -> Result<(), StoreError> {
    for session in [1..=50, 51..=100, 101..=150, 151..=200_u64] {
        let store = Store::open(cache)?;
        let mut txn = store.write()?;
        for n in session {
            txn.put(&compacted_key(n), &compacted_writer(n))?;
        }
        txn.commit()?;
        store.close()?;
    }
    let store = Store::open(cache)?;
    let mut txn = store.write()?;
    for n in (3..=200).step_by(3) {
        txn.delete_marked::<LastWriter>(&compacted_key(n))?;
    }
    txn.commit()?;
    store.close()
}

/// What `store` reads for records 1 to 200 of [`compacted_records`].
fn compacted_values(store: &Store) -> Result<Vec<Option<LastWriter>>, StoreError> {
    let txn = store.read()?;
    (1..=200)
        .map(|n| txn.get::<LastWriter>(&compacted_key(n)))
        .collect()
}

/// What a store reads for records 1 to 200 after [`compacted_records`]: every
/// record but every third one.
fn live_compacted_values() -> Vec<Option<LastWriter>> {
    (1..=200)
        .map(|n| (n % 3 != 0).then(|| compacted_writer(n)))
        .collect()
}

#[test]
fn compact_keeps_every_live_record_and_sets_last_compacted() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    compacted_records(&cache).unwrap();

    let store = Store::open(&cache).unwrap();
    assert_eq!(store.last_compacted().unwrap(), None);
    let before = store.table_counts().unwrap();
    println!("tables before the compaction: {before:?}");
    assert!(before.total >= 2, "{before:?}");
    assert!(before.disk_bytes > 0, "{before:?}");
    assert_eq!(store.level0_tables().unwrap(), before.level0);
    assert_eq!(store.table_count().unwrap(), before.total);

    let started = Stamp::now().unwrap().millis();
    let report = store.compact().unwrap();
    println!("compaction: {report:?}");
    assert_eq!(report.before, before);
    assert!(report.after.total <= report.before.total, "{report:?}");
    assert!(report.after.total >= 1, "{report:?}");
    assert_eq!(report.after.level0, 0, "{report:?}");
    let last = store.last_compacted().unwrap().unwrap();
    assert!(last >= started, "{last} {started}");
    assert_eq!(compacted_values(&store).unwrap(), live_compacted_values());
    store.close().unwrap();

    let store = Store::open(&cache).unwrap();
    assert_eq!(store.last_compacted().unwrap(), Some(last));
    assert_eq!(compacted_values(&store).unwrap(), live_compacted_values());
    store.close().unwrap();
}

#[test]
fn compact_if_due_compacts_once_and_prunes_markers_only_without_clones() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    compacted_records(&cache).unwrap();
    let store = Store::open(&cache).unwrap();
    let marker = DeletedKey(database_key::<LastWriter>(&compacted_key(3)));
    let has_marker = |store: &Store| {
        store
            .read()
            .unwrap()
            .get::<DeleteMarker>(&marker)
            .unwrap()
            .is_some()
    };

    // A missing stamp is due; a clone exists, so the markers stay.
    let first = store.compact_if_due(false).unwrap();
    assert!(first.compaction.is_some(), "{first:?}");
    assert_eq!(first.markers_pruned, 0);
    assert!(has_marker(&store));

    // Just compacted, with few tables: not due; no clone exists, so the markers go.
    let second = store.compact_if_due(true).unwrap();
    assert_eq!(second.compaction, None);
    assert_eq!(second.markers_pruned, 66);
    assert!(!has_marker(&store));
    assert_eq!(compacted_values(&store).unwrap(), live_compacted_values());
    store.close().unwrap();
}

#[test]
fn a_hard_link_clone_reads_all_its_records_after_the_canonical_store_compacts() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    compacted_records(&cache).unwrap();
    let details = kizz_store::LockDetails {
        pid: 7,
        user: "tester".to_owned(),
        host: "host".to_owned(),
        working_directory: "/c".to_owned(),
        command_line: vec!["kizz".to_owned(), "build".to_owned()],
        start_time_nanos: 1,
    };
    let clone =
        kizz_store::create_clone_with(&cache, &details, kizz_store::CloneMethod::HardLink).unwrap();
    let copy = Store::open_clone(&cache, &clone.database_dir()).unwrap();
    assert_eq!(compacted_values(&copy).unwrap(), live_compacted_values());

    let canonical = Store::open(&cache).unwrap();
    let report = canonical.compact().unwrap();
    assert_eq!(report.after.level0, 0, "{report:?}");
    assert_eq!(
        compacted_values(&canonical).unwrap(),
        live_compacted_values()
    );
    canonical.close().unwrap();

    // The clone, open during the compaction and after a reopen, reads all its records.
    assert_eq!(compacted_values(&copy).unwrap(), live_compacted_values());
    copy.close().unwrap();
    let copy = Store::open_clone(&cache, &clone.database_dir()).unwrap();
    assert_eq!(compacted_values(&copy).unwrap(), live_compacted_values());
    assert_eq!(copy.last_compacted().unwrap(), None);
    copy.close().unwrap();
}
