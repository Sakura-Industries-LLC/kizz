// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The cache lock, the clone lock and `clones.lock` between real processes.
//!
//! Each lock holder or waiter is this test executable started again in a helper
//! mode: [`helper_process`] does nothing in a normal test run, and takes the lock of
//! the cache that its explicit environment names when started with the helper
//! variable set. A helper reports what happens on its standard output, in lines that
//! start with [`MARK`], and releases the lock when its standard input closes.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::unwrap_used,
    reason = "test code: a plain std thread reads a helper's output, and the tests and their \
              helpers assert, index reports, unwrap, lock and print"
)]

use std::{
    ffi::OsStr,
    fs, io,
    io::{BufRead as _, BufReader, Read as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use kizz_store::{
    CLONES_LOCK_FILE_NAME, CacheLock, ClonesLock, LOCK_FILE_NAME, LockDetails, LockOptions,
    create_clone, orphans,
};

/// The variable that selects the helper mode of this test executable.
const HELPER_VARIABLE: &str = "KIZZ_STORE_TEST_HELPER";
/// The variable that names the cache directory of a helper.
const CACHE_VARIABLE: &str = "KIZZ_STORE_TEST_CACHE";
/// The variable that sets a helper's poll interval, in milliseconds.
const POLL_VARIABLE: &str = "KIZZ_STORE_TEST_POLL_MS";
/// The start of every line a helper reports.
const MARK: &str = "kizz-store-helper\t";
/// How long a test waits for something another process does.
const PATIENCE: Duration = Duration::from_secs(30);

/// A helper process and the lines it has reported.
struct Helper {
    /// The process.
    child: Child,
    /// Its standard input; closing it tells the helper to release the lock.
    stdin: Option<ChildStdin>,
    /// The reported lines, without the mark.
    lines: mpsc::Receiver<String>,
}

impl Helper {
    /// Starts this executable in helper `mode` for the cache in `cache`, polling every
    /// `poll_ms` milliseconds while it waits.
    fn start(
        mode: &str,
        cache: &Path,
        poll_ms: u64,
    ) -> io::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "helper_process",
                "--nocapture",
                "--test-threads=1",
                "--quiet",
            ])
            .env_clear()
            .env(HELPER_VARIABLE, mode)
            .env(CACHE_VARIABLE, cache)
            .env(POLL_VARIABLE, poll_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("the helper has no standard output"))?;
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    return;
                };
                if let Some(report) = line.strip_prefix(MARK)
                    && sender.send(report.to_owned()).is_err()
                {
                    return;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    /// The next reported line, split at tabs, or an error when none arrives in time.
    fn next(&self) -> Result<Vec<String>, mpsc::RecvTimeoutError> {
        let line = self.lines.recv_timeout(PATIENCE)?;
        Ok(line.split('\t').map(str::to_owned).collect())
    }

    /// The line the helper reports within `quiet`, if any.
    fn report_within(
        &self,
        quiet: Duration,
    ) -> Option<String> {
        self.lines.recv_timeout(quiet).ok()
    }

    /// Tells the helper to release the lock by closing its standard input.
    fn release(&mut self) {
        drop(self.stdin.take());
    }

    /// Tells the helper to release the lock, and waits for it to exit.
    fn finish(mut self) -> io::Result<ExitStatus> {
        self.release();
        self.child.wait()
    }
}

