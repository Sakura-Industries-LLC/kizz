// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Standard input, output capture and live echo.
//!
//! `stdin` content goes through a pipe that a thread of the tracer writes, so a
//! program that writes before it reads never blocks the tracer; a `stdin` file is
//! opened read-only before the command starts and becomes its standard input
//! directly, with no pipe and no thread, and nothing of it is read into memory; a
//! request without either connects `/dev/null`. Split capture gives standard
//! output and standard error a pipe each. Merged capture gives both one pipe, so
//! the kernel keeps the exact order of the writes. A thread reads each output pipe
//! until every process that holds it has exited, and echoes each chunk live when
//! the request asks.
//!
//! A request whose command keeps the terminal ([`RunRequest::terminal`]) connects
//! nothing: the command uses the standard streams of the tracer's process, no
//! thread feeds or reads them, and its captured output stays empty.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{fd::OwnedFd, unix::fs::OpenOptionsExt as _},
};

use kizz_trace::{
    AbsolutePath, Accesses, CaptureMode, CapturedOutput, EchoSink, FileMetadata, OutputStream,
    RunRequest, Stdin, TraceError,
};

use crate::{processes, spawn::ChildStdio, sys};

/// The size of each read from an output pipe.
const CHUNK_SIZE: usize = 64 * 1024;

/// The tracer's ends of the child's standard streams.
#[derive(Debug)]
pub(crate) struct TracerStdio {
    /// The write end of the `stdin` pipe, when the request has `stdin` bytes.
    pub stdin: Option<File>,
    /// The read end of each output pipe, with the stream it carries.
    pub outputs: Vec<(OutputStream, File)>,
}

/// The `stdin` file of a request, opened before the command starts.
#[derive(Debug)]
pub(crate) struct StdinFile {
    /// The path of the request.
    pub path: AbsolutePath,
    /// The open file, which becomes the command's standard input.
    pub file: OwnedFd,
    /// The file's metadata at the open, its first-read state.
    pub metadata: FileMetadata,
}

