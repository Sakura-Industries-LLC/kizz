// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of remote `load()`: the built `kizz` loads a module from a
//! loopback HTTP server that the test runs, and from a local git repository
//! through a `git+file` URL.
//!
//! Every run of `kizz` gets a cache in a temporary directory and an explicit
//! environment. No test reaches the network: the HTTP server listens on
//! `127.0.0.1`, and the repository is a directory that the test creates with `git`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, lock and start the server's thread"
)]

mod support;

use std::{
    error::Error,
    fs,
    io::{self, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError},
    thread,
};

use tempfile::TempDir;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The longest request head that the server reads.
const LONGEST_HEAD: usize = 64 * 1024;

/// What the loopback server serves, and the requests it received.
#[derive(Debug, Default)]
struct Served {
    /// The body of every answer.
    body: String,
    /// The `ETag` of the body, quotes included.
    etag: String,
    /// The `If-None-Match` header of each request, in order, `None` for a request
    /// without one.
    requests: Vec<Option<String>>,
}

/// A loopback HTTP server that serves one module at every path: 304 to a request
/// whose `If-None-Match` names the current `ETag`, and otherwise the body with its
/// `ETag`. It runs until the test executable ends.
struct Server {
    /// The port on `127.0.0.1`.
    port: u16,
    /// What it serves, and its log.
    served: Arc<Mutex<Served>>,
}

impl Server {
    /// A server that serves `body` with the `ETag` `etag`.
    fn start(
        body: &str,
        etag: &str,
    ) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let served = Arc::new(Mutex::new(Served {
            body: body.to_owned(),
            etag: etag.to_owned(),
            requests: Vec::new(),
        }));
        let state = Arc::clone(&served);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                // A connection that fails only fails its own request.
                let _answered: io::Result<()> = answer(&mut stream, &state);
            }
        });
        Ok(Self { port, served })
    }

    /// Serve `body` with the `ETag` `etag` from now on.
    fn change(
        &self,
        body: &str,
        etag: &str,
    ) {
        let mut served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
        body.clone_into(&mut served.body);
        etag.clone_into(&mut served.etag);
    }

    /// The `If-None-Match` header of each request so far.
    fn requests(&self) -> Vec<Option<String>> {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
            .clone()
    }

    /// The URL of the module.
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/lib.star", self.port)
    }
}

/// Read one request from `stream`, log it in `state`, and answer it.
fn answer(
    stream: &mut TcpStream,
    state: &Mutex<Served>,
) -> io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > LONGEST_HEAD || stream.read(&mut byte)? == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        head.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&head);
    let matching = text
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("if-none-match"))
        .map(|(_, value)| value.trim().to_owned());
    let reply = {
        let mut served = state.lock().unwrap_or_else(PoisonError::into_inner);
        served.requests.push(matching.clone());
        if matching.as_deref() == Some(served.etag.as_str()) {
            format!(
                "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nContent-Length: 0\r\nConnection: \
                 close\r\n\r\n",
                served.etag
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                served.etag,
                served.body.len(),
                served.body
            )
        }
    };
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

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

/// A project, a cache and a home directory, each in a temporary directory.
struct Project {
    /// The project directory.
    _dir: TempDir,
    /// The project directory, with every symbolic link resolved.
    root: PathBuf,
    /// The cache directory.
    cache: TempDir,
    /// The home directory of `kizz` and of `git`.
    home: TempDir,
}

