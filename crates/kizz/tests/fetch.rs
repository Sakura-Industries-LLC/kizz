// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `fetch()` for single files: the built `kizz` fetches a
//! file from a loopback HTTP server that the test runs, and a command reads it.
//!
//! Every run of `kizz` gets a cache in a temporary directory and an explicit
//! environment. No test reaches the network: the server listens on `127.0.0.1`.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, lock and start the server's thread"
)]

use std::{
    error::Error,
    fs,
    io::{self, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError},
    thread,
};

use tempfile::TempDir;

mod support;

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
    /// The path of each request, with its `If-None-Match` header, in order.
    requests: Vec<(String, Option<String>)>,
    /// Whether every answer is `503 Service Unavailable`, which is no answer.
    unavailable: bool,
}

/// A loopback HTTP server that serves one body at every path, with a
/// `Content-Disposition` that names another file: 304 to a request whose
/// `If-None-Match` names the current `ETag`, and a redirect to
/// `/files/served-name.bin` for every path under `/redirect/`. It runs until the
/// test executable ends.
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
            unavailable: false,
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

    /// Answer every request with `503 Service Unavailable` from now on.
    fn make_unavailable(&self) {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unavailable = true;
    }

    /// The path and the `If-None-Match` header of each request so far.
    fn requests(&self) -> Vec<(String, Option<String>)> {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
            .clone()
    }

    /// The URL of `path` on the server.
    fn url(
        &self,
        path: &str,
    ) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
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
    let path = text
        .split(' ')
        .nth(1)
        .map_or_else(String::new, str::to_owned);
    let matching = text
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("if-none-match"))
        .map(|(_, value)| value.trim().to_owned());
    let reply = {
        let mut served = state.lock().unwrap_or_else(PoisonError::into_inner);
        served.requests.push((path.clone(), matching.clone()));
        if served.unavailable {
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        } else if path.starts_with("/redirect/") {
            "HTTP/1.1 302 Found\r\nLocation: /files/served-name.bin\r\nContent-Length: \
             0\r\nConnection: close\r\n\r\n"
                .to_owned()
        } else if matching.as_deref() == Some(served.etag.as_str()) {
            format!(
                "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nContent-Length: 0\r\nConnection: \
                 close\r\n\r\n",
                served.etag
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Disposition: attachment; \
                 filename=\"server-name.bin\"\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{}",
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
    /// The home directory of `kizz`.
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
            format!("# Use\n\n```starlark Use tags=[ci]\nenv.inherit(\"PATH\")\n{body}\n```\n"),
        )?;
        Ok(())
    }

    /// Run `kizz build ci` in the project, with an explicit environment: the cache,
    /// the test's `PATH` and a home of its own.
    fn build(&self) -> TestResult<Run> {
        self.kizz(&["build", "ci"])
    }

    /// Run `kizz` with `args` in the project, with an explicit environment: the
    /// cache, the test's `PATH` and a home of its own.
    fn kizz(
        &self,
        args: &[&str],
    ) -> TestResult<Run> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()?;
        Ok(Run {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// The content of `relative` in the project.
    fn read(
        &self,
        relative: &str,
    ) -> TestResult<String> {
        Ok(fs::read_to_string(self.root.join(relative))?)
    }
}

/// The standard output of the build `run`, which reached its end, with its time
/// fields removed ([`support::untimed`]), after asserting that its final line is
/// its last line ([`support::final_line`]).
fn untimed(run: &Run) -> String {
    let _final = support::final_line(&run.stdout);
    support::untimed(&run.stdout)
}

/// A task that fetches a file over `http` from a loopback server and runs a command
/// that reads it builds; the second build makes one conditional request and runs
/// nothing; after the server's content changes, the next build writes the new
/// content and runs the command again.
#[test]
fn a_fetched_file_feeds_a_command_and_follows_upstream() -> TestResult {
    let server = Server::start("one\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/data/input.txt");
    project.kizz_md(&format!(
        "fetch(\"{url}\", \"build/\")\nrun(\"cat\", \"build/input.txt\")"
    ))?;

    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert!(
        untimed(&first).contains("\n  step 1  cat build/input.txt  new  OK\n"),
        "{first:?}"
    );
    assert_eq!(project.read("build/input.txt")?, "one\n");
    assert!(!first.stderr.contains("error"), "{first:?}");

    let second = project.build()?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        support::final_line(&second.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{second:?}"
    );
    let conditional: Vec<(String, Option<String>)> = server
        .requests()
        .into_iter()
        .filter(|(_, matching)| matching.is_some())
        .collect();
    assert_eq!(conditional, [(
        "/data/input.txt".to_owned(),
        Some("\"v1\"".to_owned())
    )]);

    server.change("two\n", "\"v2\"");
    let third = project.build()?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert!(
        untimed(&third).contains("\n  step 1  cat build/input.txt  changed (1 read)  OK\n"),
        "{third:?}"
    );
    assert_eq!(project.read("build/input.txt")?, "two\n");
    Ok(())
}

/// Under the `"warn"` failure policy, a check that upstream does not answer uses
/// the stored copy, and the build ends with one fetch warning line, before the
/// final line, with nothing on standard error; with `--verbose`, the whole warning,
/// which names the URL, follows it.
#[test]
fn a_stored_copy_used_under_warn_has_one_warning_line() -> TestResult {
    let server = Server::start("one\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/data/input.txt");
    project.kizz_md(&format!(
        "fetch(\"{url}\", \"build/\", ttl=0, on_failure=\"warn\")\nrun(\"cat\", \
         \"build/input.txt\")"
    ))?;
    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");

    server.make_unavailable();
    let kind = "warning: 1 fetch warning; first: kizz.md:3; details: kizz why kizz.md:3";
    let second = project.build()?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        format!(
            "ok: 1 task unchanged\n{kind}\nbuild succeeded: 1 task, 0 failed, 0 ran, 1 cached\n"
        ),
        "{second:?}"
    );
    assert_eq!(second.stderr, "", "{second:?}");
    assert_eq!(project.read("build/input.txt")?, "one\n");

    let verbose = project.kizz(&["--verbose", "build", "ci"])?;
    assert_eq!(verbose.status, Some(0), "{verbose:?}");
    let shown = untimed(&verbose);
    let whole = format!("  using the stored copy of `{url}` because the check failed: ");
    assert!(shown.contains(&format!("\n{kind}\n{whole}")), "{verbose:?}");
    assert_eq!(verbose.stderr, "", "{verbose:?}");
    Ok(())
}

/// A `to` that ends in `/` names the file by the last segment of the URL as
/// written, not by the redirect target or the name that the server sends.
#[test]
fn the_file_name_comes_from_the_url_as_written() -> TestResult {
    let server = Server::start("body\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/redirect/asked.txt");
    project.kizz_md(&format!("fetch(\"{url}\", \"got/\")"))?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(
        support::final_line(&run.stdout),
        "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        "{run:?}"
    );
    assert_eq!(project.read("got/asked.txt")?, "body\n");
    let names: Vec<String> = fs::read_dir(project.root.join("got"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names, ["asked.txt"]);
    assert!(
        server
            .requests()
            .iter()
            .any(|(path, _)| path == "/files/served-name.bin"),
        "{:?}",
        server.requests()
    );
    Ok(())
}

/// D14.2: the build prints a fetch that changed files as a step line of its task,
/// with the count, and prints nothing for an unchanged fetch, whose task is fully
/// cached; `--explain` prints the full decision of the unchanged fetch.
#[test]
fn the_build_output_says_when_a_fetch_changed_files() -> TestResult {
    let server = Server::start("one\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/data/input.txt");
    project.kizz_md(&format!("fetch(\"{url}\", \"build/\")"))?;
    let changed = format!("fetched file `{url}` in ");
    let count = "changed 1 file (1 written, 0 removed)";
    // Only the fetch changed files, so the task line shows `changed (N files)`, and
    // the fetch line keeps its own text.
    let fetched = format!(
        "Use  kizz.md:3  changed (1 file)  OK\n  fetch  file `{url}`  {count}  OK\nbuild \
         succeeded: 1 task, 0 failed, 1 ran, 0 cached\n"
    );

    let first = project.build()?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(untimed(&first), fetched, "{first:?}");

    let second = project.build()?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(
        untimed(&second),
        "ok: 1 task unchanged\nbuild succeeded: 1 task, 0 failed, 0 ran, 1 cached\n",
        "{second:?}"
    );

    let explained = project.kizz(&["build", "--explain", "ci"])?;
    assert_eq!(explained.status, Some(0), "{explained:?}");
    assert_eq!(
        support::final_line(&explained.stdout),
        "build succeeded: 1 task, 0 failed, 0 ran, 1 cached",
        "{explained:?}"
    );
    assert!(explained.stdout.contains(&changed), "{explained:?}");
    assert!(
        explained.stdout.contains("checked upstream: unchanged"),
        "{explained:?}"
    );
    assert!(!explained.stdout.contains(count), "{explained:?}");

    server.change("two\n", "\"v2\"");
    let third = project.build()?;
    assert_eq!(third.status, Some(0), "{third:?}");
    assert_eq!(untimed(&third), fetched, "{third:?}");
    Ok(())
}

/// Without `--explain`, no line of a build's standard output starts with `ran `,
/// `cached `, `fetched ` or `pass `, in a build with a command that ran, a cache
/// hit, a fetch that changed a file, and two passes.
#[test]
fn the_build_output_has_no_tagged_lines() -> TestResult {
    let server = Server::start("one\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/data/input.txt");
    let block = |heading: &str, body: &str| {
        format!(
            "# {heading}\n\n```starlark {heading} tags=[ci]\nenv.inherit(\"PATH\")\n{body}\n```\n\n"
        )
    };
    let fixed = block("Fixed", "run(\"true\")");
    fs::write(project.root.join("kizz.md"), &fixed)?;
    let cached = project.build()?;
    assert_eq!(cached.status, Some(0), "{cached:?}");
    assert_eq!(
        support::final_line(&cached.stdout),
        "build succeeded: 1 task, 0 failed, 1 ran, 0 cached",
        "{cached:?}"
    );
    fs::write(
        project.root.join("kizz.md"),
        format!(
            "{fixed}{}{}",
            block("Use", "run(\"cat\", \"made.txt\")"),
            block(
                "Make",
                &format!(
                    "fetch(\"{url}\", \"build/\")\nrun(\"sh\", \"-c\", \"cat build/input.txt > \
                     made.txt\")"
                )
            )
        ),
    )?;
    let run = project.build()?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let output = untimed(&run);
    for expected in [
        "ok: 1 task unchanged\n",
        format!("  fetch  file `{url}`  changed 1 file (1 written, 0 removed)  OK\n").as_str(),
        "Use  kizz.md:10  pass 2  changed (1 missing)  OK\n",
        "build succeeded: 3 tasks, 0 failed, 2 ran, 1 cached\n",
    ] {
        assert!(output.contains(expected), "{expected:?} in {run:?}");
    }
    for line in run.stdout.lines() {
        for tag in ["ran ", "cached ", "fetched ", "pass "] {
            assert!(!line.starts_with(tag), "{line:?} in {run:?}");
        }
    }
    Ok(())
}

/// The report of `kizz run --output` holds the task's fetches, in text and in
/// JSON, with the URL, the decision, the revisions and the counts of files.
#[test]
fn the_run_report_holds_the_fetches() -> TestResult {
    let server = Server::start("one\n", "\"v1\"")?;
    let project = Project::new()?;
    let url = server.url("/data/input.txt");
    fs::write(
        project.root.join("kizz.md"),
        format!(
            "# Use\n\n```starlark use runnable\nenv.inherit(\"PATH\")\nfetch(\"{url}\", \
             \"build/\")\n```\n"
        ),
    )?;

    let text = project.kizz(&["run", "--output=report.txt", "use"])?;
    assert_eq!(text.status, Some(0), "{text:?}");
    let report = project.read("report.txt")?;
    assert!(report.contains("fetches: 1\n"), "{report}");
    assert!(
        report.contains(&format!("fetch 1: file {url}\n")),
        "{report}"
    );
    assert!(report.contains("decision: changed\n"), "{report}");
    assert!(
        report.contains("files: written 1, removed 0, adopted 0\n"),
        "{report}"
    );

    let json = project.kizz(&["run", "--json", "--output=report.json", "use"])?;
    assert_eq!(json.status, Some(0), "{json:?}");
    let report: serde_json::Value = serde_json::from_str(&project.read("report.json")?)?;
    assert_eq!(
        report.get("fetches"),
        Some(&serde_json::json!([{
            "url": url,
            "kind": "file",
            "decision": "unchanged",
            "old_revision": "\"v1\"",
            "new_revision": "\"v1\"",
            "age": null,
            "error": null,
            "stale": false,
            "written": 0,
            "removed": 0,
            "adopted": 0,
        }])),
        "{report}"
    );
    Ok(())
}
