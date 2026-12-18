// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of interactive tasks under `kizz run` ("Interactive tasks"):
//! the terminal that a command marked interactive gets, the signals while it
//! runs, the terminal check, the refused options, and what `kizz why` shows.
//!
//! Each test writes a project into one temporary directory and keeps its cache in
//! another. Every run of `kizz` gets an explicit environment that holds only
//! `KIZZ_CACHE_DIR`, set to that cache, and `PATH`, which the tasks inherit, and
//! runs with `--color never --no-banner`.
//!
//! The tests that need a terminal open a pseudo-terminal with `posix_openpt` from
//! `libc` and start `kizz` in a new session whose controlling terminal it is
//! (`setsid` and `TIOCSCTTY`), so kizz's process group is the terminal's
//! foreground group, as in a shell. They read what `kizz` writes from the
//! controlling side and type there. Every wait has a deadline, [`TIMEOUT`], after
//! which the test fails with what it read so far, and `kizz` is killed.
//!
//! The commands print their markers through the shell, written so that the
//! command line, which the `run` line of `kizz run` shows, does not contain them:
//! `echo "rea""dy"` prints `ready`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "test code: a plain std thread reads the pseudo-terminal, and the tests assert, \
              lock and print"
)]

use std::{
    error::Error,
    ffi::{CStr, OsStr},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, process::CommandExt as _},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use kizz_store::LOCK_FILE_NAME;
use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// How long a test waits for output, or for `kizz` to exit.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How long a test sleeps between its looks at a process that has not exited.
const POLL: Duration = Duration::from_millis(10);

/// The one-line reason of every command of an interactive task.
const INTERACTIVE: &str = "the task is interactive, so the command is untraced and runs every time";

/// What `kizz why` says of a command marked interactive instead of its output.
const NO_OUTPUT: &str = "output: none stored, the command was interactive and had the terminal";

/// The failure of an interactive task when kizz's standard input is not a
/// terminal.
const NO_TERMINAL: &str = "the task `talk` is interactive and needs a terminal, but kizz's \
                           standard input is not a terminal";

/// The interrupt character that the pseudo-terminal turns into `SIGINT`, Ctrl-C.
const CTRL_C: &[u8] = b"\x03";

/// The interactive task of the live test, `talk`, whose block opens on line 3:
/// a command marked interactive asks for a name and answers, failing with 7
/// unless its standard input, output and error are terminals; the program checks
/// its exit code and that nothing was captured; an unmarked command appends a
/// line to `log.txt`, and another reads `data.txt`.
const TALK: &str = r#"# Talk

```starlark talk interactive
env.inherit("PATH")
r = run("sh", "-c", 'test -t 0 -a -t 1 -a -t 2 || exit 7; printf "%s? " name; read n; echo "hello, $n"', interactive=True, inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
if r.rc != 0:
    fail("the interactive command saw no terminal: " + str(r.rc))
if r.stdout != "" or r.stderr != "":
    fail("the interactive command's output was captured")
run("sh", "-c", "echo line >> log.txt", inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
run("cat", "data.txt")
```
"#;

/// A project and a cache, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
}

impl Project {
    /// A project whose `kizz.md` is `kizz_md`, and an empty cache.
    fn new(kizz_md: &str) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(root.join("kizz.md"), kizz_md)?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        })
    }

    /// A project with one task, `talk`, marked interactive, whose program is
    /// `body` after `env.inherit("PATH")`; its block opens on line 3.
    fn talk(body: &str) -> TestResult<Self> {
        Self::new(&format!(
            "# Talk\n\n```starlark talk interactive\nenv.inherit(\"PATH\")\n{body}\n```\n"
        ))
    }

    /// The command that runs `kizz --color never --no-banner` with `args` in the
    /// project, with the cache, `PATH`, and no other environment.
    fn command(
        &self,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
        command
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .current_dir(&self.root);
        command
    }

    /// Whether the file `name` is in the project.
    fn has(
        &self,
        name: &str,
    ) -> bool {
        self.root.join(name).exists()
    }

    /// Whether the lock file is in the cache.
    fn has_lock_file(&self) -> bool {
        self.cache.path().join(LOCK_FILE_NAME).exists()
    }

    /// Run `kizz` with `args` without a terminal: standard input from
    /// `/dev/null`, standard output and error on pipes; return its exit code and
    /// its standard output and error together.
    fn run_without_terminal(
        &self,
        args: &[&str],
    ) -> TestResult<(Option<i32>, String)> {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = read_all(child.stdout.take().ok_or("no standard output")?);
        let stderr = read_all(child.stderr.take().ok_or("no standard error")?);
        let status = wait(&mut child)?;
        let mut output = receive(&stdout)?;
        output.push_str(&receive(&stderr)?);
        Ok((status, output))
    }
}

