// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The standard input of a command, traced and untraced: bytes that the tracer
//! feeds through a pipe, and a file that it opens before the command starts and
//! gives the command as its descriptor 0, which a traced run lists as read with
//! its first-read state.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "test code: the tests assert and print"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

use kizz_trace::{
    AbsolutePath, AccessKind, Cancellation, CaptureMode, CapturedOutput, FileMetadata,
    NetworkAccess, RunRequest, RunResult, SocketAccess, Stdin, StdioEcho, Termination, TraceError,
    Tracer,
};
use kizz_trace_linux::LinuxTracer;

/// The search path of the shell commands in these tests.
const SEARCH_PATH: &str = "/usr/bin:/bin";

/// The result of a test.
type Outcome<T> = Result<T, Box<dyn Error>>;
/// A way to run a request: traced or untraced.
type Runner = fn(&RunRequest) -> Result<RunResult, TraceError>;

/// A request to run the shell `script` in `/`, with `args` as its positional
/// parameters, only `PATH` set, and `stdin`.
fn shell(
    script: &str,
    args: &[&Path],
    stdin: Stdin,
) -> Outcome<RunRequest> {
    let mut all = vec![
        OsString::from("sh"),
        OsString::from("-c"),
        OsString::from(script),
        OsString::from("sh"),
    ];
    all.extend(args.iter().map(OsString::from));
    Ok(RunRequest {
        program: AbsolutePath::new("/bin/sh")?,
        args: all,
        env: BTreeMap::from([(OsString::from("PATH"), OsString::from(SEARCH_PATH))]),
        cwd: AbsolutePath::new("/")?,
        stdin,
        capture: CaptureMode::Split,
        echo: false,
        tree: false,
        terminal: false,
        network: NetworkAccess::AllowAll,
        dns: None,
        refused_sockets: BTreeSet::new(),
        sockets: SocketAccess::AllowAll,
    })
}

/// Run `request` traced.
fn traced(request: &RunRequest) -> Result<RunResult, TraceError> {
    LinuxTracer::new().run(request, &StdioEcho, &Cancellation::new())
}

/// Run `request` untraced.
fn untraced(request: &RunRequest) -> Result<RunResult, TraceError> {
    LinuxTracer::new().run_untraced(request, &StdioEcho, &Cancellation::new())
}

/// The standard output of a split capture.
fn stdout(result: &RunResult) -> Outcome<&[u8]> {
    match &result.output {
        CapturedOutput::Split { stdout, .. } => Ok(stdout),
        CapturedOutput::Merged { .. } => Err("expected split output".into()),
    }
}

/// 1 MiB of bytes that are not UTF-8.
fn binary_content() -> Vec<u8> {
    (0..=255_u8).rev().cycle().take(1024 * 1024).collect()
}

/// A directory, its canonical path, and the file `input` in it with `content`.
fn input_file(content: &[u8]) -> Outcome<(tempfile::TempDir, AbsolutePath)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("input");
    fs::write(&path, content)?;
    Ok((dir, AbsolutePath::new(path)?))
}

/// `cat` with a `stdin` file of bytes that are not UTF-8 writes the same bytes;
/// the run lists the file as read, with its first-read state, and nothing else
/// differs from the same run with the bytes fed through a pipe.
#[test]
fn a_stdin_file_reaches_the_program_and_is_read() -> Outcome<()> {
    let content = binary_content();
    let (_dir, path) = input_file(&content)?;
    let from_file = traced(&shell("exec cat", &[], Stdin::File(path.clone()))?)?;
    assert!(from_file.is_complete(), "{:?}", from_file.incomplete);
    assert_eq!(stdout(&from_file)?, content.as_slice());
    assert_eq!(
        from_file.accesses.get(&path),
        Some(AccessKind::Read.into()),
        "{:?}",
        from_file.accesses
    );
    assert_eq!(
        from_file.first_reads.get(&path),
        FileMetadata::at(path.as_path()).as_ref()
    );

    let from_bytes = traced(&shell("exec cat", &[], Stdin::Bytes(content.clone()))?)?;
    assert_eq!(stdout(&from_bytes)?, content.as_slice());
    assert_eq!(from_bytes.accesses.get(&path), None);
    let mut accesses = from_file.accesses.clone();
    let mut expected = from_bytes.accesses.clone();
    expected.record(path.clone(), AccessKind::Read);
    accesses.merge(from_bytes.accesses.clone());
    assert_eq!(accesses, expected);
    assert_eq!(from_file.accesses.len(), from_bytes.accesses.len() + 1);
    assert_eq!(from_file.termination, from_bytes.termination);
    assert_eq!(
        from_file.first_reads.len(),
        from_bytes.first_reads.len() + 1
    );
    Ok(())
}