/// Open the [`Stdin::File`] of `request` read-only, without making it the
/// controlling terminal, and close it on `exec` (the child's copy on descriptor 0
/// stays open); `None` for another kind of `stdin` and for a request that keeps
/// the terminal, which ignores its `stdin`. The open does not wait, so a FIFO
/// without a writer fails as no regular file instead of blocking the tracer; a
/// regular file then loses `O_NONBLOCK` again before the command gets it.
///
/// # Errors
///
/// [`TraceError::StartFailed`], whose message names the path and the reason, when
/// the path cannot be opened or its metadata read, or names no regular file. No
/// process has run then.
pub(crate) fn open_stdin(request: &RunRequest) -> Result<Option<StdinFile>, TraceError> {
    let Stdin::File(path) = &request.stdin else {
        return Ok(None);
    };
    if request.terminal {
        return Ok(None);
    }
    let failed = |source: io::Error| {
        TraceError::StartFailed {
            program: request.program.clone(),
            source: io::Error::new(source.kind(), format!("stdin file {path}: {source}")),
            accesses: Accesses::new(),
            tree: request
                .tree
                .then(|| processes::failed_start(None, request, None)),
        }
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path.as_path())
        .map_err(failed)?;
    let metadata = file.metadata().map_err(failed)?;
    let metadata = FileMetadata::of(&metadata).ok_or_else(|| {
        failed(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    })?;
    let file = OwnedFd::from(file);
    sys::set_blocking(&file).map_err(failed)?;
    Ok(Some(StdinFile {
        path: path.clone(),
        file,
        metadata,
    }))
}

/// Create the pipes of `request`: the child's ends, or `None` for a command that
/// keeps the terminal and connects nothing, and the tracer's ends, which are then
/// empty. `file`, the descriptor of the request's opened `stdin` file
/// ([`open_stdin`]), becomes the child's standard input as it is.
///
/// # Errors
///
/// Returns the error of creating a pipe or opening `/dev/null`.
pub(crate) fn pipes(
    request: &RunRequest,
    file: Option<OwnedFd>,
) -> io::Result<(Option<ChildStdio>, TracerStdio)> {
    if request.terminal {
        return Ok((None, TracerStdio {
            stdin: None,
            outputs: Vec::new(),
        }));
    }
    let (child_stdin, stdin) = if let Some(file) = file {
        (sys::above_stdio(file)?, None)
    } else if request.stdin.bytes().is_some() {
        let (read, write) = sys::pipe()?;
        (read, Some(File::from(write)))
    } else {
        let null = File::open("/dev/null")?;
        (sys::above_stdio(OwnedFd::from(null))?, None)
    };
    let (child_stdout, child_stderr, outputs) = match request.capture {
        CaptureMode::Split => {
            let (stdout_read, stdout_write) = sys::pipe()?;
            let (stderr_read, stderr_write) = sys::pipe()?;
            (stdout_write, Some(stderr_write), vec![
                (OutputStream::Stdout, File::from(stdout_read)),
                (OutputStream::Stderr, File::from(stderr_read)),
            ])
        },
        CaptureMode::Merged => {
            let (read, write) = sys::pipe()?;
            (write, None, vec![(OutputStream::Merged, File::from(read))])
        },
    };
    Ok((
        Some(ChildStdio {
            stdin: child_stdin,
            stdout: child_stdout,
            stderr: child_stderr,
        }),
        TracerStdio { stdin, outputs },
    ))
}

/// Write all of `content` to the program's standard input, then close it.
///
/// A program that exits without reading all of its input closes the pipe, which is
/// not an error.
///
/// # Errors
///
/// Returns any other error of the write.
pub(crate) fn feed(
    mut stdin: File,
    content: &[u8],
) -> io::Result<()> {
    match stdin.write_all(content) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Read one output pipe until every writer has closed it, echoing each chunk to
/// `echo` when it is set.
///
/// A failed echo never fails the capture.
///
/// # Errors
///
/// Returns the error of a read.
pub(crate) fn collect(
    mut pipe: File,
    stream: OutputStream,
    echo: Option<&dyn EchoSink>,
) -> io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        let count = match pipe.read(&mut buffer) {
            Ok(0) => return Ok(captured),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = buffer.get(..count).unwrap_or_default();
        captured.extend_from_slice(chunk);
        if let Some(echo) = echo {
            drop(echo.echo(stream, chunk));
        }
    }
}

/// Assemble the captured output of each stream in the shape of `mode`.
pub(crate) fn assemble(
    mode: CaptureMode,
    streams: Vec<(OutputStream, Vec<u8>)>,
) -> CapturedOutput {
    let mut output = CapturedOutput::empty(mode);
    for (stream, bytes) in streams {
        let target = match (&mut output, stream) {
            (CapturedOutput::Split { stdout, .. }, OutputStream::Stdout) => Some(stdout),
            (CapturedOutput::Split { stderr, .. }, OutputStream::Stderr) => Some(stderr),
            (CapturedOutput::Merged { output }, OutputStream::Merged) => Some(output),
            (CapturedOutput::Split { .. }, OutputStream::Merged)
            | (CapturedOutput::Merged { .. }, OutputStream::Stdout | OutputStream::Stderr) => None,
        };
        if let Some(target) = target {
            target.extend_from_slice(&bytes);
        }
    }
    output
}

/// Unit tests for assembling captured output.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use super::*;

    #[test]
    fn split_streams_are_kept_apart() {
        let output = assemble(CaptureMode::Split, vec![
            (OutputStream::Stdout, b"out".to_vec()),
            (OutputStream::Stderr, b"err".to_vec()),
        ]);
        assert_eq!(output, CapturedOutput::Split {
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
        });
    }

    #[test]
    fn merged_stream_is_one_output() {
        let output = assemble(CaptureMode::Merged, vec![(
            OutputStream::Merged,
            b"both".to_vec(),
        )]);
        assert_eq!(output, CapturedOutput::Merged {
            output: b"both".to_vec(),
        });
    }
}