/// The work of a helper mode, run by this test executable when a test starts it with
/// [`HELPER_VARIABLE`] set. In a normal test run it does nothing.
///
/// Modes:
///
/// * `hold`: take the lock, reporting each holder it waits for; report `locked` with the
///   inode of the lock file; release the lock when standard input closes.
/// * `interrupt`: take the lock and release it when `SIGINT` arrives, as the build
///   command does on Ctrl-C.
/// * `run`: as a run does, take `clones.lock` shared, then the cache lock, clone the
///   cache's database, and release the cache lock; report `cloned` with the clone's
///   directory; drop the clone and `clones.lock` when standard input closes.
/// * `clones-shared`, `clones-exclusive`: take `clones.lock` in that mode, reporting
///   `waiting` with the sorted process IDs of the live clones' holders while an exclusive
///   locker waits; report `locked`; release when standard input closes.
#[test]
fn helper_process() {
    let Some(mode) = std::env::var_os(HELPER_VARIABLE) else {
        return;
    };
    let cache = std::env::var_os(CACHE_VARIABLE).unwrap();
    let poll_ms: u64 = std::env::var(POLL_VARIABLE).unwrap().parse().unwrap();
    let options = LockOptions {
        poll_interval: Duration::from_millis(poll_ms),
    };
    let cache = Path::new(&cache);
    if mode == OsStr::new("run") {
        let shared = ClonesLock::shared(cache, options).unwrap();
        let details = LockDetails::current();
        let lock = CacheLock::acquire_with(cache, &details, options, |_| {}).unwrap();
        let clone = create_clone(cache, &details).unwrap();
        lock.release().unwrap();
        println!("{MARK}cloned\t{}\t{}", details.pid, clone.dir.display());
        wait_for_stdin_to_close();
        drop(clone);
        drop(shared);
        println!("{MARK}released");
        return;
    }
    if mode == OsStr::new("clones-shared") || mode == OsStr::new("clones-exclusive") {
        let lock = if mode == OsStr::new("clones-shared") {
            ClonesLock::shared(cache, options).unwrap()
        } else {
            ClonesLock::exclusive(cache, options, |holders| {
                let mut pids: Vec<u32> = holders.iter().map(|holder| holder.pid).collect();
                pids.sort_unstable();
                let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
                println!("{MARK}waiting\t{}", pids.join(","));
            })
            .unwrap()
        };
        println!("{MARK}locked\t{}", std::process::id());
        wait_for_stdin_to_close();
        drop(lock);
        println!("{MARK}released");
        return;
    }
    if mode == OsStr::new("interrupt") {
        install_interrupt_handler().unwrap();
    }
    let details = LockDetails::current();
    let lock = CacheLock::acquire_with(cache, &details, options, |holder| {
        println!("{MARK}waiting\t{}\t{holder}", holder.pid);
    })
    .unwrap();
    let inode = fs::metadata(lock.path()).unwrap().ino();
    println!("{MARK}locked\t{}\t{details}\t{inode}", details.pid);
    if mode == OsStr::new("interrupt") {
        while !INTERRUPTED.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
    } else {
        wait_for_stdin_to_close();
    }
    lock.release().unwrap();
    println!("{MARK}released");
}

/// Blocks until this helper's standard input closes.
fn wait_for_stdin_to_close() {
    let mut rest = Vec::new();
    io::stdin().read_to_end(&mut rest).unwrap();
}

/// Set when the `interrupt` helper receives `SIGINT`.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Records that `SIGINT` arrived.
extern "C" fn on_interrupt(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Makes `SIGINT` set [`INTERRUPTED`] instead of ending the process.
fn install_interrupt_handler() -> io::Result<()> {
    let handler: extern "C" fn(libc::c_int) = on_interrupt;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    let previous = unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The lock file of `cache`.
fn lock_file(cache: &Path) -> PathBuf {
    cache.join(LOCK_FILE_NAME)
}

#[test]
fn a_second_process_waits_and_prints_the_first_process_details() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");

    let first = Helper::start("hold", &cache, 20).unwrap();
    let locked = first.next().unwrap();
    assert_eq!(locked[0], "locked");
    let (first_pid, first_details) = (locked[1].clone(), locked[2].clone());
    assert!(first_details.starts_with(&format!("process {first_pid} of user ")));

    let second = Helper::start("hold", &cache, 20).unwrap();
    assert_eq!(second.next().unwrap(), vec![
        "waiting".to_owned(),
        first_pid,
        first_details
    ]);
    assert_eq!(second.report_within(Duration::from_millis(300)), None);

    assert!(first.finish().unwrap().success());
    assert_eq!(second.next().unwrap()[0], "locked");
    assert!(second.finish().unwrap().success());
    assert!(!lock_file(&cache).exists());
}

#[test]
fn the_waiting_process_reports_again_when_a_different_process_takes_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");

    let first = Helper::start("hold", &cache, 20).unwrap();
    let first_locked = first.next().unwrap();
    assert_eq!(first_locked[0], "locked");

    // The waiter polls slowly, and the next holder quickly, so that the next holder
    // takes the lock between two of the waiter's attempts.
    let waiter = Helper::start("hold", &cache, 3_000).unwrap();
    assert_eq!(waiter.next().unwrap()[..3], [
        "waiting",
        first_locked[1].as_str(),
        first_locked[2].as_str()
    ]);

    let next = Helper::start("hold", &cache, 1).unwrap();
    assert_eq!(next.next().unwrap()[..2], [
        "waiting",
        first_locked[1].as_str()
    ]);

    assert!(first.finish().unwrap().success());
    let next_locked = next.next().unwrap();
    assert_eq!(next_locked[0], "locked");
    assert_ne!(next_locked[1], first_locked[1]);

    assert_eq!(waiter.next().unwrap()[..3], [
        "waiting",
        next_locked[1].as_str(),
        next_locked[2].as_str()
    ]);
    assert!(next.finish().unwrap().success());
    assert_eq!(waiter.next().unwrap()[0], "locked");
    assert!(waiter.finish().unwrap().success());
    assert!(!lock_file(&cache).exists());
}