/// A command that never reads its standard input still has the file as read.
#[test]
fn a_command_that_never_reads_the_file_still_has_the_access() -> Outcome<()> {
    let (_dir, path) = input_file(b"never read\n")?;
    let result = traced(&shell("exit 0", &[], Stdin::File(path.clone()))?)?;
    assert_eq!(result.termination, Termination::Exited(0));
    assert_eq!(result.accesses.get(&path), Some(AccessKind::Read.into()));
    assert!(result.first_reads.get(&path).is_some());
    Ok(())
}

/// Each run of a request opens the file again, so a second run reads it from
/// offset 0 too.
#[test]
fn a_second_run_reads_the_file_from_the_start() -> Outcome<()> {
    let (_dir, path) = input_file(b"first line\nsecond line\n")?;
    let request = shell("head -n 1", &[], Stdin::File(path))?;
    for _ in 0..2 {
        let result = traced(&request)?;
        assert_eq!(stdout(&result)?, b"first line\n");
        let result = untraced(&request)?;
        assert_eq!(stdout(&result)?, b"first line\n");
    }
    Ok(())
}

/// The first-read state is the file before the run, so a file that the command
/// changes after reading it counts as changed after read: the run lists it as
/// read and written, with its state at the open as its first read.
#[test]
fn the_first_read_state_is_the_file_at_the_open() -> Outcome<()> {
    let (_dir, path) = input_file(b"before\n")?;
    let before = FileMetadata::at(path.as_path()).ok_or("no metadata")?;
    let request = shell(
        "cat >/dev/null; echo more >> \"$1\"",
        &[path.as_path()],
        Stdin::File(path.clone()),
    )?;
    let result = traced(&request)?;
    assert_eq!(result.termination, Termination::Exited(0));
    let kinds = result.accesses.get(&path).ok_or("no access")?;
    assert!(kinds.contains(AccessKind::Read), "{kinds:?}");
    assert!(kinds.contains(AccessKind::Write), "{kinds:?}");
    assert_eq!(result.first_reads.get(&path), Some(&before));
    assert_ne!(FileMetadata::at(path.as_path()), Some(before));
    Ok(())
}

/// The untraced runner gives the command the file the same way and records
/// nothing.
#[test]
fn the_untraced_runner_reads_a_stdin_file() -> Outcome<()> {
    let content = binary_content();
    let (_dir, path) = input_file(&content)?;
    let result = untraced(&shell("exec cat", &[], Stdin::File(path))?)?;
    assert_eq!(result.termination, Termination::Exited(0));
    assert_eq!(stdout(&result)?, content.as_slice());
    assert!(result.accesses.is_empty());
    assert!(result.first_reads.is_empty());
    Ok(())
}

/// The `stdin` paths that fail to open, each with a name: a missing file, a
/// directory, and, unless this process can read any file, an unreadable one.
fn failing_paths(dir: &Path) -> Outcome<Vec<(&'static str, AbsolutePath)>> {
    let mut paths = vec![
        ("missing", AbsolutePath::new(dir.join("missing"))?),
        ("directory", AbsolutePath::new(dir)?),
    ];
    let unreadable = dir.join("unreadable");
    fs::write(&unreadable, b"secret\n")?;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    if fs::File::open(&unreadable).is_err() {
        paths.push(("unreadable", AbsolutePath::new(unreadable)?));
    } else {
        eprintln!("skipping the unreadable file: this process reads files without permission");
    }
    Ok(paths)
}

/// A missing file, a directory and an unreadable file each fail the start, with
/// the path in the message, and no process runs, traced or untraced.
#[test]
fn a_stdin_file_that_cannot_be_opened_fails_the_start() -> Outcome<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let marker = root.join("ran");
    let runners: [(&str, Runner); 2] = [("traced", traced), ("untraced", untraced)];
    for (name, path) in failing_paths(&root)? {
        let request = shell(
            "touch \"$1\"",
            &[marker.as_path()],
            Stdin::File(path.clone()),
        )?;
        for (runner, run) in runners {
            let Err(error) = run(&request) else {
                return Err(format!("{runner} {name}: the command started").into());
            };
            assert!(
                matches!(error, TraceError::StartFailed { .. }),
                "{runner} {name}: {error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains(&format!("stdin file {path}: ")),
                "{runner} {name}: {message}"
            );
            assert!(!marker.exists(), "{runner} {name}: a process ran");
        }
    }
    Ok(())
}

/// A request that keeps the terminal ignores its `stdin`, so a file that does
/// not exist is no error there.
#[test]
fn a_request_that_keeps_the_terminal_ignores_a_stdin_file() -> Outcome<()> {
    let dir = tempfile::tempdir()?;
    let missing = AbsolutePath::new(dir.path().canonicalize()?.join("missing"))?;
    let mut request = shell("exit 0", &[], Stdin::File(missing.clone()))?;
    request.terminal = true;
    let result = untraced(&request)?;
    assert_eq!(result.termination, Termination::Exited(0));
    let result = traced(&request)?;
    assert_eq!(result.termination, Termination::Exited(0));
    assert_eq!(result.accesses.get(&missing), None);
    Ok(())
}
