// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `kizz cache clean` and `kizz cache reset`, which run the
//! built binary on caches that real builds fill.
//!
//! Each test writes its projects into one temporary directory and keeps its cache
//! in another. Every run of `kizz` gets an explicit environment that holds only
//! `KIZZ_CACHE_DIR`, set to that cache, and `PATH`. The tests read the cache with
//! `kizz_store` before and after each cache command, and compare every project file
//! before and after it, since cache commands never change project files.
//!
//! A reset asks for confirmation only on a terminal, so the tests that answer it run
//! `kizz` on a pseudo-terminal that they open with `posix_openpt`: standard input,
//! output, and error are its terminal side, and the test reads the output and types
//! the answer on the other side.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: a plain std thread reads the pseudo-terminal, and the tests assert, \
              lock and print"
)]

mod support;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::{CStr, OsStr},
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Lines, Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{
            ffi::OsStrExt as _,
            fs::{FileTypeExt as _, OpenOptionsExt as _, symlink},
            process::CommandExt as _,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    slice,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, SystemTime},
};

use kizz_store::{
    AccessBits, CLONES_DIR, CacheIdentity, CacheLock, CloneMethod, ClonesLock, DATABASE_DIR,
    DestinationRecord, FETCH_DIR, FileContent, IdentityKey, IdentityPart, LOCK_FILE_NAME,
    LastWriter, LearnedOrder, LockDetails, LockOptions, PathKey, PositionKey, RelativePath,
    SCHEMA_VERSION, SchemaKey, SchemaVersion, SourceContent, SourceKey, SourceRecord, StepKey,
    StepPosition, StepRecord, Store, StoreError, StoredContent, TaskId, TaskRecord, Validator,
    ValidatorKind, create_clone_with, identity_differences_text,
};
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The question a reset asks before it removes anything.
const QUESTION: &str = "Remove these entries? [y/N] ";

/// The error of a reset without a terminal and without `--yes`.
const NO_TERMINAL: &str = "error: refusing to reset the cache without a terminal to ask for \
                           confirmation; pass --yes to reset without asking";

/// How long a test waits for output from a run on the pseudo-terminal.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A command that waits until the file `go` exists, after creating the file
/// `started`.
const HOLD: &str = "run(\"sh\", \"-c\", \": > started; i=0; while [ ! -e go ] && [ $i -lt 600 \
                    ]; do sleep 0.1; i=$((i + 1)); done\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")";

/// What one run of `kizz` produced.
#[derive(Debug)]
struct Run {
    /// The exit code, or `None` when a signal killed the process.
    status: Option<i32>,
    /// Standard output, with invalid UTF-8 replaced.
    stdout: String,
    /// Standard error, with invalid UTF-8 replaced.
    stderr: String,
}

/// Every entry of a cache, family by family, in key order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entries {
    /// Step records.
    steps: Vec<(StepKey, StepRecord)>,
    /// Step positions.
    positions: Vec<(PositionKey, StepPosition)>,
    /// Task records.
    tasks: Vec<(TaskId, TaskRecord)>,
    /// Learned order.
    orders: Vec<(TaskId, LearnedOrder)>,
    /// Last writers.
    writers: Vec<(PathKey, LastWriter)>,
}

impl Entries {
    /// Every entry of the cache in `cache`, with the database closed again.
    fn read(cache: &Path) -> TestResult<Self> {
        let store = Store::open(cache)?;
        let entries = {
            let txn = store.read()?;
            Self {
                steps: txn.scan(&[])?,
                positions: txn.scan(&[])?,
                tasks: txn.scan(&[])?,
                orders: txn.scan(&[])?,
                writers: txn.scan(&[])?,
            }
        };
        store.close()?;
        Ok(entries)
    }

    /// The entries that `inside` selects: step records that have owners and whose
    /// owners' `kizz.md` it all selects, never by their working directory; last
    /// writers by their path; and the others by their task's `kizz.md`.
    fn select(
        &self,
        inside: impl Fn(&Path) -> bool,
    ) -> Self {
        Self {
            steps: self
                .steps
                .iter()
                .filter(|(_, record)| {
                    !record.owners.is_empty()
                        && record
                            .owners
                            .iter()
                            .all(|owner| inside(owner.file.as_path()))
                })
                .cloned()
                .collect(),
            positions: self
                .positions
                .iter()
                .filter(|(key, _)| inside(key.task.file.as_path()))
                .cloned()
                .collect(),
            tasks: self
                .tasks
                .iter()
                .filter(|(id, _)| inside(id.file.as_path()))
                .cloned()
                .collect(),
            orders: self
                .orders
                .iter()
                .filter(|(id, _)| inside(id.file.as_path()))
                .cloned()
                .collect(),
            writers: self
                .writers
                .iter()
                .filter(|(key, _)| inside(key.0.as_path()))
                .cloned()
                .collect(),
        }
    }

    /// The entries for the tasks and paths under `dir`, which a reset of `dir`
    /// removes: step records only when every owner is a task under it.
    fn under(
        &self,
        dir: &Path,
    ) -> Self {
        self.select(|path| path.starts_with(dir))
    }

    /// The entries for the tasks and paths outside `dir`: step records only when
    /// every owner is a task outside it.
    fn outside(
        &self,
        dir: &Path,
    ) -> Self {
        self.select(|path| !path.starts_with(dir))
    }

    /// The step records that a reset of `dir` keeps but takes the tasks under it
    /// out of: those with owners both under it and outside it.
    fn shared(
        &self,
        dir: &Path,
    ) -> Vec<(StepKey, StepRecord)> {
        self.steps
            .iter()
            .filter(|(_, record)| {
                record
                    .owners
                    .iter()
                    .any(|owner| owner.file.starts_with(dir))
                    && record
                        .owners
                        .iter()
                        .any(|owner| !owner.file.starts_with(dir))
            })
            .cloned()
            .collect()
    }

    /// The entries that remain after a reset of `dir`: every step record that it
    /// does not remove, without the tasks under `dir` among its owners, and the other
    /// entries for tasks and paths outside it.
    fn after_reset(
        &self,
        dir: &Path,
    ) -> Self {
        let removed = self.under(dir);
        Self {
            steps: self
                .steps
                .iter()
                .filter(|entry| !removed.steps.contains(entry))
                .cloned()
                .map(|(key, mut record)| {
                    record.owners.retain(|owner| !owner.file.starts_with(dir));
                    (key, record)
                })
                .collect(),
            ..self.select(|path| !path.starts_with(dir))
        }
    }

    /// What a reset of `dir` says it removes, after the colon of its description,
    /// and what it says it removed, after `removed `: the tasks under `dir` that
    /// have entries or own step records, the entries it removes, and the shared step
    /// records it keeps.
    fn reset_counts(
        &self,
        dir: &Path,
    ) -> (String, String) {
        let removed = self.under(dir);
        let shared = self.shared(dir);
        let mut tasks: Vec<&TaskId> = removed
            .tasks
            .iter()
            .map(|(id, _)| id)
            .chain(removed.orders.iter().map(|(id, _)| id))
            .chain(removed.positions.iter().map(|(key, _)| &key.task))
            .chain(removed.steps.iter().flat_map(|(_, record)| &record.owners))
            .chain(
                shared
                    .iter()
                    .flat_map(|(_, record)| &record.owners)
                    .filter(|owner| owner.file.starts_with(dir)),
            )
            .collect();
        tasks.sort();
        tasks.dedup();
        let kept = if shared.is_empty() {
            String::new()
        } else {
            format!(
                "; {} {} shared with tasks outside it, kept without the tasks under it",
                shared.len(),
                plural(shared.len(), "step record", "step records")
            )
        };
        (
            format!(
                "{} {}; {}{kept}",
                tasks.len(),
                plural(tasks.len(), "task", "tasks"),
                removed.counts()
            ),
            format!("{}{kept}", removed.counts()),
        )
    }

    /// Whether there is no entry at all.
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The number of tasks and entries, as a reset describes them.
    fn description(&self) -> String {
        let mut tasks: Vec<&TaskId> = self
            .tasks
            .iter()
            .map(|(id, _)| id)
            .chain(self.orders.iter().map(|(id, _)| id))
            .chain(self.positions.iter().map(|(key, _)| &key.task))
            .collect();
        tasks.sort();
        tasks.dedup();
        format!(
            "{} {}; {}",
            tasks.len(),
            plural(tasks.len(), "task", "tasks"),
            self.counts()
        )
    }

    /// The number of entries of each family, as the cache commands report them.
    fn counts(&self) -> String {
        format!(
            "{} {}, {} {}, {} {}, {} {}, {} {}",
            self.steps.len(),
            plural(self.steps.len(), "step record", "step records"),
            self.positions.len(),
            plural(self.positions.len(), "step position", "step positions"),
            self.tasks.len(),
            plural(self.tasks.len(), "task record", "task records"),
            self.orders.len(),
            plural(
                self.orders.len(),
                "learned-order entry",
                "learned-order entries"
            ),
            self.writers.len(),
            plural(
                self.writers.len(),
                "last-writer entry",
                "last-writer entries"
            ),
        )
    }
}

/// `singular` when `number` is 1, and `plural` otherwise.
fn plural<'w>(
    number: usize,
    singular: &'w str,
    plural: &'w str,
) -> &'w str {
    if number == 1 { singular } else { plural }
}

/// Projects and a cache, each in a temporary directory.
struct Project {
    /// The directory of the projects.
    _dir: TempDir,
    /// The directory of the projects, with every symbolic link resolved, as `kizz`
    /// sees it.
    root: PathBuf,
    /// The cache.
    cache: TempDir,
}

impl Project {
    /// An empty directory of projects and an empty cache.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        })
    }

    /// The path of `relative` in the projects' directory.
    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        }
    }

    /// Write `content` to `relative`, creating parent directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Write the `kizz.md` of the directory `dir` with one task of target `ci` for
    /// each heading and body of `tasks`, in order; each body follows
    /// `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        dir: &str,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for (index, (heading, body)) in tasks.iter().enumerate() {
            let name: String = heading
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let name = if name.is_empty() {
                format!("task-{index}")
            } else {
                name
            };
            content.push_str("# ");
            content.push_str(heading);
            content.push_str("\n\n```starlark ");
            content.push_str(&name);
            content.push_str(" tags=[ci]\n");
            content.push_str("env.inherit(\"PATH\")\n");
            content.push_str(body);
            content.push_str("\n```\n\n");
        }
        let file = if dir.is_empty() {
            "kizz.md".to_owned()
        } else {
            format!("{dir}/kizz.md")
        };
        self.write(&file, &content)
    }

    /// The command that runs `kizz --color never --no-banner` with `args` in the
    /// directory `dir`, with the cache, `PATH`, and no other environment, and with
    /// no standard input.
    fn command(
        &self,
        dir: &str,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .current_dir(self.path(dir))
            .stdin(Stdio::null());
        command
    }

    /// Run `kizz` with `args` in the directory `dir`, without a terminal.
    fn run(
        &self,
        dir: &str,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = self.command(dir, args).output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Run `kizz build ci` in the directory `dir`, which must succeed and end with
    /// its final line ([`support::final_line`]).
    fn build(
        &self,
        dir: &str,
    ) -> TestResult {
        let run = self.run(dir, &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        let _final = support::final_line(&run.stdout);
        Ok(())
    }

    /// Every entry of the cache.
    fn entries(&self) -> TestResult<Entries> {
        Entries::read(self.cache.path())
    }

    /// Every file, directory, and symbolic link in the projects' directory, with
    /// its content or link target and its modification time.
    fn files(&self) -> TestResult<BTreeMap<PathBuf, (Vec<u8>, SystemTime)>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![self.root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                let meta = fs::symlink_metadata(&path)?;
                let content = if meta.is_dir() {
                    pending.push(path.clone());
                    Vec::new()
                } else if meta.is_symlink() {
                    fs::read_link(&path)?.as_os_str().as_bytes().to_vec()
                } else {
                    fs::read(&path)?
                };
                files.insert(path, (content, meta.modified()?));
            }
        }
        Ok(files)
    }

    /// Start `kizz build ci` in the directory `dir`, with piped output, and wait
    /// until its task's command creates the file `started` there
    /// ([`support::wait_for_file`]): a build echoes no command output live. Returns
    /// the process and its standard output, which the caller keeps reading, so
    /// `kizz` can still write to it.
    fn start_build(
        &self,
        dir: &str,
    ) -> TestResult<(Child, Lines<BufReader<ChildStdout>>)> {
        let mut child = self
            .command(dir, &["build", "ci"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        support::wait_for_file(&self.root.join(dir).join("started"))?;
        Ok((child, BufReader::new(stdout).lines()))
    }
}

/// Opens a pseudo-terminal and returns its controlling side and its terminal side.
fn open_pty() -> TestResult<(File, File)> {
    // SAFETY: `posix_openpt` takes only flags, and returns a new descriptor or -1.
    let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `fd` is a new open descriptor that nothing else owns.
    let controller = unsafe { File::from_raw_fd(fd) };
    // SAFETY: both calls take an open pseudo-terminal descriptor and nothing else.
    if unsafe { libc::grantpt(controller.as_raw_fd()) } != 0
        || unsafe { libc::unlockpt(controller.as_raw_fd()) } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let mut name: [libc::c_char; 256] = [0; 256];
    // SAFETY: the buffer is writable for the length passed.
    let error = unsafe { libc::ptsname_r(controller.as_raw_fd(), name.as_mut_ptr(), name.len()) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error).into());
    }
    // SAFETY: on success `ptsname_r` wrote a string ended by a zero byte into the
    // buffer, which outlives the borrow.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(OsStr::from_bytes(name.to_bytes()))?;
    Ok((controller, terminal))
}