#[test]
fn after_the_holder_is_killed_the_next_process_takes_the_lock_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");

    let mut killed = Helper::start("hold", &cache, 20).unwrap();
    let locked = killed.next().unwrap();
    assert_eq!(locked[0], "locked");
    // `Child::kill` sends SIGKILL.
    killed.child.kill().unwrap();
    killed.child.wait().unwrap();

    // The crash left the file, with the dead holder's details, behind.
    let stale = lock_file(&cache);
    assert_eq!(
        LockDetails::read(&stale).map(|details| details.pid.to_string()),
        Some(locked[1].clone())
    );
    let stale_inode = fs::metadata(&stale).unwrap().ino();

    let next = Helper::start("hold", &cache, 20).unwrap();
    let report = next.next().unwrap();
    // The first report is the lock itself: the next process never waited.
    assert_eq!(report[0], "locked", "{report:?}");
    // It took over the file that the crash left behind.
    assert_eq!(report[3], stale_inode.to_string());
    assert_eq!(
        LockDetails::read(&stale).map(|details| details.pid.to_string()),
        Some(report[1].clone())
    );
    assert!(next.finish().unwrap().success());
    assert!(!stale.exists());
}

#[test]
fn the_lock_file_is_gone_after_a_clean_exit() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let mut holder = Helper::start("hold", &cache, 20).unwrap();
    assert_eq!(holder.next().unwrap()[0], "locked");
    assert!(lock_file(&cache).exists());
    holder.release();
    assert_eq!(holder.next().unwrap(), vec!["released".to_owned()]);
    assert!(holder.child.wait().unwrap().success());
    assert!(!lock_file(&cache).exists());
}

#[test]
fn the_lock_file_is_gone_after_an_interrupted_exit() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let mut holder = Helper::start("interrupt", &cache, 20).unwrap();
    assert_eq!(holder.next().unwrap()[0], "locked");
    assert!(lock_file(&cache).exists());
    let pid = libc::pid_t::try_from(holder.child.id()).unwrap();
    // SAFETY: `kill` has no memory-safety preconditions; the helper is our child and
    // has not been waited for, so its process ID is still its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    assert_eq!(holder.next().unwrap(), vec!["released".to_owned()]);
    assert!(holder.child.wait().unwrap().success());
    assert!(!lock_file(&cache).exists());
}

/// The lock file of the clones of `cache`.
fn clones_lock_file(cache: &Path) -> PathBuf {
    cache.join(CLONES_LOCK_FILE_NAME)
}

/// A cache directory in `root` with a database directory that holds one file, which
/// is all that a clone needs.
fn cache_with_database(root: &Path) -> PathBuf {
    let cache = root.join("cache");
    fs::create_dir_all(cache.join("db")).unwrap();
    fs::write(cache.join("db").join("records"), b"records").unwrap();
    cache
}

/// Starts a `run` helper and waits for its clone; returns the helper, its process
/// ID and its clone's directory.
fn start_run(cache: &Path) -> (Helper, String, PathBuf) {
    let run = Helper::start("run", cache, 20).unwrap();
    let cloned = run.next().unwrap();
    assert_eq!(cloned[0], "cloned", "{cloned:?}");
    let (pid, dir) = (cloned[1].clone(), PathBuf::from(&cloned[2]));
    (run, pid, dir)
}

/// Kills `helper` with `SIGKILL` and waits for it.
fn kill(mut helper: Helper) {
    // `Child::kill` sends SIGKILL.
    helper.child.kill().unwrap();
    helper.child.wait().unwrap();
}