impl Project {
    /// An empty project, an empty cache and an empty home.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
            home: tempfile::tempdir()?,
        })
    }

    /// Write the `kizz.md` of the project with one task, `Use`, of target `ci`,
    /// whose body follows `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        body: &str,
    ) -> TestResult {
        fs::write(
            self.root.join("kizz.md"),
            format!("# Use\n\n```starlark ci\nenv.inherit(\"PATH\")\n{body}\n```\n"),
        )?;
        Ok(())
    }

    /// The explicit environment of every child process: the cache, the test's
    /// `PATH`, where `git` is, a home of its own, and no system git configuration.
    fn environment(&self) -> Vec<(&'static str, String)> {
        vec![
            ("KIZZ_CACHE_DIR", self.cache.path().display().to_string()),
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", self.home.path().display().to_string()),
            ("XDG_CONFIG_HOME", self.home.path().display().to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ]
    }

    /// Run `kizz build ci` in the project, a build that reaches its end, and assert
    /// that its final line is the last line of its standard output
    /// ([`support::final_line`]).
    fn build(&self) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(["build", "ci"])
            .env_clear()
            .envs(self.environment())
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()?;
        let run = Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        let _final = support::final_line(&run.stdout);
        Ok(run)
    }

    /// Run `git` with `arguments` in `directory`, with the project's environment
    /// and a fixed author.
    fn git(
        &self,
        directory: &Path,
        arguments: &[&str],
    ) -> TestResult {
        let output = Command::new("git")
            .args(arguments)
            .env_clear()
            .envs(self.environment())
            .env("GIT_AUTHOR_NAME", "Kizz Test")
            .env("GIT_AUTHOR_EMAIL", "test@kizz.invalid")
            .env("GIT_COMMITTER_NAME", "Kizz Test")
            .env("GIT_COMMITTER_EMAIL", "test@kizz.invalid")
            .current_dir(directory)
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "git {arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into())
        }
    }
}

/// A task that loads a module over `http` from a loopback server builds; a second
/// build makes one conditional request, which the server answers with 304, and
/// runs nothing; after the module changes on the server, the next build prints the
/// notice that names the URL and both revisions, repeats it in the summary, and
/// runs the task's command again because its program changed.
#[test]
fn a_module_over_http_is_loaded_checked_and_noticed_when_it_changes() -> TestResult {
    let server = Server::start("greeting = \"one\"\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url();
    project.kizz_md(&format!(
        "load(\"{url}\", \"greeting\")\nrun(\"echo\", greeting)"
    ))?;

    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(
        first.stdout.contains("\n  step 1  echo one  new  OK"),
        "{first:?}"
    );
    // The check and the download of the content, neither conditional.
    assert_eq!(server.requests(), [None, None]);

    let second = project.build()?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        second
            .stdout
            .contains("\nbuild succeeded: 1 task, 0 failed, 0 ran, 1 cached  "),
        "{second:?}"
    );
    // One conditional request, which the server answers with 304.
    assert_eq!(server.requests(), [None, None, Some("\"v1\"".to_owned())]);
    assert!(!second.stderr.contains("changed since"), "{second:?}");

    server.change("greeting = \"two\"\n", "\"v2\"");
    let third = project.build()?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert!(
        third
            .stdout
            .contains("\n  step 1  echo two  program changed  OK"),
        "{third:?}"
    );
    let notice = format!(
        "the remote module `{url}` changed since the previous build, from revision \"v1\" to \
         revision \"v2\""
    );
    assert!(
        third.stderr.contains(&format!("warning: {notice}\n")),
        "{third:?}"
    );
    assert_eq!(third.stderr.matches(&notice).count(), 2, "{third:?}");
    Ok(())
}

/// A task that loads a module from a local repository through `git+file` builds,
/// and the module's relative load resolves in the same repository.
#[test]
fn a_module_in_a_local_repository_loads_its_sibling() -> TestResult {
    let project = Project::new()?;
    let upstream = tempfile::tempdir()?;
    let repository = upstream.path().canonicalize()?;
    project.git(&repository, &["init", "--quiet", "--initial-branch=main"])?;
    project.git(&repository, &["config", "uploadpack.allowFilter", "true"])?;
    fs::create_dir_all(repository.join("lib"))?;
    fs::write(
        repository.join("lib/common.star"),
        "load(\"helper.star\", \"value\")\ngreeting = value\n",
    )?;
    fs::write(repository.join("lib/helper.star"), "value = \"from-git\"\n")?;
    project.git(&repository, &["add", "--all"])?;
    project.git(&repository, &["commit", "--quiet", "-m", "modules"])?;
    project.kizz_md(&format!(
        "load(\"git+file://{}//lib/common.star?ref=main\", \"greeting\")\nrun(\"echo\", \
         greeting)",
        repository.display()
    ))?;

    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert!(
        run.stdout.contains("\n  step 1  echo from-git  new  OK"),
        "{run:?}"
    );
    Ok(())
}