/// A run of `kizz` on a pseudo-terminal.
struct Session {
    /// The process.
    child: Child,
    /// The controlling side of the pseudo-terminal, where the test types.
    controller: File,
    /// The chunks of output that a reader thread reads from the controlling side.
    chunks: Receiver<Vec<u8>>,
    /// The output so far.
    output: Vec<u8>,
}

impl Session {
    /// Start `command` with a pseudo-terminal as its standard input, output, and
    /// error.
    fn start(mut command: Command) -> TestResult<Self> {
        let (controller, terminal) = open_pty()?;
        command
            .stdin(terminal.try_clone()?)
            .stdout(terminal.try_clone()?)
            .stderr(terminal);
        let child = command.spawn()?;
        // Close this process's copies of the terminal side, so reading ends when
        // `kizz` exits.
        drop(command);
        let (sender, chunks) = mpsc::channel();
        let mut reader = controller.try_clone()?;
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            // Reading fails with `EIO` once no process has the terminal side open.
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                let Some(chunk) = buffer.get(..read) else {
                    break;
                };
                if sender.send(chunk.to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            controller,
            chunks,
            output: Vec::new(),
        })
    }

    /// The output so far, with the terminal's line endings made plain.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).replace("\r\n", "\n")
    }

    /// Wait until the output contains `marker`.
    fn wait_for(
        &mut self,
        marker: &str,
    ) -> TestResult {
        while !self.text().contains(marker) {
            match self.chunks.recv_timeout(TIMEOUT) {
                Ok(chunk) => self.output.extend(chunk),
                Err(error) => {
                    return Err(format!("no {marker:?} ({error}): {}", self.text()).into());
                },
            }
        }
        Ok(())
    }

    /// Type `line` and a line break.
    fn answer(
        &mut self,
        line: &str,
    ) -> TestResult {
        self.controller.write_all(format!("{line}\n").as_bytes())?;
        Ok(())
    }

    /// Wait for `kizz` to exit and for the rest of its output; return its exit code
    /// and its whole output.
    fn finish(mut self) -> TestResult<(Option<i32>, String)> {
        let status = self.child.wait()?;
        loop {
            match self.chunks.recv_timeout(TIMEOUT) {
                Ok(chunk) => self.output.extend(chunk),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("the output did not end: {}", self.text()).into());
                },
            }
        }
        Ok((status.code(), self.text()))
    }
}

/// After a project directory is deleted, `kizz cache clean` removes its entries,
/// without asking, and keeps every other project's entries and files.
#[test]
fn clean_removes_a_deleted_projects_entries_and_keeps_the_others() -> TestResult {
    let project = Project::new()?;
    for dir in ["one", "two"] {
        project.kizz_md(dir, &[
            ("Use", "run(\"cat\", \"out.txt\")"),
            ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")"),
        ])?;
        project.build(dir)?;
    }
    let one = project.path("one");
    let two = project.path("two");
    let before = project.entries()?;
    let deleted = before.under(&one);
    assert_eq!(deleted.tasks.len(), 2, "{deleted:#?}");
    assert_eq!(deleted.positions.len(), 2, "{deleted:#?}");
    assert_eq!(deleted.orders.len(), 2, "{deleted:#?}");
    assert_eq!(deleted.steps.len(), 2, "{deleted:#?}");
    assert!(!deleted.writers.is_empty(), "{deleted:#?}");
    assert_eq!(before.under(&two).tasks.len(), 2, "{before:#?}");

    fs::remove_dir_all(&one)?;
    let files = project.files()?;
    let run = project.run("", &["cache", "clean"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{run:?}");
    assert!(
        lines
            .first()
            .is_some_and(|line| line.starts_with("checked ")),
        "{run:?}"
    );
    assert_eq!(
        lines.get(1).copied(),
        Some(format!("removed {}", deleted.counts()).as_str()),
        "{run:?}"
    );
    assert_eq!(project.entries()?, before.outside(&one));
    assert_eq!(project.files()?, files);
    assert!(!project.cache.path().join(LOCK_FILE_NAME).exists());

    // A second clean finds nothing more to remove.
    let again = project.run("", &["cache", "clean"])?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert!(
        again
            .stdout
            .ends_with("nothing to remove: no cache entry is about a file that no longer exists\n"),
        "{again:?}"
    );
    assert_eq!(project.entries()?, before.outside(&one));
    Ok(())
}

/// `kizz cache clean` removes a step that depends on a file that has since been
/// deleted, as a whole record, and keeps a step that depends on a file that never
/// existed, with the task records and positions of their existing `kizz.md`.
#[test]
fn clean_removes_steps_on_deleted_files_and_keeps_steps_on_files_that_never_existed() -> TestResult
{
    let project = Project::new()?;
    project.write("input.txt", "input\n")?;
    project.kizz_md("", &[
        ("Read", "run(\"cat\", \"input.txt\")"),
        ("Probe", "run(\"test\", \"-e\", \"never.txt\")"),
    ])?;
    project.build("")?;
    let before = project.entries()?;
    let step = |argv: &[&str]| {
        before
            .steps
            .iter()
            .find(|(_, record)| record.spec.argv == argv)
            .cloned()
            .ok_or_else(|| format!("no step {argv:?}: {before:#?}"))
    };
    let read = step(&["cat", "input.txt"])?;
    let probe = step(&["test", "-e", "never.txt"])?;
    assert!(
        probe.1.observations.iter().any(|observation| {
            observation.path == project.path("never.txt")
                && observation.state == kizz_store::PathState::Absent
        }),
        "{probe:#?}"
    );

    fs::remove_file(project.path("input.txt"))?;
    let files = project.files()?;
    let run = project.run("", &["cache", "clean"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout.ends_with(
            "removed 1 step record, 0 step positions, 0 task records, 0 learned-order entries, \
             0 last-writer entries\n"
        ),
        "{run:?}"
    );
    let after = project.entries()?;
    let expected = Entries {
        steps: before
            .steps
            .iter()
            .filter(|(key, _)| *key != read.0)
            .cloned()
            .collect(),
        ..before.clone()
    };
    assert_eq!(after, expected);
    assert!(after.steps.contains(&probe));
    assert_eq!(project.files()?, files);

    // The step on the deleted file runs again, and the other one stays cached.
    let rebuild = project.run("", &["--verbose", "build", "ci"])?;
    assert_eq!(rebuild.status, Some(0), "{rebuild:?}");
    let _final = support::final_line(&rebuild.stdout);
    assert!(
        rebuild
            .stdout
            .starts_with("Read  step 1  cat input.txt  started\n"),
        "{rebuild:?}"
    );
    assert!(
        rebuild.stdout.contains("\nRead  kizz.md:3  new  OK  "),
        "{rebuild:?}"
    );
    assert!(
        rebuild.stdout.contains("\n  step 1  cat input.txt  OK"),
        "{rebuild:?}"
    );
    assert!(
        rebuild
            .stdout
            .contains("\nProbe  kizz.md:10  unchanged  OK  "),
        "{rebuild:?}"
    );
    Ok(())
}

/// `kizz cache reset` in a directory shows what it will remove, asks, and only
/// after confirmation removes the entries for the tasks under it, and nothing else.
#[test]
fn reset_in_a_directory_removes_only_its_tasks_entries_after_confirmation() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Top", "run(\"cat\", \"sub/sub.txt\")")])?;
    project.kizz_md("sub", &[(
        "Sub",
        "run(\"sh\", \"-c\", \"echo sub > sub.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.kizz_md("other", &[(
        "Other",
        "run(\"sh\", \"-c\", \"echo other > other.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let sub = project.path("sub");
    let before = project.entries()?;
    let removed = before.under(&sub);
    assert_eq!(removed.tasks.len(), 1, "{before:#?}");
    assert!(!removed.steps.is_empty() && !removed.writers.is_empty());
    assert_eq!(before.under(&project.path("other")).tasks.len(), 1);
    let files = project.files()?;
    let (description, counts) = before.reset_counts(&sub);

    let mut session = Session::start(project.command("sub", &["cache", "reset"]))?;
    session.wait_for(QUESTION)?;
    session.answer("y")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(
        output,
        format!(
            "kizz cache reset wipes every entry for the tasks under `{}`: {}\n{QUESTION}y\n\
             removed {}\n",
            sub.display(),
            description,
            counts
        )
    );
    assert_eq!(project.entries()?, before.after_reset(&sub));
    assert_eq!(project.files()?, files);
    assert!(!project.cache.path().join(LOCK_FILE_NAME).exists());
    Ok(())
}

/// Declining the confirmation changes nothing, and `kizz cache reset --all` empties
/// the cache after confirmation.
#[test]
fn declining_changes_nothing_and_reset_all_empties_the_cache_after_confirmation() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[
        ("Use", "run(\"cat\", \"out.txt\")"),
        ("Make", "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")"),
    ])?;
    project.build("")?;
    let before = project.entries()?;
    assert!(!before.is_empty());
    let files = project.files()?;

    for (args, answer) in [
        (&["cache", "reset"][..], "n"),
        (&["cache", "reset"][..], ""),
        (&["cache", "reset", "--all"][..], "no"),
    ] {
        let mut session = Session::start(project.command("", args))?;
        session.wait_for(QUESTION)?;
        session.answer(answer)?;
        let (status, output) = session.finish()?;
        assert_eq!(status, Some(0), "{args:?}: {output}");
        assert!(
            output.ends_with(&format!(
                "{QUESTION}{answer}\nreset declined; nothing was removed\n"
            )),
            "{args:?}: {output}"
        );
        assert_eq!(project.entries()?, before, "{args:?}");
    }

    let mut session = Session::start(project.command("", &["cache", "reset", "--all"]))?;
    session.wait_for(QUESTION)?;
    session.answer("yes")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(
        output,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}\n{QUESTION}yes\nwiped the \
             whole cache: removed {}\n",
            project.cache.path().display(),
            before.description(),
            before.counts()
        )
    );
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);

    // An empty cache has nothing to remove, so nothing is asked.
    let empty = Session::start(project.command("", &["cache", "reset", "--all"]))?;
    let (status, output) = empty.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(
        output.ends_with("is empty; nothing to remove\n"),
        "{output}"
    );
    Ok(())
}