/// Read `stream` to its end on a thread of its own, and send what it read.
fn read_all(mut stream: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        drop(stream.read_to_end(&mut bytes));
        drop(sender.send(bytes));
    });
    receiver
}

/// What a thread of [`read_all`] read, within [`TIMEOUT`].
fn receive(receiver: &Receiver<Vec<u8>>) -> TestResult<String> {
    let bytes = receiver
        .recv_timeout(TIMEOUT)
        .map_err(|error| format!("the output did not end: {error}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Wait for `child` to exit, within [`TIMEOUT`], and return its exit code; kill
/// it when it does not exit in time.
fn wait(child: &mut Child) -> TestResult<Option<i32>> {
    let deadline = Instant::now().checked_add(TIMEOUT).ok_or("no deadline")?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            drop(child.wait());
            return Err("kizz did not exit in time".into());
        }
        thread::sleep(POLL);
    }
}

/// Open a pseudo-terminal and return its controlling side and its terminal side.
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

/// What a session gives `kizz` as its standard input.
enum Input {
    /// The terminal.
    Terminal,
    /// The regular file at this path.
    File(PathBuf),
    /// Nothing: file descriptor 0 is closed before `exec`.
    Closed,
}

/// A run of `kizz` on a pseudo-terminal, in a session of its own whose
/// controlling terminal it is.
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
    /// Start `command` with standard output and error on a new pseudo-terminal,
    /// standard input as `input` says, in a new session whose controlling terminal
    /// the pseudo-terminal is.
    fn start(
        mut command: Command,
        input: Input,
    ) -> TestResult<Self> {
        let (controller, terminal) = open_pty()?;
        let close_input = matches!(input, Input::Closed);
        match input {
            Input::Terminal => command.stdin(terminal.try_clone()?),
            Input::File(path) => command.stdin(File::open(path)?),
            Input::Closed => command.stdin(Stdio::null()),
        };
        command.stdout(terminal.try_clone()?).stderr(terminal);
        // SAFETY: the closure runs in the child between fork and exec, after its
        // standard output became the terminal side, and calls only `setsid`,
        // `ioctl` and `close`, which are async-signal-safe, and reads `errno`.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::ioctl(1, libc::TIOCSCTTY, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if close_input && libc::close(0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        // Close this process's copies of the terminal side, so reading ends when
        // `kizz` and its commands exit.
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

    /// Wait until the output contains `marker`, within [`TIMEOUT`].
    fn wait_for(
        &mut self,
        marker: &str,
    ) -> TestResult {
        let deadline = Instant::now().checked_add(TIMEOUT).ok_or("no deadline")?;
        while !self.text().contains(marker) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.output.extend(chunk),
                Err(error) => {
                    return Err(format!("no {marker:?} ({error}): {}", self.text()).into());
                },
            }
        }
        Ok(())
    }

    /// Type `bytes` on the terminal.
    fn type_bytes(
        &mut self,
        bytes: &[u8],
    ) -> TestResult {
        self.controller.write_all(bytes)?;
        Ok(())
    }

    /// Send `signal` to `kizz` alone.
    fn signal(
        &self,
        signal: libc::c_int,
    ) -> TestResult {
        let pid = libc::pid_t::try_from(self.child.id())?;
        // SAFETY: `kill` takes a process ID and a signal number and nothing else.
        if unsafe { libc::kill(pid, signal) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Wait for `kizz` to exit and for the rest of its output, each within
    /// [`TIMEOUT`]; return its exit code and its whole output.
    fn finish(mut self) -> TestResult<(Option<i32>, String)> {
        let status = wait(&mut self.child).map_err(|error| format!("{error}: {}", self.text()))?;
        loop {
            match self.chunks.recv_timeout(TIMEOUT) {
                Ok(chunk) => self.output.extend(chunk),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("the output did not end: {}", self.text()).into());
                },
            }
        }
        Ok((status, self.text()))
    }
}

