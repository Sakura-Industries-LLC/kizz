// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end test of `kizz build` on a terminal ("Terminal handling"): the banner,
//! color and the live status line show only when standard output is a terminal.
//!
//! The test runs the built binary with standard output and standard error on the
//! terminal side of a pseudo-terminal that it opens with `posix_openpt` from `libc`,
//! and reads everything `kizz` writes from the other side. Every run gets an
//! explicit environment that holds only `KIZZ_CACHE_DIR`, set to a temporary
//! directory, `PATH`, which the task inherits, `TERM`, and the variables that a
//! case sets.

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
    io::{self, Read as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    },
    process::{Command, Stdio},
    thread,
};

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` every run of `kizz` gets, and its task inherits.
const PATH: &str = "/usr/bin:/bin";

/// A line of the banner that no other output contains.
const BANNER_MARKER: &str = "Copyright (c) 2026, Sakura Industries LLC";

/// The start of every terminal escape sequence of color.
const COLOR: &str = "\u{1b}[3";

/// `OK` in green, as a styled progress line shows it.
const STYLED_OK: &str = "\u{1b}[32mOK\u{1b}[0m";

/// The text of the live status line of the task's step.
const STATUS: &str = "running Sleep: sleep 0.3";

/// Open a pseudo-terminal 100 columns wide and return its controlling side and its
/// terminal side.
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
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCSWINSZ` reads one `winsize`, which lives for the call.
    if unsafe { libc::ioctl(controller.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) } != 0 {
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

/// Run `kizz` with `args` in a new project whose one task sleeps, with a new
/// cache, `TERM` set to `xterm-256color` and the variables `env`, with standard
/// output and standard error on a pseudo-terminal; return its exit code and all
/// that it wrote there.
fn on_terminal(
    args: &[&str],
    env: &[(&str, &str)],
) -> TestResult<(Option<i32>, String)> {
    let project = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    fs::write(
        project.path().join("kizz.md"),
        "# Sleep\n\n```starlark ci\nenv.inherit(\"PATH\")\nrun(\"sleep\", \"0.3\")\n```\n",
    )?;
    let (mut controller, terminal) = open_pty()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_kizz"));
    command
        .args(args)
        .env_clear()
        .env("KIZZ_CACHE_DIR", cache.path())
        .env("PATH", PATH)
        .env("TERM", "xterm-256color")
        .envs(env.iter().copied())
        .current_dir(project.path())
        .stdin(Stdio::null())
        .stdout(terminal.try_clone()?)
        .stderr(terminal);
    let mut child = command.spawn()?;
    // Close this process's copies of the terminal side, so reading ends when
    // `kizz` exits.
    drop(command);
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0; 4096];
        // Reading fails with `EIO` once no process has the terminal side open.
        while let Ok(read @ 1..) = controller.read(&mut buffer) {
            let Some(chunk) = buffer.get(..read) else {
                break;
            };
            output.extend_from_slice(chunk);
        }
        output
    });
    let status = child.wait()?;
    let output = reader
        .join()
        .map_err(|_| "the thread that read the terminal panicked")?;
    Ok((status.code(), String::from_utf8_lossy(&output).into_owned()))
}

/// On a terminal, with `--color auto`, a build prints the banner, a styled `OK`
/// and the live status line of its command; `--no-banner` leaves the banner out;
/// `NO_COLOR` turns color off, and the status line, which needs a terminal and
/// not color, still shows.
#[test]
fn a_terminal_gets_the_banner_color_and_the_status_line() -> TestResult {
    let (status, output) = on_terminal(&["build", "ci"], &[])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(output.contains(BANNER_MARKER), "{output}");
    assert!(output.contains(STYLED_OK), "{output}");
    assert!(output.contains(STATUS), "{output}");
    assert!(output.contains("\r\u{1b}[2K"), "{output}");

    let (status, output) = on_terminal(&["--no-banner", "build", "ci"], &[])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains(BANNER_MARKER), "{output}");
    assert!(output.contains(STATUS), "{output}");

    let (status, output) = on_terminal(&["--no-banner", "build", "ci"], &[("NO_COLOR", "1")])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains(COLOR), "{output}");
    assert!(!output.contains("\u{1b}[1m"), "{output}");
    assert!(!output.contains("\u{1b}[2m"), "{output}");
    assert!(output.contains(STATUS), "{output}");
    Ok(())
}