/// `kizz cache clean` never asks for confirmation, even on a terminal, and
/// `--yes` skips a reset's question there.
#[test]
fn clean_never_asks_and_yes_skips_the_question() -> TestResult {
    let project = Project::new()?;
    project.write("a/in.txt", "a")?;
    project.kizz_md("a", &[("A", "run(\"sh\", \"-c\", \"cat in.txt > a.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")")])?;
    project.kizz_md("b", &[("B", "run(\"sh\", \"-c\", \"echo b > b.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")")])?;
    project.build("")?;
    fs::remove_file(project.path("a/in.txt"))?;
    let before = project.entries()?;
    let files = project.files()?;

    let clean = Session::start(project.command("", &["cache", "clean"]))?;
    let (status, output) = clean.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains("[y/N]"), "{output}");
    assert!(output.contains("\nremoved 1 step record, "), "{output}");
    let cleaned = project.entries()?;
    assert_eq!(cleaned.steps.len(), before.steps.len().saturating_sub(1));
    assert_eq!(
        cleaned.outside(&project.path("a")),
        before.outside(&project.path("a"))
    );

    let reset = Session::start(project.command("b", &["cache", "reset", "--yes"]))?;
    let (status, output) = reset.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains("[y/N]"), "{output}");
    assert!(output.contains("\nremoved 1 step record, "), "{output}");
    assert_eq!(project.entries()?, cleaned.after_reset(&project.path("b")));

    let all = Session::start(project.command("", &["cache", "reset", "--all", "--yes"]))?;
    let (status, output) = all.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains("[y/N]"), "{output}");
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);
    Ok(())
}

/// Without a terminal, a reset refuses to run unless `--yes` is given, and `--yes`
/// skips the confirmation.
#[test]
fn without_a_terminal_a_reset_refuses_unless_yes_is_given() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Top",
        "run(\"sh\", \"-c\", \"echo top > top.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.kizz_md("sub", &[(
        "Sub",
        "run(\"sh\", \"-c\", \"echo sub > sub.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let sub = project.path("sub");
    let before = project.entries()?;
    let files = project.files()?;

    for args in [&["cache", "reset"][..], &["cache", "reset", "--all"][..]] {
        let run = project.run("sub", args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert_eq!(run.stderr, format!("{NO_TERMINAL}\n"), "{args:?}: {run:?}");
        assert!(!run.stdout.contains("removed"), "{args:?}: {run:?}");
        assert_eq!(project.entries()?, before, "{args:?}");
    }

    let reset = project.run("sub", &["cache", "reset", "--yes"])?;
    assert_eq!(reset.status, Some(0), "{reset:?}");
    assert_eq!(reset.stderr, "", "{reset:?}");
    assert!(!reset.stdout.contains("[y/N]"), "{reset:?}");
    assert_eq!(project.entries()?, before.after_reset(&sub));

    let all = project.run("sub", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(all.status, Some(0), "{all:?}");
    assert_eq!(all.stderr, "", "{all:?}");
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);
    Ok(())
}

/// `kizz cache reset --all` also empties a cache whose schema version differs,
/// which the other cache commands refuse to open.
#[test]
fn reset_all_empties_a_cache_with_another_schema_version() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let before = project.entries()?;
    let other = SCHEMA_VERSION
        .checked_add(1)
        .ok_or("no next schema version")?;
    {
        let store = Store::open(project.cache.path())?;
        let mut txn = store.write()?;
        txn.put(&SchemaKey, &SchemaVersion { version: other })?;
        txn.commit()?;
        store.close()?;
    }
    assert!(matches!(
        Store::open(project.cache.path()),
        Err(StoreError::SchemaMismatch { found, .. }) if found == other
    ));

    for args in [
        &["cache", "clean"][..],
        &["cache", "reset", "--yes"][..],
        &["cache", "optimize"][..],
    ] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(
            run.stderr.contains(&format!(
                "has schema version {other}, but this kizz uses schema version {SCHEMA_VERSION}; \
                 run `kizz cache reset --all` to wipe the cache"
            )),
            "{args:?}: {run:?}"
        );
    }

    let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}\nthe cache has schema \
             version {other}, and this kizz uses schema version {SCHEMA_VERSION}\nwiped the whole \
             cache: removed {}\n",
            project.cache.path().display(),
            before.description(),
            before.counts()
        )
    );
    assert!(project.entries()?.is_empty());
    Ok(())
}

/// A file source record of the stored content `stored`, with one validator.
fn file_source(stored: &StoredContent) -> SourceRecord {
    SourceRecord {
        validator: Validator::new([(ValidatorKind::ETag, "\"1\"".to_owned())]),
        revision: Some("\"1\"".to_owned()),
        checked_at_nanos: 1,
        content: SourceContent::File {
            file: FileContent {
                hashes: stored.hashes,
                size: stored.size,
                executable: false,
            },
        },
    }
}

/// The destination record of a mirror of `source` that wrote one file of `stored`.
fn mirror_of(
    source: &str,
    stored: &StoredContent,
) -> DestinationRecord {
    DestinationRecord {
        source: source.to_owned(),
        files: [(RelativePath::new("a.md"), stored.hashes)].into(),
        created_dirs: [RelativePath::new("")].into(),
    }
}

/// `kizz cache reset --all --yes` on a cache with a `fetch/` directory wipes the
/// fetch store with the database, says so, and counts its records; it leaves no
/// `fetch/` directory. A cache whose only content is a `fetch/` directory is not
/// empty, and the reset removes it too.
#[test]
fn reset_all_leaves_no_fetch_directory() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let before = project.entries()?;
    let cache = project.cache.path();
    let fetch = cache.join(FETCH_DIR);
    {
        let store = Store::open(cache)?;
        let files = store.fetch_files();
        let stored = files.write(&mut &b"fetched\n"[..])?;
        fs::create_dir_all(files.git_dir().join("remote.git"))?;
        fs::write(files.temporary_dir().join("left"), "partial")?;
        let url = "git+https://example.com/docs.git//a.md?ref=main";
        let mut txn = store.write()?;
        txn.put(&SourceKey(url.to_owned()), &file_source(&stored))?;
        txn.put(
            &PathKey(project.path("vendor/docs")),
            &mirror_of(url, &stored),
        )?;
        txn.commit()?;
        store.close()?;
    }
    assert!(fetch.is_dir());
    let files = project.files()?;

    let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert_eq!(
        run.stdout,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}, 1 source record, 1 \
             destination record\nthe reset also removes the fetched content in `{}`\nwiped the \
             whole cache: removed {}, 1 source record, 1 destination record, and the fetched \
             content\n",
            cache.display(),
            before.description(),
            fetch.display(),
            before.counts()
        )
    );
    assert!(!fetch.exists());
    assert!(!cache.join("fetch.wiped").exists());
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);

    // The cache now holds an empty database and, again, a fetch directory.
    fs::create_dir_all(fetch.join("tmp"))?;
    fs::write(fetch.join("tmp/left"), "partial")?;
    let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let empty = Entries::default();
    assert_eq!(
        run.stdout,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}\nthe reset also removes \
             the fetched content in `{}`\nwiped the whole cache: removed {}, and the fetched \
             content\n",
            cache.display(),
            empty.description(),
            fetch.display(),
            empty.counts()
        )
    );
    assert!(!fetch.exists());
    Ok(())
}

/// `kizz cache clean` cleans the fetch store without asking: with two content files
/// of which a source record references one, it removes the other; it removes the
/// destination record of a mirror whose directory is gone and keeps the one whose
/// directory exists; it removes a leftover temporary file; it says how many of each
/// it removed; and it changes no project file. A second clean finds nothing more.
#[test]
fn clean_removes_unreferenced_fetched_content_and_records_of_gone_mirrors() -> TestResult {
    let project = Project::new()?;
    project.write("vendor/docs/a.md", "a\n")?;
    project.write("old/docs/a.md", "a\n")?;
    let mirror = project.path("vendor/docs");
    let gone_mirror = project.path("old/docs");
    let cache = project.cache.path();
    let url = "git+https://example.com/docs.git//?ref=main";
    let (referenced, unreferenced) = {
        let store = Store::open(cache)?;
        let files = store.fetch_files();
        let referenced = files.write(&mut &b"referenced\n"[..])?;
        let unreferenced = files.write(&mut &b"unreferenced\n"[..])?;
        fs::write(files.temporary_dir().join("left"), "partial")?;
        let mut txn = store.write()?;
        txn.put(&SourceKey(url.to_owned()), &file_source(&referenced))?;
        txn.put(&PathKey(mirror.clone()), &mirror_of(url, &referenced))?;
        txn.put(&PathKey(gone_mirror.clone()), &mirror_of(url, &referenced))?;
        txn.commit()?;
        store.close()?;
        (referenced, unreferenced)
    };
    fs::remove_dir_all(project.path("old"))?;
    let files = project.files()?;

    let run = project.run("", &["cache", "clean"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert_eq!(
        run.stdout,
        "checked 2 recorded paths; 1 no longer exists\nremoved 0 step records, 0 step \
         positions, 0 task records, 0 learned-order entries, 0 last-writer entries, 1 \
         destination record; 1 content file that no source record references and 1 temporary \
         file from the fetch store\n"
    );
    assert_eq!(project.files()?, files);
    {
        let store = Store::open(cache)?;
        let fetch_files = store.fetch_files();
        assert!(fetch_files.contains(&referenced.hashes.blake3));
        assert!(!fetch_files.contains(&unreferenced.hashes.blake3));
        assert_eq!(fs::read_dir(fetch_files.temporary_dir())?.count(), 0);
        let txn = store.read()?;
        assert_eq!(txn.scan::<SourceRecord>(&[])?.len(), 1);
        let mirrors: Vec<PathBuf> = txn
            .scan::<DestinationRecord>(&[])?
            .into_iter()
            .map(|(key, _)| key.0)
            .collect();
        assert_eq!(mirrors, [mirror]);
        drop(txn);
        store.close()?;
    }

    let again = project.run("", &["cache", "clean"])?;
    assert_eq!(again.status, Some(0), "{again:?}");
    assert_eq!(
        again.stdout,
        "checked 1 recorded path; 0 no longer exist\nnothing to remove: no cache entry is \
         about a file that no longer exists\n"
    );
    Ok(())
}

/// A cache stamped with another identity is refused by `kizz build`, `kizz why`,
/// `kizz cache clean`, `kizz cache reset PATH` and `kizz cache optimize`, which exit
/// with status 2, print the error, and change nothing; `kizz cache reset --all` then
/// names what differs and wipes the cache, and the next build succeeds and stamps the
/// current identity.
#[test]
fn a_cache_of_another_identity_is_refused_until_reset_all() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("sub", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("sub")?;
    let before = project.entries()?;
    let current = CacheIdentity::current();
    let mut other = current.clone();
    other.host.push_str(".elsewhere");
    other.machine = String::from("other-architecture");
    {
        let store = Store::open(project.cache.path())?;
        let mut txn = store.write()?;
        txn.put(&IdentityKey, &other)?;
        txn.commit()?;
        store.close()?;
    }
    let differences = other.differences(&current);
    assert_eq!(
        differences
            .iter()
            .map(|difference| difference.part)
            .collect::<Vec<_>>(),
        vec![IdentityPart::Host, IdentityPart::Machine]
    );
    let error = format!(
        "error: the cache database at `{}` belongs to another machine or user, so kizz \
         refuses to use it: {}; the cache is not portable between machines and users; run \
         `kizz cache reset --all` to wipe the cache, or set `KIZZ_CACHE_DIR` to use another \
         cache\n",
        project.cache.path().join(DATABASE_DIR).display(),
        identity_differences_text(&differences)
    );
    let inventory = Store::inventory(project.cache.path())?;
    assert_eq!(inventory.identity.as_ref(), Some(&other));
    let files = project.files()?;

    for (dir, args) in [
        ("sub", &["build", "ci"][..]),
        ("sub", &["why"][..]),
        ("", &["cache", "clean"][..]),
        ("", &["cache", "reset", "sub", "--yes"][..]),
        ("", &["cache", "optimize"][..]),
    ] {
        let run = project.run(dir, args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(run.stderr.contains(&error), "{args:?}: {run:?}");
        assert!(
            run.stderr
                .contains("; machine architecture: \"other-architecture\" in the cache, \""),
            "{args:?}: {run:?}"
        );
        assert_eq!(
            Store::inventory(project.cache.path())?,
            inventory,
            "{args:?}"
        );
        assert_eq!(project.files()?, files, "{args:?}");
    }

    let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}\nthe cache belongs to \
             another machine or user: {}\nwiped the whole cache: removed {}\n",
            project.cache.path().display(),
            before.description(),
            identity_differences_text(&differences),
            before.counts()
        )
    );
    assert!(
        run.stdout
            .contains("; machine architecture: \"other-architecture\" in the cache, \""),
        "{run:?}"
    );
    assert_eq!(
        Store::inventory(project.cache.path())?,
        kizz_store::Inventory::default()
    );

    project.build("sub")?;
    assert_eq!(
        Store::inventory(project.cache.path())?.identity,
        Some(current)
    );
    assert!(!project.entries()?.is_empty());
    Ok(())
}