impl Drop for Session {
    /// A session that a failed test leaves is killed, so nothing waits for it.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }
}

/// The lines of `output` that are exactly `line`.
fn count_lines(
    output: &str,
    line: &str,
) -> usize {
    output.lines().filter(|each| *each == line).count()
}

/// The live test: the command marked interactive prints its prompt before the
/// test types, which shows that its output is not held, reads the typed line and
/// answers; it sees terminals on its standard input, output and error, and its
/// result has empty output. Every command runs again on a second run, each with
/// the interactive reason and none `cached`; the unmarked command's file has a
/// line from each run. `kizz why` of the task then shows each command as untraced
/// because the task is interactive, with how it ended, no observed file, and for
/// the interactive one that no output is stored.
#[test]
fn an_interactive_command_talks_on_the_terminal_and_runs_every_time() -> TestResult {
    let project = Project::new(TALK)?;
    fs::write(project.root.join("data.txt"), "data\n")?;
    for name in ["kizz", "again"] {
        let mut session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
        session.wait_for("name? ")?;
        assert!(
            !session.text().contains(&format!("hello, {name}")),
            "{}",
            session.text()
        );
        session.type_bytes(format!("{name}\n").as_bytes())?;
        session.wait_for(&format!("hello, {name}"))?;
        let (status, output) = session.finish()?;
        assert_eq!(status, Some(0), "{output}");
        assert!(
            output.contains("run succeeded: kizz.md:3 (Talk); 3 commands ran, 0 cached"),
            "{output}"
        );
        assert_eq!(output.matches(INTERACTIVE).count(), 3, "{output}");
        assert!(
            !output.lines().any(|line| line.starts_with("cached ")),
            "{output}"
        );
        assert!(output.contains("data\n"), "{output}");
    }
    assert_eq!(
        fs::read_to_string(project.root.join("log.txt"))?,
        "line\nline\n"
    );
    assert!(!project.has_lock_file());

    let (status, text) = project.run_without_terminal(&["why", "kizz.md:3"])?;
    assert_eq!(status, Some(0), "{text}");
    assert_eq!(text.matches(INTERACTIVE).count(), 3, "{text}");
    assert_eq!(text.matches("    exit: 0").count(), 3, "{text}");
    assert_eq!(text.matches(NO_OUTPUT).count(), 1, "{text}");
    let data: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("data.txt"))
        .collect();
    assert_eq!(data, ["  step 3: `cat data.txt`"], "{text}");
    assert!(
        text.contains("untracked /proc and /sys accesses: none"),
        "{text}"
    );
    Ok(())
}