#[test]
fn a_live_clone_is_no_orphan_until_its_holder_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_database(dir.path());
    let (run, pid, clone_dir) = start_run(&cache);
    let building = cache.join("clones").join("left-over.tmp");
    fs::create_dir_all(&building).unwrap();

    let found = orphans(&cache).unwrap();
    assert!(found.clones.is_empty(), "{found:?}");
    assert_eq!(found.building, vec![building.clone()]);
    drop(found);

    kill(run);
    let found = orphans(&cache).unwrap();
    assert_eq!(found.clones.len(), 1, "{found:?}");
    let orphan = &found.clones[0];
    assert_eq!(orphan.dir, clone_dir);
    assert_eq!(
        orphan.id.as_ref().map(ToString::to_string).as_deref(),
        clone_dir.file_name().unwrap().to_str()
    );
    assert_eq!(
        orphan.holder().map(|holder| holder.pid.to_string()),
        Some(pid)
    );
    assert!(orphan.database_dir().join("records").is_file());
    assert_eq!(found.building, vec![building]);

    // A clone that recovery holds is no orphan to a second search: the returned value
    // holds the clone's lock.
    assert!(orphans(&cache).unwrap().clones.is_empty());

    let orphan = found.clones.into_iter().next().unwrap();
    orphan.delete().unwrap();
    assert!(!clone_dir.exists());
    assert!(orphans(&cache).unwrap().clones.is_empty());
}

#[test]
fn a_clone_dropped_by_its_holder_becomes_an_orphan() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_database(dir.path());
    let (run, _pid, clone_dir) = start_run(&cache);
    assert!(orphans(&cache).unwrap().clones.is_empty());
    assert!(run.finish().unwrap().success());
    let found = orphans(&cache).unwrap();
    assert_eq!(
        found
            .clones
            .iter()
            .map(|orphan| orphan.dir.clone())
            .collect::<Vec<_>>(),
        vec![clone_dir]
    );
}

#[test]
fn shared_holders_coexist_and_an_exclusive_locker_waits_for_all_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_database(dir.path());
    let (first, first_pid, _) = start_run(&cache);
    let (second, second_pid, _) = start_run(&cache);
    let shared = Helper::start("clones-shared", &cache, 20).unwrap();
    assert_eq!(shared.next().unwrap()[0], "locked");

    let exclusive = Helper::start("clones-exclusive", &cache, 20).unwrap();
    let mut both = [
        first_pid.parse::<u32>().unwrap(),
        second_pid.parse().unwrap(),
    ];
    both.sort_unstable();
    assert_eq!(exclusive.next().unwrap(), vec![
        "waiting".to_owned(),
        format!("{},{}", both[0], both[1])
    ]);

    // A killed holder releases its share, and its clone is no longer live.
    kill(first);
    assert_eq!(exclusive.next().unwrap(), vec![
        "waiting".to_owned(),
        second_pid
    ]);
    assert!(second.finish().unwrap().success());
    assert_eq!(exclusive.next().unwrap(), vec![
        "waiting".to_owned(),
        String::new()
    ]);
    assert_eq!(exclusive.report_within(Duration::from_millis(300)), None);
    assert!(clones_lock_file(&cache).exists());

    assert!(shared.finish().unwrap().success());
    assert_eq!(exclusive.next().unwrap()[0], "locked");
    assert!(exclusive.finish().unwrap().success());
    assert!(clones_lock_file(&cache).exists());
}

#[test]
fn an_exclusive_locker_takes_the_lock_after_the_last_holder_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_with_database(dir.path());
    let (run, pid, _) = start_run(&cache);
    let exclusive = Helper::start("clones-exclusive", &cache, 20).unwrap();
    assert_eq!(exclusive.next().unwrap(), vec!["waiting".to_owned(), pid]);
    kill(run);
    assert_eq!(exclusive.next().unwrap()[0], "locked");
    assert!(exclusive.finish().unwrap().success());
    assert!(clones_lock_file(&cache).exists());
}

#[test]
fn a_shared_locker_waits_while_an_exclusive_one_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let exclusive = Helper::start("clones-exclusive", &cache, 20).unwrap();
    assert_eq!(exclusive.next().unwrap()[0], "locked");
    let mut shared = Helper::start("clones-shared", &cache, 20).unwrap();
    assert_eq!(shared.report_within(Duration::from_millis(300)), None);
    // A second exclusive locker waits too.
    let mut second = Helper::start("clones-exclusive", &cache, 20).unwrap();
    assert_eq!(second.next().unwrap(), vec![
        "waiting".to_owned(),
        String::new()
    ]);

    assert!(exclusive.finish().unwrap().success());
    assert!(clones_lock_file(&cache).exists());
    // Either waiter may win the lock next; release both before waiting for either, so the
    // end of the test does not depend on which one wins.
    shared.release();
    second.release();
    assert_eq!(shared.next().unwrap()[0], "locked");
    assert_eq!(second.next().unwrap()[0], "locked");
    assert!(shared.finish().unwrap().success());
    assert!(second.finish().unwrap().success());
    assert!(clones_lock_file(&cache).exists());
}