/// A cache of this schema version whose identity was removed is refused like one of
/// another identity, not adopted: `kizz build`, `kizz why`, `kizz cache clean`,
/// `kizz cache reset PATH` and `kizz cache optimize` exit with status 2, print the
/// missing-identity error, and change nothing; `kizz cache reset --all` then says that
/// the identity is missing and wipes the cache, and the next build succeeds and stamps
/// the current identity.
#[test]
fn a_cache_without_an_identity_is_refused_until_reset_all() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("sub", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("sub")?;
    let before = project.entries()?;
    assert!(!before.is_empty());
    {
        let store = Store::open(project.cache.path())?;
        let mut txn = store.write()?;
        txn.delete::<CacheIdentity>(&IdentityKey)?;
        txn.commit()?;
        store.close()?;
    }
    let error = format!(
        "error: the cache database at `{}` has no cache identity, so kizz cannot tell which \
         machine and user it belongs to and refuses to use it; the cache is not portable \
         between machines and users; run `kizz cache reset --all` to wipe the cache, or set \
         `KIZZ_CACHE_DIR` to use another cache\n",
        project.cache.path().join(DATABASE_DIR).display()
    );
    let inventory = Store::inventory(project.cache.path())?;
    assert_eq!(inventory.schema_version, Some(SCHEMA_VERSION));
    assert_eq!(inventory.identity, None);
    let files = project.files()?;

    for (dir, args) in [
        ("sub", &["build", "ci"][..]),
        ("sub", &["why"][..]),
        ("", &["cache", "clean"][..]),
        ("", &["cache", "reset", "sub", "--yes"][..]),
        ("", &["cache", "optimize"][..]),
    ] {
        let run = project.run(dir, args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert!(run.stderr.contains(&error), "{args:?}: {run:?}");
        assert_eq!(
            Store::inventory(project.cache.path())?,
            inventory,
            "{args:?}"
        );
        assert_eq!(project.files()?, files, "{args:?}");
    }

    let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        format!(
            "kizz cache reset --all wipes the whole cache at `{}`: {}\nthe cache has no cache \
             identity, so kizz cannot tell which machine and user it belongs to\nwiped the \
             whole cache: removed {}\n",
            project.cache.path().display(),
            before.description(),
            before.counts()
        )
    );
    assert_eq!(
        Store::inventory(project.cache.path())?,
        kizz_store::Inventory::default()
    );

    project.build("sub")?;
    assert_eq!(
        Store::inventory(project.cache.path())?.identity,
        Some(CacheIdentity::current())
    );
    assert!(!project.entries()?.is_empty());
    Ok(())
}

/// A `kizz` started with another umask, which the test sets in the child before it
/// runs, is refused a cache that a `kizz` with the default umask created, and the
/// error names the umask, stored and current.
#[test]
fn a_kizz_with_another_umask_is_refused_the_cache() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let stored = Store::inventory(project.cache.path())?
        .identity
        .ok_or("the build stamped no identity")?;
    assert_eq!(stored, CacheIdentity::current());
    let umask: libc::mode_t = if stored.umask == Some(0o027) {
        0o077
    } else {
        0o027
    };

    let mut command = project.command("", &["build", "ci"]);
    // SAFETY: the closure runs in the child between `fork` and `exec`, and calls only
    // `umask`, which is async-signal-safe and cannot fail.
    unsafe {
        command.pre_exec(move || {
            libc::umask(umask);
            Ok(())
        });
    }
    let output = command.output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "belongs to another machine or user, so kizz refuses to use it: umask: {} in \
             the cache, {umask:04o} now; the cache is not portable between machines and \
             users",
            IdentityPart::Umask.value(&stored)
        )),
        "{stderr}"
    );
    assert_eq!(
        Store::inventory(project.cache.path())?.identity,
        Some(stored)
    );
    Ok(())
}

/// A cache command started during a build waits for the build's clone, says at
/// once what it is waiting for, removes nothing while it waits, and runs once the
/// build has ended and merged its results.
#[test]
fn a_cache_command_started_during_a_build_waits_for_the_lock() -> TestResult {
    for args in [
        &["cache", "clean"][..],
        &["cache", "reset", "--yes"][..],
        &["cache", "reset", "--all", "--yes"][..],
    ] {
        let project = Project::new()?;
        project.kizz_md("", &[("Hold", HOLD)])?;
        // A first build records the step; without `go` the step runs again.
        project.write("go", "")?;
        project.build("")?;
        fs::remove_file(project.path("go"))?;
        fs::remove_file(project.path("started"))?;
        let recorded = project.entries()?;
        assert!(!recorded.steps.is_empty(), "{args:?}");
        let (build, build_lines) = project.start_build("")?;

        let mut waiting = project
            .command("", args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = waiting.stderr.take().ok_or("no standard error")?;
        let mut lines = BufReader::new(stderr).lines();
        let first = lines
            .next()
            .ok_or("the cache command ended without waiting")??;
        assert!(
            first.starts_with(&format!(
                "waiting for the kizz cache, which is in use by process {} ",
                build.id()
            )),
            "{args:?}: {first}"
        );
        assert!(
            first.ends_with(" --color never --no-banner build ci"),
            "{args:?}: {first}"
        );
        assert!(
            waiting.try_wait()?.is_none(),
            "{args:?}: the cache command did not wait"
        );
        assert_eq!(project.entries()?, recorded, "{args:?}");

        project.write("go", "")?;
        let build_rest: Vec<String> = build_lines.collect::<Result<_, _>>()?;
        let build = build.wait_with_output()?;
        assert_eq!(build.status.code(), Some(0), "{build:?} {build_rest:?}");
        let output = waiting.wait_with_output()?;
        let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {output:?} {rest:?}"
        );
        assert_eq!(rest, Vec::<String>::new(), "{args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("removed ") || stdout.contains("nothing to remove"),
            "{args:?}: {output:?}"
        );
        assert!(!project.cache.path().join(LOCK_FILE_NAME).exists());
        if args == ["cache", "clean"] {
            // The clean keeps live records; this alone does not show the order.
            assert!(!project.entries()?.steps.is_empty(), "{args:?}");
        } else {
            // A reset that ran before the build merged would see the merge put the
            // step record back; no step record shows that it ran after the merge.
            assert_eq!(project.entries()?.steps, Vec::new(), "{args:?}");
        }
    }
    Ok(())
}

/// The step record of `entries` that ran in `cwd` with `last` as its last argument.
fn record_of(
    entries: &Entries,
    cwd: &Path,
    last: &str,
) -> TestResult<(StepKey, StepRecord)> {
    entries
        .steps
        .iter()
        .find(|(_, record)| {
            record.spec.cwd == cwd && record.spec.argv.last().map(String::as_str) == Some(last)
        })
        .cloned()
        .ok_or_else(|| format!("no step record of {last:?} in {}", cwd.display()).into())
}

/// The owners of `record`, in order.
fn owners(record: &(StepKey, StepRecord)) -> Vec<TaskId> {
    record.1.owners.iter().cloned().collect()
}

/// The last argument of the first configuration of the steps in [`Owned`].
const FIRST: &str = "cat in.txt && echo v1";

/// The last argument of the second configuration of the steps in [`Owned`].
const SECOND: &str = "cat in.txt && echo v2";

/// The start of the line of a verbose build that says that `Mine`, in its first
/// configuration, was fully cached.
const MINE_CACHED: &str = "Mine  inside/kizz.md:3  unchanged  OK  ";

/// The projects of the end-to-end reset regressions: `inside/kizz.md` has the task
/// `Mine`, whose step runs with an absolute `cwd` outside `inside`, and
/// `outside/kizz.md` has the task `Theirs`, whose step runs with an absolute `cwd`
/// in `inside/work`; each file also has the task `Shared`, with the same block, whose
/// step runs in `common`.
struct Owned<'p> {
    /// The projects and the cache.
    project: &'p Project,
    /// The directory that the test resets.
    inside: PathBuf,
    /// Where the step of `Mine` runs.
    elsewhere: PathBuf,
    /// Where the step of `Theirs` runs.
    work: PathBuf,
    /// Where the shared step runs.
    common: PathBuf,
    /// The task `Mine`.
    mine: TaskId,
    /// The task `Shared` in `inside`.
    inside_shared: TaskId,
    /// The task `Theirs`.
    theirs: TaskId,
    /// The task `Shared` outside `inside`.
    outside_shared: TaskId,
}

impl<'p> Owned<'p> {
    /// The projects, with the files that the steps read.
    fn new(project: &'p Project) -> TestResult<Self> {
        project.write("elsewhere/in.txt", "mine\n")?;
        project.write("inside/work/in.txt", "theirs\n")?;
        project.write("common/shared.txt", "shared\n")?;
        let task = |dir: &str, index: u32| {
            TaskId {
                file: project.path(dir).join("kizz.md"),
                index,
            }
        };
        Ok(Self {
            project,
            inside: project.path("inside"),
            elsewhere: project.path("elsewhere"),
            work: project.path("inside/work"),
            common: project.path("common"),
            mine: task("inside", 0),
            inside_shared: task("inside", 1),
            theirs: task("outside", 0),
            outside_shared: task("outside", 1),
        })
    }

    /// Write both `kizz.md` files, with the configurations `mine` and `theirs`.
    fn configure(
        &self,
        mine: &str,
        theirs: &str,
    ) -> TestResult {
        let shared = format!(
            "run(\"cat\", \"shared.txt\", cwd = \"{}\")",
            self.common.display()
        );
        let block = |cwd: &Path, version: &str| {
            format!(
                "run(\"sh\", \"-c\", \"cat in.txt && echo {version}\", cwd = \"{}\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
                cwd.display()
            )
        };
        self.project.kizz_md("inside", &[
            ("Mine", &block(&self.elsewhere, mine)),
            ("Shared", &shared),
        ])?;
        self.project.kizz_md("outside", &[
            ("Theirs", &block(&self.work, theirs)),
            ("Shared", &shared),
        ])
    }

    /// Run `kizz --verbose build ci` in the projects' directory, which must succeed
    /// and end with its final line ([`support::final_line`]), and return its
    /// standard output.
    fn build(&self) -> TestResult<String> {
        let run = self.project.run("", &["--verbose", "build", "ci"])?;
        assert_eq!(run.status, Some(0), "{run:?}");
        let _final = support::final_line(&run.stdout);
        Ok(run.stdout)
    }

    /// Build both configurations, the first configuration of `Mine` again, which is
    /// cached on its historical record, and the second again, so the first
    /// configuration of each task is historical.
    fn history(&self) -> TestResult {
        self.configure("v1", "v1")?;
        self.build()?;
        self.configure("v2", "v2")?;
        self.build()?;
        self.configure("v1", "v2")?;
        let restored = self.build()?;
        assert!(restored.contains(MINE_CACHED), "{restored}");
        self.configure("v2", "v2")?;
        self.build()?;
        Ok(())
    }