/// Ctrl-C while a command marked interactive runs belongs to the command: one
/// that handles `SIGINT` prints its line once and goes on, the run goes on, the
/// next command runs, and kizz exits with 0.
#[test]
fn ctrl_c_goes_to_the_interactive_command_and_the_run_goes_on() -> TestResult {
    let project = Project::talk(
        r#"run("sh", "-c", 'trap "echo cau""ght" INT; echo "rea""dy"; while :; do read line && break; done; echo "go""t $line"', interactive=True, inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
run("touch", "after")"#,
    )?;
    let mut session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
    session.wait_for("ready\n")?;
    session.type_bytes(CTRL_C)?;
    session.wait_for("caught\n")?;
    session.type_bytes(b"more\n")?;
    session.wait_for("got more\n")?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(output.matches("caught\n").count(), 1, "{output}");
    assert!(!output.contains("the run was interrupted"), "{output}");
    assert!(project.has("after"), "{output}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// Ctrl-C that kills a command marked interactive, which does not handle
/// `SIGINT`, is a signal like any other: with `expect=[0]` the task fails with
/// status 1 and the message about the signal, and the run is not interrupted.
#[test]
fn ctrl_c_that_kills_the_interactive_command_fails_its_expect() -> TestResult {
    let project = Project::talk(
        r#"run("sh", "-c", 'echo "rea""dy"; read line', interactive=True, expect=[0], inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
run("touch", "after")"#,
    )?;
    let mut session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
    session.wait_for("ready\n")?;
    session.type_bytes(CTRL_C)?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(1), "{output}");
    assert!(output.contains("killed by signal 2"), "{output}");
    assert!(!output.contains("the run was interrupted"), "{output}");
    assert!(output.contains("run failed: kizz.md:3 (Talk)"), "{output}");
    assert!(!project.has("after"), "{output}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// `SIGTERM` sent to kizz alone while a command marked interactive runs reaches
/// the command once; kizz exits with 130 once it has ended, nothing of the task
/// starts after it, and the lock file is gone.
#[test]
fn sigterm_is_forwarded_once_and_ends_the_run() -> TestResult {
    let project = Project::talk(
        r#"run("sh", "-c", 'trap "echo te""rm; exit 3" TERM; echo "rea""dy"; while :; do sleep 0.1; done', interactive=True, inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
run("touch", "after")"#,
    )?;
    let mut session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
    session.wait_for("ready\n")?;
    session.signal(libc::SIGTERM)?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(130), "{output}");
    assert_eq!(count_lines(&output, "term"), 1, "{output}");
    assert!(output.contains("the run was interrupted"), "{output}");
    assert!(!project.has("after"), "{output}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// Ctrl-C in an interactive task while a command that is not marked interactive
/// runs interrupts the run as in any task, with status 130.
#[test]
fn ctrl_c_during_an_unmarked_command_interrupts_the_run() -> TestResult {
    let project = Project::talk(
        r#"run("sh", "-c", 'echo "rea""dy"; sleep 30', inline_shell_reason="interactive test: the shell script is the step under test or the simplest stand-in for one")
run("touch", "after", interactive=True)"#,
    )?;
    let mut session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
    session.wait_for("ready\n")?;
    session.type_bytes(CTRL_C)?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(130), "{output}");
    assert!(output.contains("the run was interrupted"), "{output}");
    assert!(!project.has("after"), "{output}");
    assert!(!project.has_lock_file());
    Ok(())
}

/// The program of the terminal-check tests: an unmarked command, then one marked
/// interactive, each creating a file.
const TWO_FILES: &str = r#"run("touch", "first")
run("touch", "second", interactive=True)"#;

/// Assert that `output` of a run of [`TWO_FILES`] failed the terminal check:
/// status 1, the message, no `run` line, neither file, and no lock file.
fn assert_no_terminal(
    project: &Project,
    status: Option<i32>,
    output: &str,
) {
    assert_eq!(status, Some(1), "{output}");
    assert!(output.contains(NO_TERMINAL), "{output}");
    assert!(
        !output.lines().any(|line| line.starts_with("run `")),
        "{output}"
    );
    assert!(!project.has("first"), "{output}");
    assert!(!project.has("second"), "{output}");
    assert!(!project.has_lock_file(), "{output}");
}

/// With no terminal at all, an interactive task fails before any command.
#[test]
fn without_a_terminal_the_interactive_task_fails_before_any_command() -> TestResult {
    let project = Project::talk(TWO_FILES)?;
    let (status, output) = project.run_without_terminal(&["run", "talk"])?;
    assert_no_terminal(&project, status, &output);
    Ok(())
}

/// With standard input from a regular file and standard output and error on a
/// terminal, an interactive task fails the same way.
#[test]
fn standard_input_from_a_file_fails_the_terminal_check() -> TestResult {
    let project = Project::talk(TWO_FILES)?;
    let input = project.root.join("input.txt");
    fs::write(&input, "typed\n")?;
    let session = Session::start(project.command(&["run", "talk"]), Input::File(input))?;
    let (status, output) = session.finish()?;
    assert_no_terminal(&project, status, &output);
    Ok(())
}

/// With standard input closed, an interactive task fails the same way, and kizz
/// does not panic.
#[test]
fn closed_standard_input_fails_the_terminal_check() -> TestResult {
    let project = Project::talk(TWO_FILES)?;
    let session = Session::start(project.command(&["run", "talk"]), Input::Closed)?;
    let (status, output) = session.finish()?;
    assert_no_terminal(&project, status, &output);
    assert!(!output.contains("panicked"), "{output}");
    Ok(())
}

/// `kizz run --quiet` and `kizz run --output=FILE` of an interactive task are usage
/// errors, with status 2 and a message that names the option and the task, found
/// before the terminal check; no command runs, `FILE` is not written, and the lock
/// file is gone. The global `kizz --quiet` runs the task.
#[test]
fn quiet_and_output_are_refused_for_an_interactive_task() -> TestResult {
    let project = Project::talk(r#"run("touch", "ran", interactive=True)"#)?;
    let (status, output) = project.run_without_terminal(&["run", "--quiet", "talk"])?;
    assert_eq!(status, Some(2), "{output}");
    assert!(
        output.contains("--quiet cannot run the interactive task `talk`"),
        "{output}"
    );
    assert!(!output.contains("needs a terminal"), "{output}");
    assert!(!project.has("ran"));
    assert!(!project.has_lock_file());

    let session = Session::start(
        project.command(&["run", "--quiet", "talk"]),
        Input::Terminal,
    )?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(2), "{output}");
    assert!(
        output.contains("--quiet cannot run the interactive task `talk`"),
        "{output}"
    );
    assert!(!project.has("ran"));
    assert!(!project.has_lock_file());

    let session = Session::start(
        project.command(&["run", "--output=report.txt", "talk"]),
        Input::Terminal,
    )?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(2), "{output}");
    assert!(
        output.contains("--output cannot run the interactive task `talk`"),
        "{output}"
    );
    assert!(!project.has("report.txt"));
    assert!(!project.has("ran"));
    assert!(!project.has_lock_file());

    let session = Session::start(project.command(&["run", "talk"]), Input::Terminal)?;
    let (status, output) = session.finish()?;
    assert_eq!(status, Some(0), "{output}");
    assert!(project.has("ran"));
    assert!(!project.has_lock_file());
    Ok(())
}

/// `run(..., interactive=True)` in a task that is not marked interactive fails the
/// task with status 1 and the message that names the call, under `kizz run` and
/// in a build, and its command never runs.
#[test]
fn the_mark_outside_an_interactive_task_fails_the_task() -> TestResult {
    let project = Project::new(
        "# Plain\n\n```starlark plain tags=[ci] runnable\nenv.inherit(\"PATH\")\nrun(\"touch\", \
         \"ran\", interactive=True)\n```\n",
    )?;
    let message = "run(): interactive=True is allowed only in a task marked \
                   `interactive=true`, and the task `plain` is not marked \
                   `interactive=true`";
    for args in [&["run", "plain"][..], &["build", "ci"][..]] {
        let (status, output) = project.run_without_terminal(args)?;
        assert_eq!(status, Some(1), "{args:?}: {output}");
        assert!(output.contains(message), "{args:?}: {output}");
        assert!(output.contains("kizz.md"), "{args:?}: {output}");
        assert!(!project.has("ran"), "{args:?}: {output}");
        assert!(!project.has_lock_file());
    }
    Ok(())
}
