// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the default-deny network policy of `kizz build`, which
//! run the built binary with the real Linux tracer on fixture projects: a UDP
//! datagram of a step without `network` stops the build, a command with
//! `untraced = True` is not checked, and a cache hit of a step runs nothing, so
//! nothing is checked or denied.
//!
//! Each test writes a project into one temporary directory and gives every run of
//! `kizz` a cache in another, with an environment that holds only
//! `KIZZ_CACHE_DIR` and `PATH`. Every address is on the loopback interface.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs, io,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    path::PathBuf,
    process::{Command, Stdio},
};

use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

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
    /// An empty project and an empty cache.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
        })
    }

    /// Write the `kizz.md` of the project with one task of target `ci` for each
    /// heading and body of `tasks`, in order; each body follows
    /// `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let mut content = String::new();
        for (heading, body) in tasks {
            writeln!(
                content,
                "# {heading}\n\n```starlark {heading} tags=[ci]\nenv.inherit(\"PATH\")\n{body}\n```\n"
            )?;
        }
        fs::write(self.root.join("kizz.md"), content)?;
        Ok(())
    }

    /// Run `kizz --color never --no-banner build ci` in the project.
    fn build(&self) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(["--color", "never", "--no-banner", "build", "ci"])
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// A loopback TCP listener that never blocks, and its port.
fn tcp_listener() -> TestResult<(TcpListener, u16)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Whether `listener` has a connection waiting, which it accepts.
fn accepted(listener: &TcpListener) -> TestResult<bool> {
    match listener.accept() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A step without `network` that sends a UDP datagram to a loopback receiver
/// stops the build: the receiver gets nothing, the next task never runs, the
/// failure names the denial and the rules, and the exit status is 1.
#[test]
fn a_udp_datagram_with_network_unset_stops_the_build() -> TestResult {
    let project = Project::new()?;
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    receiver.set_nonblocking(true)?;
    let port = receiver.local_addr()?.port();
    project.kizz_md(&[
        (
            "Send",
            &format!("run(\"bash\", \"-c\", \"echo datagram > /dev/udp/127.0.0.1/{port}\")"),
        ),
        ("Marker", "run(\"sh\", \"-c\", \"echo made > marker.txt\")"),
    ])?;

    let run = project.build()?;
    assert_eq!(run.status, Some(1), "{run:?}");
    assert!(
        run.stdout
            .contains(&format!("network call denied: connect to 127.0.0.1:{port}"))
            && run
                .stdout
                .contains("the step's network rules: network=False"),
        "{run:?}"
    );
    assert!(
        support::final_line(&run.stdout).starts_with("build failed: 2 tasks, 1 failed"),
        "{run:?}"
    );
    assert!(!project.root.join("marker.txt").exists(), "{run:?}");
    let mut buffer = [0_u8; 64];
    assert!(
        run.stderr.contains("stopped at a denied network call"),
        "{run:?}"
    );
    assert!(
        matches!(receiver.recv(&mut buffer), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "the receiver got a datagram: {run:?}"
    );
    Ok(())
}

/// A command with `untraced = True` and `network` unset is not checked: its
/// connection reaches the loopback listener and the build succeeds.
#[test]
fn an_untraced_command_with_network_unset_connects() -> TestResult {
    let project = Project::new()?;
    let (listener, port) = tcp_listener()?;
    project.kizz_md(&[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", untraced = True, \
             expect = [0])"
        ),
    )])?;

    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(!run.stdout.contains("denied"), "{run:?}");
    assert!(accepted(&listener)?, "no connection: {run:?}");
    Ok(())
}

/// D16: a step that connected with `network = True` is a cache hit once its
/// `network` is `False`, since `network` is in no step key; the hit runs
/// nothing, so nothing connects, and nothing is checked or denied. The task's
/// source stays the same, since it is part of the key: `network` is whether the
/// file `allow.txt` exists, which the test removes before the second build.
#[test]
fn a_cache_hit_of_a_step_is_not_checked_or_denied() -> TestResult {
    let project = Project::new()?;
    let (listener, port) = tcp_listener()?;
    let allow = project.root.join("allow.txt");
    fs::write(&allow, "")?;
    project.kizz_md(&[(
        "Connect",
        &format!(
            "run(\"bash\", \"-c\", \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = \
             fs.exists(\"allow.txt\"), expect = [0])"
        ),
    )])?;
    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(accepted(&listener)?, "no connection: {first:?}");

    fs::remove_file(&allow)?;
    let hit = project.build()?;
    assert_eq!(hit.status, Some(0), "{hit:?}");
    assert!(!hit.stdout.contains("denied"), "{hit:?}");
    assert_eq!(
        support::final_line(&hit.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{hit:?}"
    );
    assert!(!accepted(&listener)?, "the hit connected: {hit:?}");
    Ok(())
}