    /// Check the owners of every record in `before`, the cache after the history,
    /// and return the keys of the records of `Mine`.
    fn check_history(
        &self,
        before: &Entries,
    ) -> TestResult<Vec<StepKey>> {
        let mut mine = Vec::new();
        for last in [FIRST, SECOND] {
            let record = record_of(before, &self.elsewhere, last)?;
            assert_eq!(owners(&record), slice::from_ref(&self.mine));
            mine.push(record.0);
            let record = record_of(before, &self.work, last)?;
            assert_eq!(owners(&record), slice::from_ref(&self.theirs));
        }
        let shared = record_of(before, &self.common, "shared.txt")?;
        assert_eq!(owners(&shared), [
            self.inside_shared.clone(),
            self.outside_shared.clone()
        ]);
        // Every task that stores a step position owns the record its key names.
        for (key, position) in &before.positions {
            let owned = before
                .steps
                .iter()
                .any(|(step, record)| *step == position.step && record.owners.contains(&key.task));
            assert!(owned, "{key:?}: {before:#?}");
        }
        let mut removed: Vec<StepKey> = before
            .under(&self.inside)
            .steps
            .iter()
            .map(|(key, _)| *key)
            .collect();
        removed.sort();
        mine.sort();
        assert_eq!(removed, mine);
        assert_eq!(before.shared(&self.inside), [shared]);
        Ok(mine)
    }

    /// Check `after`, the cache after the reset of `inside`, against `before`.
    fn check_reset(
        &self,
        before: &Entries,
        after: &Entries,
    ) -> TestResult {
        assert_eq!(after, &before.after_reset(&self.inside));
        for last in [FIRST, SECOND] {
            assert!(
                record_of(after, &self.elsewhere, last).is_err(),
                "{after:#?}"
            );
            let theirs = record_of(before, &self.work, last)?;
            assert!(after.steps.contains(&theirs), "{after:#?}");
        }
        let shared = record_of(after, &self.common, "shared.txt")?;
        assert_eq!(owners(&shared), slice::from_ref(&self.outside_shared));
        assert!(after.tasks.iter().any(|(id, _)| *id == self.theirs));
        assert!(
            after
                .positions
                .iter()
                .any(|(key, _)| key.task == self.theirs)
        );
        let tasks = after.tasks.iter().map(|(id, _)| id);
        let orders = after.orders.iter().map(|(id, _)| id);
        let positioned = after.positions.iter().map(|(key, _)| &key.task);
        assert!(
            tasks
                .chain(orders)
                .chain(positioned)
                .all(|id| !id.file.starts_with(&self.inside)),
            "{after:#?}"
        );
        Ok(())
    }
}

/// A path reset follows the owners of step records, never their working
/// directories, through `kizz build` and `kizz cache reset`:
///
/// * a task under the path whose step runs with an absolute `cwd` outside it has a
///   historical record that is cached when its first configuration is restored before the
///   reset; the reset removes its historical and current records, so restoring the first
///   configuration afterwards runs the command again;
/// * a task outside the path whose step runs with an absolute `cwd` inside it keeps its
///   historical and current records, its step positions, and its task record, so
///   restoring its first configuration afterwards is cached;
/// * a record shared by a task under the path and a task outside it remains, owned by the
///   outside task alone, and the reset's description counts it as shared, not as removed;
///   the task under the path owns it again when it reaches it later.
#[test]
fn a_reset_follows_the_owners_of_step_records_not_their_working_directories() -> TestResult {
    let project = Project::new()?;
    let owned = Owned::new(&project)?;
    owned.history()?;
    let before = project.entries()?;
    let mine_keys = owned.check_history(&before)?;
    let mine_first = record_of(&before, &owned.elsewhere, FIRST)?;
    let theirs_first = record_of(&before, &owned.work, FIRST)?;

    let files = project.files()?;
    let (description, counts) = before.reset_counts(&owned.inside);
    assert!(
        description.starts_with("2 tasks; 2 step records, 2 step positions, 2 task records, "),
        "{description}"
    );
    assert!(
        counts.ends_with(
            "; 1 step record shared with tasks outside it, kept without the tasks under it"
        ),
        "{counts}"
    );
    let reset = project.run("inside", &["cache", "reset", "--yes"])?;
    assert_eq!(reset.status, Some(0), "{reset:?}");
    assert_eq!(reset.stderr, "", "{reset:?}");
    assert_eq!(
        reset.stdout,
        format!(
            "kizz cache reset wipes every entry for the tasks under `{}`: {description}\nremoved \
             {counts}\n",
            owned.inside.display()
        )
    );
    let after = project.entries()?;
    owned.check_reset(&before, &after)?;
    assert!(after.steps.iter().all(|(key, _)| !mine_keys.contains(key)));
    assert_eq!(project.files()?, files);

    // Restoring both first configurations runs the command of the task under the
    // path again, while the task outside it is cached, and the task under the path
    // owns the shared record again.
    owned.configure("v1", "v1")?;
    let rebuilt = owned.build()?;
    for line in [
        "Mine  inside/kizz.md:3  new  OK  ",
        "\n  step 1  sh -c cat in.txt && echo v1  OK",
        "\nTheirs  outside/kizz.md:3  unchanged  OK  ",
        "\nShared  inside/kizz.md:10  unchanged  OK  ",
    ] {
        assert!(rebuilt.contains(line), "{line}: {rebuilt}");
    }
    let again = project.entries()?;
    let mine_again = record_of(&again, &owned.elsewhere, FIRST)?;
    assert_eq!(mine_again.0, mine_first.0);
    assert!(mine_again.1.run_finished > mine_first.1.run_finished);
    assert_eq!(owners(&mine_again), slice::from_ref(&owned.mine));
    let theirs_again = record_of(&again, &owned.work, FIRST)?;
    assert_eq!(theirs_again.0, theirs_first.0);
    assert_eq!(theirs_again.1.run_finished, theirs_first.1.run_finished);
    assert_eq!(owners(&theirs_again), slice::from_ref(&owned.theirs));
    assert_eq!(owners(&record_of(&again, &owned.common, "shared.txt")?), [
        owned.inside_shared.clone(),
        owned.outside_shared.clone()
    ]);
    Ok(())
}

/// The question of a reset on a terminal that would leave mirrored files without a
/// record and has no mirror option.
const QUESTION_KEEPING: &str =
    "Remove these entries and leave the mirrored files in place, untracked? [y/N] ";

/// The source of the mirrors that the tests record straight into the cache.
const MIRROR_URL: &str = "git+https://example.com/docs.git//docs/?ref=main";

/// The files of the recorded mirror of most mirror tests: what the fetch wrote.
const MIRROR_FILES: [(&str, &str); 4] = [
    ("a.md", "a\n"),
    ("deep/b.md", "b\n"),
    ("keep/c.md", "c\n"),
    ("edited.md", "fetched\n"),
];

/// The directories that the fetch of the recorded mirror created.
const MIRROR_DIRS: [&str; 3] = ["", "deep", "keep"];

/// Writes the files of a mirror in the project directory `dir`, each with the
/// content that the fetch wrote, and records the mirror's destination record, with
/// the directories `dirs` that the fetch created, and the content in the fetch
/// store; returns the mirror's directory.
fn put_mirror(
    project: &Project,
    dir: &str,
    files: &[(&str, &str)],
    dirs: &[&str],
) -> TestResult<PathBuf> {
    let root = project.path(dir);
    let store = Store::open(project.cache.path())?;
    let fetch = store.fetch_files();
    let mut record = DestinationRecord {
        source: MIRROR_URL.to_owned(),
        files: BTreeMap::new(),
        created_dirs: dirs.iter().map(|&dir| RelativePath::new(dir)).collect(),
    };
    for &(path, content) in files {
        project.write(&format!("{dir}/{path}"), content)?;
        let stored = fetch.write(&mut content.as_bytes())?;
        record.files.insert(RelativePath::new(path), stored.hashes);
    }
    let mut txn = store.write()?;
    txn.put(&PathKey(root.clone()), &record)?;
    txn.commit()?;
    store.close()?;
    Ok(root)
}

/// The directories of the destination records in the cache, in key order.
fn destinations(project: &Project) -> TestResult<Vec<PathBuf>> {
    let store = Store::open(project.cache.path())?;
    let keys = store
        .read()?
        .scan::<DestinationRecord>(&[])?
        .into_iter()
        .map(|(key, _)| key.0)
        .collect();
    store.close()?;
    Ok(keys)
}

/// A project with a built task, a recorded mirror in `docs` whose `edited.md` was
/// edited since it was fetched and which holds a stray file in `keep`, a vendored
/// directory, and a single fetched file; returns the mirror's directory.
fn mirrored_project(project: &Project) -> TestResult<PathBuf> {
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let docs = put_mirror(project, "docs", &MIRROR_FILES, &MIRROR_DIRS)?;
    project.write("docs/edited.md", "mine\n")?;
    project.write("docs/keep/stray.txt", "no fetch wrote this\n")?;
    project.write("vendored/.kizz.vendor", "")?;
    project.write("vendored/a.md", "a\n")?;
    project.write("single.txt", "a\n")?;
    let store = Store::open(project.cache.path())?;
    let stored = store.fetch_files().write(&mut &b"a\n"[..])?;
    let mut txn = store.write()?;
    txn.put(
        &SourceKey("https://example.com/single.txt".to_owned()),
        &file_source(&stored),
    )?;
    txn.commit()?;
    store.close()?;
    Ok(docs)
}

/// `--yes --remove-mirrors` asks nothing, lists the mirror and its file changed
/// since it was fetched, deletes exactly the recorded files, the edited one
/// included, and the created directory that ends up empty, and keeps the stray
/// file and the directories that hold it, a vendored directory and a single fetched
/// file; then it removes the destination record with the other entries.
#[test]
fn remove_mirrors_deletes_only_recorded_files_and_emptied_directories() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    let before = project.entries()?;

    let run = project.run("", &["cache", "reset", "--yes", "--remove-mirrors"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    assert!(!run.stdout.contains("[y/N]"), "{run:?}");
    for line in [
        format!(
            ": {}, 1 destination record\n",
            before.under(&project.root).description()
        ),
        "the reset removes the destination record of 1 mirror whose files are in the \
         project:\n"
            .to_owned(),
        format!(
            "  `{}` from `{MIRROR_URL}`: 3 recorded files as fetched, 1 changed since fetched, \
             1 directory that the fetch created\n",
            docs.display()
        ),
        format!(
            "    changed since fetched: `{}`\n",
            docs.join("edited.md").display()
        ),
        "deleted 4 mirrored files and 1 directory of 1 mirror\n".to_owned(),
        format!("removed {}, 1 destination record\n", before.counts()),
    ] {
        assert!(run.stdout.contains(&line), "{line:?}: {run:?}");
    }
    for gone in ["a.md", "deep", "keep/c.md", "edited.md"] {
        assert!(!docs.join(gone).exists(), "{gone}");
    }
    assert!(docs.join("keep/stray.txt").is_file());
    assert!(project.path("vendored/.kizz.vendor").is_file());
    assert!(project.path("vendored/a.md").is_file());
    assert!(project.path("single.txt").is_file());
    assert_eq!(destinations(&project)?, Vec::<PathBuf>::new());
    assert!(project.entries()?.is_empty());
    Ok(())
}

/// The files of a mirror are deleted before any record is removed: when a file
/// cannot be deleted, the reset stops with status 2, says what it could not delete
/// and what it deleted before, and keeps every entry, the destination record
/// included, which still lists the files that remain. The recorded `deep/b.md`
/// becomes a directory that holds a file once the question is shown, which no
/// user, root included, can delete as a file.
#[test]
fn a_failed_deletion_keeps_every_record() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    let before = project.entries()?;
    let b_md = docs.join("deep/b.md");

    let mut session = Session::start(project.command("", &["cache", "reset", "--remove-mirrors"]))?;
    session.wait_for(QUESTION)?;
    fs::remove_file(&b_md)?;
    project.write("docs/deep/b.md/inside.txt", "not a file of the mirror\n")?;
    session.answer("y")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(2), "{output}");
    assert!(
        output.contains(&format!("error: cannot delete `{}`: ", b_md.display())),
        "{output}"
    );
    assert!(
        output.contains(
            "; deleted 1 mirrored file and 0 directories before it; no cache entry was \
             removed, so the mirrors' destination records still list the files that remain"
        ),
        "{output}"
    );
    assert!(!docs.join("a.md").exists());
    assert!(b_md.join("inside.txt").is_file());
    assert!(docs.join("keep/c.md").is_file() && docs.join("edited.md").is_file());
    assert_eq!(destinations(&project)?, [docs]);
    assert_eq!(project.entries()?, before);
    Ok(())
}

/// A destination record that names an absolute path or a path with a `..`
/// component is refused by `--yes --remove-mirrors` with status 2 before anything
/// is deleted or removed, and the message names the mirror and each rejected path;
/// the files those paths point at, outside the mirror, and every entry stay.
#[test]
fn remove_mirrors_refuses_a_record_with_rejected_paths() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let docs = project.path("docs");
    let absolute = project.path("outside/abs.md");
    let absolute_text = absolute.to_str().ok_or("not UTF-8")?.to_owned();
    project.write("docs/a.md", "a\n")?;
    project.write("outside/abs.md", "abs\n")?;
    project.write("outside/up.md", "up\n")?;
    let store = Store::open(project.cache.path())?;
    let fetch = store.fetch_files();
    let mut record = DestinationRecord {
        source: MIRROR_URL.to_owned(),
        files: BTreeMap::new(),
        created_dirs: [RelativePath::new("")].into_iter().collect(),
    };
    for (path, content) in [
        ("a.md", "a\n"),
        (absolute_text.as_str(), "abs\n"),
        ("../outside/up.md", "up\n"),
    ] {
        let stored = fetch.write(&mut content.as_bytes())?;
        record.files.insert(RelativePath::new(path), stored.hashes);
    }
    let mut txn = store.write()?;
    txn.put(&PathKey(docs.clone()), &record)?;
    txn.commit()?;
    store.close()?;
    let before = project.entries()?;
    let files = project.files()?;

    let run = project.run("", &["cache", "reset", "--yes", "--remove-mirrors"])?;
    assert_eq!(run.status, Some(2), "{run:?}");
    for part in [
        "error: --remove-mirrors stopped before any change, because the fetch store names \
         paths that are rejected: "
            .to_owned(),
        format!("the mirror `{}` from `{MIRROR_URL}`: ", docs.display()),
        format!("the recorded file {absolute_text:?} ("),
        "the recorded file \"../outside/up.md\" (".to_owned(),
    ] {
        assert!(run.stderr.contains(&part), "{part:?}: {run:?}");
    }
    assert!(!run.stderr.contains("\"a.md\""), "{run:?}");
    assert!(absolute.is_file());
    assert!(project.path("outside/up.md").is_file());
    assert!(docs.join("a.md").is_file());
    assert_eq!(project.files()?, files);
    assert_eq!(project.entries()?, before);
    assert_eq!(destinations(&project)?, [docs]);
    Ok(())
}

/// A created directory of a mirror replaced by a symbolic link to a directory
/// outside the mirror is never deleted through: `--yes --remove-mirrors` deletes
/// the other recorded files and leaves the file with the recorded name in the
/// linked directory, and the link itself.
#[test]
fn remove_mirrors_never_deletes_through_a_symbolic_link() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    project.write("outside/b.md", "b\n")?;
    fs::remove_dir_all(docs.join("deep"))?;
    symlink(project.path("outside"), docs.join("deep"))?;

    let run = project.run("", &["cache", "reset", "--yes", "--remove-mirrors"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout
            .contains("deleted 3 mirrored files and 0 directories of 1 mirror\n"),
        "{run:?}"
    );
    assert!(project.path("outside/b.md").is_file());
    assert!(docs.join("deep").is_symlink());
    assert!(!docs.join("a.md").exists() && !docs.join("edited.md").exists());
    assert_eq!(destinations(&project)?, Vec::<PathBuf>::new());
    Ok(())
}

/// Without a terminal, or with `--yes`, a reset that would leave mirrored files
/// without a record and has no mirror option exits with status 2 and names both
/// options, and changes nothing; both options together are a usage error;
/// `--keep-mirrors` still needs `--yes` without a terminal, and with it removes the
/// records and keeps every file.
#[test]
fn without_a_question_a_mirror_option_is_required() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    let before = project.entries()?;
    let files = project.files()?;
    let no_terminal = format!("{NO_TERMINAL}\n");
    let needed = "error: the reset would leave the files of 1 mirror without a record; pass \
                  --remove-mirrors to delete them or --keep-mirrors to leave them in place, \
                  untracked\n";

    for (args, error) in [
        (&["cache", "reset"][..], needed),
        (&["cache", "reset", "--yes"][..], needed),
        (&["cache", "reset", "--all"][..], needed),
        (&["cache", "reset", "--all", "--yes"][..], needed),
        (
            &[
                "cache",
                "reset",
                "--yes",
                "--remove-mirrors",
                "--keep-mirrors",
            ][..],
            "error: `--remove-mirrors` and `--keep-mirrors` contradict each other; pass one of \
             them\n",
        ),
        (
            &["cache", "reset", "--keep-mirrors"][..],
            no_terminal.as_str(),
        ),
        (
            &["cache", "reset", "--remove-mirrors"][..],
            no_terminal.as_str(),
        ),
    ] {
        let run = project.run("", args)?;
        assert_eq!(run.status, Some(2), "{args:?}: {run:?}");
        assert_eq!(run.stderr, error, "{args:?}: {run:?}");
        assert_eq!(project.entries()?, before, "{args:?}");
        assert_eq!(destinations(&project)?, slice::from_ref(&docs), "{args:?}");
        assert_eq!(project.files()?, files, "{args:?}");
    }

    let run = project.run("", &["cache", "reset", "--yes", "--keep-mirrors"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout
            .contains("--keep-mirrors leaves their files in place, untracked\n"),
        "{run:?}"
    );
    assert_eq!(destinations(&project)?, Vec::<PathBuf>::new());
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);
    Ok(())
}

/// On a terminal without a mirror option, the reset lists the mirror and asks
/// whether to remove the entries and leave the mirrored files untracked: "no"
/// aborts the whole reset, removing no entry of any family and deleting no file;
/// "yes" resets and keeps the files.
#[test]
fn on_a_terminal_the_question_says_the_mirrored_files_stay_untracked() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    let before = project.entries()?;
    let files = project.files()?;

    let mut session = Session::start(project.command("", &["cache", "reset"]))?;
    session.wait_for(QUESTION_KEEPING)?;
    session.answer("n")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(
        output.contains(&format!("  `{}` from `{MIRROR_URL}`: ", docs.display())),
        "{output}"
    );
    assert!(!output.contains(QUESTION), "{output}");
    assert!(
        output.ends_with(&format!(
            "{QUESTION_KEEPING}n\nreset declined; nothing was removed\n"
        )),
        "{output}"
    );
    assert_eq!(project.entries()?, before);
    assert_eq!(destinations(&project)?, slice::from_ref(&docs));
    assert_eq!(project.files()?, files);

    let mut session = Session::start(project.command("", &["cache", "reset"]))?;
    session.wait_for(QUESTION_KEEPING)?;
    session.answer("y")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(
        output.contains(&format!("{QUESTION_KEEPING}y\nremoved ")),
        "{output}"
    );
    assert!(project.entries()?.is_empty());
    assert_eq!(destinations(&project)?, Vec::<PathBuf>::new());
    assert_eq!(project.files()?, files);
    Ok(())
}

/// Either mirror option on a reset that leaves no mirrored file changes nothing
/// about it: it prints and removes what the reset without it does, and deletes
/// nothing. A mirror whose files are all gone leaves nothing behind and needs no
/// option.
#[test]
fn a_mirror_option_without_a_mirror_changes_nothing() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("a", &[("A", "run(\"sh\", \"-c\", \"echo a > a.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")")])?;
    project.kizz_md("b", &[("B", "run(\"sh\", \"-c\", \"echo b > b.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")")])?;
    project.kizz_md("c", &[("C", "run(\"sh\", \"-c\", \"echo c > c.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")")])?;
    project.build("")?;
    let files = project.files()?;
    let plain = project.run("a", &["cache", "reset", "--yes"])?;
    let removing = project.run("b", &["cache", "reset", "--yes", "--remove-mirrors"])?;
    let keeping = project.run("c", &["cache", "reset", "--yes", "--keep-mirrors"])?;
    for run in [&plain, &removing, &keeping] {
        assert_eq!(run.status, Some(0), "{run:?}");
    }
    let path_of = |dir: &str| project.path(dir).display().to_string();
    assert_eq!(
        removing.stdout.replace(&path_of("b"), &path_of("a")),
        plain.stdout
    );
    assert_eq!(
        keeping.stdout.replace(&path_of("c"), &path_of("a")),
        plain.stdout
    );
    assert!(project.entries()?.is_empty());
    assert_eq!(project.files()?, files);

    let gone = put_mirror(&project, "gone", &[("a.md", "a\n")], &[""])?;
    fs::remove_dir_all(&gone)?;
    let run = project.run("", &["cache", "reset", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("mirror"), "{run:?}");
    assert_eq!(destinations(&project)?, Vec::<PathBuf>::new());
    Ok(())
}

/// `kizz cache reset --all` follows the same rules: with `--yes` and no mirror
/// option it is refused, and with `--yes --remove-mirrors` it deletes the mirrored
/// files and leaves no `fetch/` directory.
#[test]
fn reset_all_removes_mirrors_with_the_cache() -> TestResult {
    let project = Project::new()?;
    let docs = mirrored_project(&project)?;
    let run = project.run("", &[
        "cache",
        "reset",
        "--all",
        "--yes",
        "--remove-mirrors",
    ])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout.contains(
            "deleted 4 mirrored files and 1 directory of 1 mirror\nwiped the whole cache"
        ),
        "{run:?}"
    );
    assert!(docs.join("keep/stray.txt").is_file());
    assert!(!docs.join("a.md").exists() && !docs.join("deep").exists());
    assert!(project.path("vendored/a.md").is_file());
    assert!(project.path("single.txt").is_file());
    assert!(!project.cache.path().join(FETCH_DIR).exists());
    assert!(project.entries()?.is_empty());
    Ok(())
}

/// A cache that kizz cannot read as its own, of another identity or another schema
/// version, needs no mirror option for `reset --all --yes`, which wipes it and
/// leaves the mirrored files, and refuses `--remove-mirrors`, since its paths
/// describe another machine, changing nothing.
#[test]
fn a_foreign_cache_refuses_remove_mirrors_and_needs_no_option() -> TestResult {
    for foreign in ["identity", "schema"] {
        let project = Project::new()?;
        let docs = mirrored_project(&project)?;
        {
            let store = Store::open(project.cache.path())?;
            let mut txn = store.write()?;
            if foreign == "identity" {
                let mut other = CacheIdentity::current();
                other.host.push_str(".elsewhere");
                txn.put(&IdentityKey, &other)?;
            } else {
                let version = SCHEMA_VERSION
                    .checked_add(1)
                    .ok_or("no next schema version")?;
                txn.put(&SchemaKey, &SchemaVersion { version })?;
            }
            txn.commit()?;
            store.close()?;
        }
        let inventory = Store::inventory(project.cache.path())?;
        let files = project.files()?;

        let run = project.run("", &[
            "cache",
            "reset",
            "--all",
            "--yes",
            "--remove-mirrors",
        ])?;
        assert_eq!(run.status, Some(2), "{foreign}: {run:?}");
        assert!(
            run.stderr
                .contains("its paths describe another machine or another kizz"),
            "{foreign}: {run:?}"
        );
        assert_eq!(
            Store::inventory(project.cache.path())?,
            inventory,
            "{foreign}"
        );
        assert_eq!(project.files()?, files, "{foreign}");

        let run = project.run("", &["cache", "reset", "--all", "--yes"])?;
        assert_eq!(run.status, Some(0), "{foreign}: {run:?}");
        assert!(!run.stdout.contains("mirror"), "{foreign}: {run:?}");
        assert!(docs.join("a.md").is_file(), "{foreign}");
        assert_eq!(project.files()?, files, "{foreign}");
        assert_eq!(
            Store::inventory(project.cache.path())?,
            kizz_store::Inventory::default(),
            "{foreign}"
        );
    }
    Ok(())
}

/// Runs `git` with `arguments` in `dir`, with a home of its own and no system
/// configuration, and returns its standard output.
fn git(
    home: &Path,
    dir: &Path,
    arguments: &[&str],
) -> TestResult<String> {
    let output = Command::new("git")
        .args(arguments)
        .env_clear()
        .envs(git_environment(home))
        .env("GIT_AUTHOR_NAME", "Kizz Test")
        .env("GIT_AUTHOR_EMAIL", "test@kizz.invalid")
        .env("GIT_COMMITTER_NAME", "Kizz Test")
        .env("GIT_COMMITTER_EMAIL", "test@kizz.invalid")
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The environment that `git`, and `kizz` when it fetches with git, gets besides
/// the cache: the test's `PATH`, a home of its own, and no system configuration.
fn git_environment(home: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("HOME", home.display().to_string()),
        ("XDG_CONFIG_HOME", home.display().to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
    ]
}

/// The content files of the fetch store, sorted.
fn content_files(project: &Project) -> TestResult<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![project.cache.path().join(FETCH_DIR)];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name() != Some(OsStr::new("git")) {
                    pending.push(path);
                }
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// End to end with real mirrors of a local repository:
/// `kizz cache reset <path> --yes --keep-mirrors` removes the destination record of
/// the mirror under the path and not the one outside it, keeps every source record
/// and content file, and leaves the mirrored files in place; the next build treats
/// them as files with no record and adopts them, since they hold upstream's
/// content, without rewriting them.
#[test]
fn a_path_reset_keeping_mirrors_leaves_files_the_next_build_adopts() -> TestResult {
    let project = Project::new()?;
    let home = project.path("home");
    let upstream = project.path("upstream");
    fs::create_dir_all(&home)?;
    project.write("upstream/docs/a.md", "a\n")?;
    project.write("upstream/docs/sub/b.md", "b\n")?;
    git(&home, &upstream, &[
        "init",
        "--quiet",
        "--initial-branch=main",
    ])?;
    git(&home, &upstream, &["add", "--all"])?;
    git(&home, &upstream, &["commit", "--quiet", "-m", "first"])?;
    let url = format!("git+file://{}//docs/?ref=main", upstream.display());
    for dir in ["inside", "outside"] {
        project.kizz_md(dir, &[(
            "Mirror",
            &format!("fetch(\"{url}\", \"mirror/\")"),
        )])?;
    }
    let kizz = |dir: &str, args: &[&str]| -> TestResult<Run> {
        let output = project
            .command(dir, args)
            .envs(git_environment(&home))
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    };
    for dir in ["inside", "outside"] {
        let run = kizz(dir, &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{dir}: {run:?}");
        let _final = support::final_line(&run.stdout);
    }
    let inside = project.path("inside/mirror");
    let outside = project.path("outside/mirror");
    assert_eq!(destinations(&project)?, [inside.clone(), outside.clone()]);
    let store = Store::open(project.cache.path())?;
    let (sources, recorded) = {
        let txn = store.read()?;
        (
            txn.scan::<SourceRecord>(&[])?,
            txn.get::<DestinationRecord>(&PathKey(inside.clone()))?
                .ok_or("no record of the mirror")?,
        )
    };
    store.close()?;
    let contents = content_files(&project)?;
    let modified = fs::metadata(inside.join("a.md"))?.modified()?;
    let files = project.files()?;

    let run = kizz("", &["cache", "reset", "inside", "--yes", "--keep-mirrors"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout.contains(&format!(
            "  `{}` from `{url}`: 2 recorded files as fetched, 0 changed since fetched, 2 \
             directories that the fetch created\n",
            inside.display()
        )),
        "{run:?}"
    );
    assert!(run.stdout.contains(", 1 destination record\n"), "{run:?}");
    assert_eq!(destinations(&project)?, slice::from_ref(&outside));
    let store = Store::open(project.cache.path())?;
    assert_eq!(store.read()?.scan::<SourceRecord>(&[])?, sources);
    store.close()?;
    assert_eq!(content_files(&project)?, contents);
    assert_eq!(project.files()?, files);

    let run = kizz("inside", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let _final = support::final_line(&run.stdout);
    assert_eq!(destinations(&project)?, [inside.clone(), outside]);
    let store = Store::open(project.cache.path())?;
    let adopted = store
        .read()?
        .get::<DestinationRecord>(&PathKey(inside.clone()))?
        .ok_or("no record of the adopted mirror")?;
    store.close()?;
    assert_eq!(adopted.files, recorded.files);
    assert_eq!(fs::metadata(inside.join("a.md"))?.modified()?, modified);
    assert_eq!(fs::read_to_string(inside.join("sub/b.md"))?, "b\n");
    Ok(())
}

/// The path of `bash` in [`PATH`], if there is one.
fn bash() -> Option<PathBuf> {
    PATH.split(':')
        .map(|dir| Path::new(dir).join("bash"))
        .find(|path| path.is_file())
}

/// Whether `path` is a character or block device, following symbolic links.
fn is_device(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_char_device() || metadata.file_type().is_block_device()
    })
}

/// A write to a device is no output (the "last writers" item under "Database" in
/// the architecture), so a reset has nothing of it
/// to count or remove: `kizz build` runs on a pseudo-terminal that the test opens
/// and makes its controlling terminal, so the commands of two unrelated tasks, which
/// run through `bash -c`, have a controlling terminal, and each opens `/dev/tty`
/// read-write, as bash does on a terminal; the command opens it itself too, so the
/// test does not depend on the version of bash, and fails if there is no
/// controlling terminal. The build stores no last-writer entry for `/dev/tty` or
/// any other device and no learned order, while the step records still hold the
/// write. Without bash the test is skipped, and says so.
#[test]
fn a_write_to_the_terminal_makes_no_last_writer_and_no_order() -> TestResult {
    if bash().is_none() {
        writeln!(
            io::stderr(),
            "NOTICE: a_write_to_the_terminal_makes_no_last_writer_and_no_order: skipped, \
             no bash in {PATH}, so no command runs through `bash -c`"
        )?;
        return Ok(());
    }
    let tty = Path::new("/dev/tty");
    let project = Project::new()?;
    project.kizz_md("", &[
        (
            "One",
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tty; echo one > one.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
        ),
        (
            "Two",
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tty; echo two > two.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
        ),
    ])?;
    let mut command = project.command("", &["build", "ci"]);
    // SAFETY: the closure runs in the child between fork and exec, after its standard
    // input became the terminal side, and calls only `setsid` and `ioctl`, which are
    // async-signal-safe, and reads `errno`.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let (status, output) = Session::start(command)?.finish()?;
    assert_eq!(status, Some(0), "{output}");
    let entries = project.entries()?;
    let written = entries.steps.iter().any(|(_, record)| {
        record.observations.iter().any(|observation| {
            observation.path == tty && observation.access.contains(AccessBits::WRITE)
        })
    });
    assert!(
        written,
        "no step record holds the write to /dev/tty: {entries:#?}"
    );
    assert!(
        entries
            .writers
            .iter()
            .all(|(key, _)| key.0 != tty && !is_device(&key.0)),
        "{entries:#?}"
    );
    let orders: Vec<_> = entries
        .orders
        .iter()
        .filter_map(|(_, order)| order.targets.as_ref()?.get("ci"))
        .collect();
    assert_eq!(orders, [&BTreeSet::new(), &BTreeSet::new()], "{entries:#?}");
    Ok(())
}

/// The names in `<cache>/clones/`; none when it does not exist.
fn clone_names(cache: &Path) -> TestResult<Vec<String>> {
    let dir = cache.join(CLONES_DIR);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// Leaves an orphaned clone of the canonical database in `cache`, made as a run
/// makes it, that alone holds a learned order of `task`.
fn leave_orphan(
    cache: &Path,
    task: &TaskId,
) -> TestResult {
    let details = LockDetails::current();
    let lock = CacheLock::acquire(cache, &details, |_| {})?;
    let clone = create_clone_with(cache, &details, CloneMethod::Copy)?;
    lock.release()?;
    let store = Store::open_clone(cache, &clone.database_dir())?;
    let mut txn = store.write()?;
    txn.put(task, &LearnedOrder::default())?;
    txn.commit()?;
    store.close()?;
    // Releasing the clone's lock without merging leaves it an orphan.
    clone.release();
    Ok(())
}

/// Whether the canonical database of `cache` holds a learned order of `task`.
fn has_order(
    cache: &Path,
    task: &TaskId,
) -> TestResult<bool> {
    let store = Store::open(cache)?;
    let found = store.read()?.get::<LearnedOrder>(task)?.is_some();
    store.close()?;
    Ok(found)
}

/// When the canonical database of `cache` was last compacted, read before a
/// command so that the command's own compaction can be told apart from a build's.
/// Waits a few milliseconds afterwards so that a later compaction has a later stamp.
fn compacted_before(cache: &Path) -> TestResult<Option<u64>> {
    let store = Store::open(cache)?;
    let last = store.last_compacted()?;
    store.close()?;
    thread::sleep(Duration::from_millis(5));
    Ok(last)
}

/// Requires that the canonical database of `cache` was compacted after `before`,
/// with `meta/last-compacted` strictly later than it, and holds no delete or
/// reset marker.
fn assert_compacted_without_markers(
    cache: &Path,
    before: Option<u64>,
    context: &str,
) -> TestResult {
    let store = Store::open(cache)?;
    let after = store.last_compacted()?;
    assert!(
        after.is_some() && after > before,
        "{context}: {before:?} then {after:?}"
    );
    // Pruning finds nothing to remove when the command left no marker.
    assert_eq!(store.prune_markers()?, 0, "{context}");
    store.close()?;
    Ok(())
}

/// `kizz cache clean`, a path reset and `kizz cache reset --all` delete an orphaned
/// clone unread and say so: the learned order that only the clone held is not
/// merged into the cache. After `clean` and the path reset the database was
/// compacted and holds no marker; after `reset --all` no `clones/` is left.
#[test]
fn cache_commands_delete_an_orphaned_clone_without_merging_it() -> TestResult {
    for args in [
        &["cache", "clean"][..],
        &["cache", "reset", "--yes"][..],
        &["cache", "reset", "--all", "--yes"][..],
    ] {
        let project = Project::new()?;
        project.kizz_md("main", &[(
            "Make",
            "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
        )])?;
        project.kizz_md("other", &[("Other", "run(\"true\")")])?;
        project.build("main")?;
        let cache = project.cache.path();
        let task = TaskId {
            file: project.path("other/kizz.md"),
            index: 0,
        };
        leave_orphan(cache, &task)?;
        assert_eq!(clone_names(cache)?.len(), 1, "{args:?}");

        let before = compacted_before(cache)?;
        let run = project.run("main", args)?;
        assert_eq!(run.status, Some(0), "{args:?}: {run:?}");
        assert!(
            run.stdout
                .starts_with("deleted 1 orphaned clone of the cache without merging\n"),
            "{args:?}: {run:?}"
        );
        assert_eq!(clone_names(cache)?, Vec::<String>::new(), "{args:?}");
        assert!(!has_order(cache, &task)?, "{args:?}");
        if args.contains(&"--all") {
            assert!(!cache.join(CLONES_DIR).exists(), "{args:?}");
            assert!(!cache.join("clones.wiped").exists(), "{args:?}");
        } else {
            assert_compacted_without_markers(cache, before, &format!("{args:?}"))?;
        }
    }
    Ok(())
}

/// After `kizz cache clean`, a path reset that removes entries and a path reset
/// under a directory without entries, `meta/last-compacted` is set and the store
/// holds no marker; the empty reset still says that there is nothing to remove.
#[test]
fn clean_and_path_resets_compact_and_leave_no_marker() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("main", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.write("empty/note.txt", "nothing\n")?;
    project.build("main")?;
    let cache = project.cache.path();

    let before = compacted_before(cache)?;
    let run = project.run("main", &["cache", "clean"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_compacted_without_markers(cache, before, "clean")?;

    let before = compacted_before(cache)?;
    let run = project.run("empty", &["cache", "reset", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        run.stdout,
        format!(
            "the cache has no entries for tasks under `{}`; nothing to remove\n",
            project.path("empty").display()
        )
    );
    assert_compacted_without_markers(cache, before, "empty reset")?;

    let before = compacted_before(cache)?;
    let run = project.run("main", &["cache", "reset", "--yes"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(run.stdout.contains("removed "), "{run:?}");
    assert_eq!(project.entries()?.steps, Vec::new());
    assert_compacted_without_markers(cache, before, "path reset")?;
    Ok(())
}

/// A build started while a cache command holds `clones.lock` exclusively and the
/// cache lock, as `kizz cache clean` does while it runs, says that it waits, does
/// not run, and succeeds once the locks are released.
#[test]
fn a_build_started_during_a_clean_waits_for_it() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    let cache = project.cache.path();
    let clones = ClonesLock::exclusive(cache, LockOptions::default(), |_| {})?;
    let lock = CacheLock::acquire(cache, &LockDetails::current(), |_| {})?;

    let mut build = project
        .command("", &["build", "ci"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = build.stderr.take().ok_or("no standard error")?;
    let mut lines = BufReader::new(stderr).lines();
    let waiting = loop {
        let line = lines.next().ok_or("the build ended without waiting")??;
        if line.contains("waiting for the kizz cache") {
            break line;
        }
    };
    assert!(
        waiting.contains(&format!("in use by process {} ", std::process::id())),
        "{waiting}"
    );
    assert!(build.try_wait()?.is_none(), "the build did not wait");
    assert!(!project.path("out.txt").exists());

    lock.release()?;
    drop(clones);
    let output = build.wait_with_output()?;
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    assert_eq!(output.status.code(), Some(0), "{output:?} {rest:?}");
    assert!(project.path("out.txt").exists());
    Ok(())
}

/// The table counts before and after of the line of `kizz cache optimize`,
/// `cache optimized: <n> tables → <m>, <size> → <size>, <time>`; asserts that the
/// line has that form, with each size a number with one decimal and a decimal
/// unit, or whole bytes, and the time seconds with two decimals.
fn optimized_counts(line: &str) -> TestResult<(usize, usize)> {
    let size = |text: &str| -> bool {
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        match text.split_once(' ') {
            Some((number, "B")) => digits(number),
            Some((number, unit)) if ["kB", "MB", "GB", "TB", "PB", "EB"].contains(&unit) => {
                number.split_once('.').is_some_and(|(whole, tenth)| {
                    digits(whole) && tenth.len() == 1 && digits(tenth)
                })
            },
            _ => false,
        }
    };
    let rest = line
        .strip_prefix("cache optimized: ")
        .ok_or_else(|| format!("not the line of optimize: {line}"))?;
    let fields: Vec<&str> = rest.split(", ").collect();
    let [tables, sizes, time] = fields[..] else {
        return Err(format!("not three fields: {line}").into());
    };
    let (before, after) = tables
        .split_once(" → ")
        .ok_or_else(|| format!("no table counts: {line}"))?;
    let (before, noun) = before
        .split_once(' ')
        .ok_or_else(|| format!("no tables: {line}"))?;
    let before: usize = before.parse()?;
    assert_eq!(noun, if before == 1 { "table" } else { "tables" }, "{line}");
    let after: usize = after.parse()?;
    let (from, to) = sizes
        .split_once(" → ")
        .ok_or_else(|| format!("no sizes: {line}"))?;
    assert!(size(from) && size(to), "{line}");
    let seconds = time
        .strip_suffix('s')
        .and_then(|seconds| seconds.split_once('.'))
        .ok_or_else(|| format!("no time: {line}"))?;
    assert!(
        !seconds.0.is_empty()
            && seconds.0.bytes().all(|b| b.is_ascii_digit())
            && seconds.1.len() == 2
            && seconds.1.bytes().all(|b| b.is_ascii_digit()),
        "{line}"
    );
    Ok((before, after))
}

/// Writes a delete marker of the learned order of a task that does not exist into
/// the canonical database of `cache`, under the cache lock, as `kizz cache clean`
/// writes one for each key it removes.
fn write_marker(cache: &Path) -> TestResult {
    let lock = CacheLock::acquire(cache, &LockDetails::current(), |_| {})?;
    let store = Store::open(cache)?;
    let mut txn = store.write()?;
    txn.delete_marked::<LearnedOrder>(&TaskId {
        file: PathBuf::from("/nowhere/kizz.md"),
        index: 0,
    })?;
    txn.commit()?;
    store.close()?;
    lock.release()?;
    Ok(())
}

/// How many delete and reset markers the canonical database of `cache` holds,
/// counted by removing them, under the cache lock.
fn take_markers(cache: &Path) -> TestResult<usize> {
    let lock = CacheLock::acquire(cache, &LockDetails::current(), |_| {})?;
    let store = Store::open(cache)?;
    let markers = store.prune_markers()?;
    store.close()?;
    lock.release()?;
    Ok(markers)
}

/// After several builds, a `kizz cache clean` and a later build, `kizz cache
/// optimize` prints one line in the documented form, with no more tables after than
/// before, sets `meta/last-compacted`, removes a marker since no clone exists, and
/// exits with status 0; the next build of every project is fully cached.
#[test]
fn optimize_compacts_and_the_next_build_is_cached() -> TestResult {
    let project = Project::new()?;
    for dir in ["a", "b", "gone", "late"] {
        project.kizz_md(dir, &[(
            "Make",
            "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
        )])?;
    }
    for dir in ["a", "b", "gone"] {
        project.build(dir)?;
    }
    fs::remove_dir_all(project.path("gone"))?;
    let run = project.run("a", &["cache", "clean"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    project.build("late")?;
    let cache = project.cache.path();
    write_marker(cache)?;
    let recorded = project.entries()?;

    let before = compacted_before(cache)?;
    let run = project.run("a", &["cache", "optimize"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    let lines: Vec<&str> = run.stdout.lines().collect();
    let [line] = lines[..] else {
        return Err(format!("not one line: {run:?}").into());
    };
    let (tables_before, tables_after) = optimized_counts(line)?;
    assert!(tables_before >= 1, "{line}");
    assert!(tables_after <= tables_before, "{line}");
    assert_compacted_without_markers(cache, before, "optimize")?;
    assert_eq!(project.entries()?, recorded);

    for dir in ["a", "b", "late"] {
        let run = project.run(dir, &["build", "ci"])?;
        assert_eq!(run.status, Some(0), "{dir}: {run:?}");
        assert_eq!(
            support::final_line(&run.stdout),
            "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
            "{dir}: {run:?}"
        );
    }
    Ok(())
}

/// `kizz cache optimize` started while another process holds the cache lock says
/// that it waits, naming that process, and changes nothing until the lock is
/// released; it then optimizes, compacts, and exits with status 0.
#[test]
fn optimize_waits_for_the_cache_lock() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.build("")?;
    let cache = project.cache.path();
    let before = compacted_before(cache)?;
    let recorded = project.entries()?;
    let lock = CacheLock::acquire(cache, &LockDetails::current(), |_| {})?;

    let mut optimize = project
        .command("", &["cache", "optimize"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = optimize.stderr.take().ok_or("no standard error")?;
    let mut lines = BufReader::new(stderr).lines();
    let first = lines.next().ok_or("the optimize ended without waiting")??;
    assert!(
        first.starts_with(&format!(
            "waiting for the kizz cache, which is in use by process {} ",
            std::process::id()
        )),
        "{first}"
    );
    assert!(optimize.try_wait()?.is_none(), "the optimize did not wait");
    {
        let store = Store::open(cache)?;
        assert_eq!(store.last_compacted()?, before, "the optimize did not wait");
        store.close()?;
    }
    assert_eq!(project.entries()?, recorded);

    lock.release()?;
    let output = optimize.wait_with_output()?;
    let rest: Vec<String> = lines.collect::<Result<_, _>>()?;
    assert_eq!(output.status.code(), Some(0), "{output:?} {rest:?}");
    let stdout = String::from_utf8(output.stdout)?;
    let _counts = optimized_counts(stdout.trim_end())?;
    assert_compacted_without_markers(cache, before, "optimize after the lock")?;
    assert_eq!(project.entries()?, recorded);
    Ok(())
}

/// `kizz cache optimize` merges an orphaned clone, with no notice, and deletes its
/// directory: the learned order that only the clone held is in the cache afterwards.
#[test]
fn optimize_merges_an_orphaned_clone_and_deletes_it() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("main", &[(
        "Make",
        "run(\"sh\", \"-c\", \"echo made > out.txt\", inline_shell_reason = \"cache test: a shell script stands in for a build tool\")",
    )])?;
    project.kizz_md("other", &[("Other", "run(\"true\")")])?;
    project.build("main")?;
    let cache = project.cache.path();
    let task = TaskId {
        file: project.path("other/kizz.md"),
        index: 0,
    };
    leave_orphan(cache, &task)?;
    assert_eq!(clone_names(cache)?.len(), 1);
    assert!(!has_order(cache, &task)?);

    let run = project.run("main", &["cache", "optimize"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stderr, "", "{run:?}");
    let _counts = optimized_counts(run.stdout.trim_end())?;
    assert_eq!(clone_names(cache)?, Vec::<String>::new());
    assert!(has_order(cache, &task)?);
    Ok(())
}

/// While a build is blocked in a command, holding its clone, `kizz cache optimize`
/// completes without waiting for it and keeps the markers, since a clone exists;
/// the build then finishes, merges, and exits with status 0, and the next build is
/// fully cached.
#[test]
fn optimize_does_not_wait_for_a_running_build() -> TestResult {
    let project = Project::new()?;
    project.kizz_md("", &[("Hold", HOLD)])?;
    // A first build records the step; without `go` the step runs again.
    project.write("go", "")?;
    project.build("")?;
    fs::remove_file(project.path("go"))?;
    fs::remove_file(project.path("started"))?;
    let cache = project.cache.path();
    write_marker(cache)?;
    let (mut build, build_lines) = project.start_build("")?;

    let run = project.run("", &["cache", "optimize"])?;
    assert!(
        build.try_wait()?.is_none(),
        "the build ended before the optimize: {run:?}"
    );
    assert!(!project.path("go").exists());
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stderr.contains("waiting for"), "{run:?}");
    let _counts = optimized_counts(run.stdout.trim_end())?;
    assert_eq!(clone_names(cache)?.len(), 1);
    assert_eq!(take_markers(cache)?, 1, "the optimize removed the marker");

    project.write("go", "")?;
    let build_rest: Vec<String> = build_lines.collect::<Result<_, _>>()?;
    let build = build.wait_with_output()?;
    assert_eq!(build.status.code(), Some(0), "{build:?} {build_rest:?}");
    assert_eq!(clone_names(cache)?, Vec::<String>::new());
    let run = project.run("", &["build", "ci"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        support::final_line(&run.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{run:?}"
    );
    Ok(())
}

/// A cache without a database, and one whose database holds no entry, have
/// nothing to optimize: `kizz cache optimize` says so and exits with status 0.
#[test]
fn optimize_of_an_empty_cache_has_nothing_to_do() -> TestResult {
    let project = Project::new()?;
    project.write("note.txt", "nothing\n")?;
    let cache = project.cache.path();
    let nothing = format!(
        "the cache at `{}` is empty; nothing to optimize\n",
        cache.display()
    );
    let run = project.run("", &["cache", "optimize"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, nothing, "{run:?}");
    assert!(!cache.join(DATABASE_DIR).exists());

    Store::open(cache)?.close()?;
    let run = project.run("", &["cache", "optimize"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.stdout, nothing, "{run:?}");
    Ok(())
}
