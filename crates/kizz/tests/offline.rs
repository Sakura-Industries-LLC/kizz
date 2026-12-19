// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of `--offline` on `kizz build` and `kizz run`: the built
//! `kizz` uses what the fetch store holds and asks no upstream, falls back to an
//! existing destination read-only when the store holds nothing, and never blocks
//! the network access of a command.
//!
//! Upstream is a loopback HTTP server that the test runs and that logs every
//! request it receives, or a local git repository that the test moves away while
//! kizz runs offline. Every run of `kizz` and of `git` gets an explicit
//! environment, and `kizz` a cache in a temporary directory. No test reaches the
//! network.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, lock and start the server's thread"
)]

mod support;

use std::{
    collections::BTreeMap,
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

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The longest request head that the server reads.
const LONGEST_HEAD: usize = 64 * 1024;

/// What the loopback server serves, and the requests it received.
#[derive(Debug, Default)]
struct Served {
    /// The body served at each path; any other path gets an empty body.
    bodies: BTreeMap<String, String>,
    /// The path of each request, with its `If-None-Match` header, in order.
    requests: Vec<(String, Option<String>)>,
}

/// A loopback HTTP server that serves a body at each of its paths, with the path
/// in quotes as its `ETag`, and 304 to a request whose `If-None-Match` names it.
/// It logs every request, and runs until the test executable ends.
struct Server {
    /// The port on `127.0.0.1`.
    port: u16,
    /// What it serves, and its log.
    served: Arc<Mutex<Served>>,
}

impl Server {
    /// A server that serves each body of `bodies` at its path.
    fn start(bodies: &[(&str, &str)]) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let served = Arc::new(Mutex::new(Served {
            bodies: bodies
                .iter()
                .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
                .collect(),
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
    let etag = format!("\"{path}\"");
    let reply = {
        let mut served = state.lock().unwrap_or_else(PoisonError::into_inner);
        served.requests.push((path.clone(), matching.clone()));
        if matching.as_deref() == Some(etag.as_str()) {
            format!(
                "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nContent-Length: 0\r\nConnection: \
                 close\r\n\r\n"
            )
        } else {
            let body = served.bodies.get(&path).cloned().unwrap_or_default();
            format!(
                "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{body}",
                body.len()
            )
        }
    };
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

/// A project, a cache, a home and an upstream git repository, each in a temporary
/// directory.
struct Fixture {
    /// The temporary directory that holds them all.
    _temp: TempDir,
    /// The project directory, with every symbolic link resolved.
    project: PathBuf,
    /// The cache directory.
    cache: PathBuf,
    /// The home directory of `kizz` and `git`.
    home: PathBuf,
    /// The upstream repository's working tree, on branch `main`.
    upstream: PathBuf,
    /// Where the upstream repository is moved while kizz runs offline.
    moved: PathBuf,
}

impl Fixture {
    /// An empty project and cache, and an upstream repository with no commit
    /// whose `upload-pack` honours partial fetches.
    fn new() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let fixture = Self {
            project: root.join("project"),
            cache: root.join("cache"),
            home: root.join("home"),
            upstream: root.join("upstream"),
            moved: root.join("moved"),
            _temp: temp,
        };
        for dir in [
            &fixture.project,
            &fixture.cache,
            &fixture.home,
            &fixture.upstream,
        ] {
            fs::create_dir_all(dir)?;
        }
        fixture.git(&["init", "--quiet", "--initial-branch=main"])?;
        fixture.git(&["config", "uploadpack.allowFilter", "true"])?;
        Ok(fixture)
    }

    /// The explicit environment of every child process: the test's `PATH`, a home
    /// of its own and no system git configuration.
    fn environment(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", self.home.display().to_string()),
            ("XDG_CONFIG_HOME", self.home.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ]
    }

    /// Run `git` with `arguments` in the upstream repository.
    fn git(
        &self,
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
            .current_dir(&self.upstream)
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

    /// Write each `(path, content)` of `files` upstream, and commit them.
    fn commit(
        &self,
        files: &[(&str, &str)],
    ) -> TestResult {
        for (path, content) in files {
            let file = self.upstream.join(path);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, content)?;
        }
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "-m", "files"])
    }

    /// The `git+file` URL of the tree `docs/` upstream.
    fn tree_url(&self) -> String {
        format!("git+file://{}//docs/?ref=main", self.upstream.display())
    }

    /// Move the upstream repository away, so that any use of it fails.
    fn hide_upstream(&self) -> TestResult {
        fs::rename(&self.upstream, &self.moved)?;
        Ok(())
    }

    /// Bring the upstream repository back.
    fn restore_upstream(&self) -> TestResult {
        fs::rename(&self.moved, &self.upstream)?;
        Ok(())
    }

    /// Write the project's `kizz.md`.
    fn kizz_md(
        &self,
        content: &str,
    ) -> TestResult {
        fs::write(self.project.join("kizz.md"), content)?;
        Ok(())
    }

    /// Write `content` to the project file `relative`, creating its directories.
    fn write(
        &self,
        relative: &str,
        content: &str,
    ) -> TestResult {
        let file = self.project.join(relative);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, content)?;
        Ok(())
    }

    /// The content of the project file `relative`.
    fn read(
        &self,
        relative: &str,
    ) -> TestResult<String> {
        Ok(fs::read_to_string(self.project.join(relative))?)
    }

    /// Empty the cache.
    fn empty_cache(&self) -> TestResult {
        fs::remove_dir_all(&self.cache)?;
        fs::create_dir_all(&self.cache)?;
        Ok(())
    }

    /// Whether the fetch store holds any content file.
    fn stores_content(&self) -> TestResult<bool> {
        let content = self.cache.join("fetch/content");
        if !content.exists() {
            return Ok(false);
        }
        let mut pending = vec![content];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Run `kizz` with `arguments` in the project, and return its exit code and
    /// both output streams together.
    fn kizz(
        &self,
        arguments: &[&str],
    ) -> TestResult<(Option<i32>, String)> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(arguments)
            .env_clear()
            .envs(self.environment())
            .env("KIZZ_CACHE_DIR", &self.cache)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .output()?;
        Ok((
            output.status.code(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        ))
    }

    /// Run `kizz` with `arguments`, a build that reaches its end, in the project;
    /// assert that its final line is the last line of its standard output
    /// ([`support::final_line`]), and return its exit code and both output streams
    /// together, as [`Self::kizz`] does.
    fn build(
        &self,
        arguments: &[&str],
    ) -> TestResult<(Option<i32>, String)> {
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(arguments)
            .env_clear()
            .envs(self.environment())
            .env("KIZZ_CACHE_DIR", &self.cache)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let _final = support::final_line(&stdout);
        Ok((
            output.status.code(),
            format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
        ))
    }
}

/// The `kizz.md` of one task, `Use`, of target `ci` and name `use`, whose body
/// follows `env.inherit("PATH")`.
fn one_task(body: &str) -> String {
    format!("# Use\n\n```starlark use tags=[ci] runnable\nenv.inherit(\"PATH\")\n{body}\n```\n")
}

/// D11.2 and D5.5: after an online build, `kizz build --offline` and `kizz run
/// --offline` use the stored module and the stored file with `ttl=0`, make no
/// request at all, and succeed; without the flag, the next build checks again.
#[test]
fn offline_uses_the_store_and_sends_no_request() -> TestResult {
    let server = Server::start(&[
        ("/lib.star", "greeting = \"stored\"\n"),
        ("/data.txt", "data\n"),
    ])?;
    let fixture = Fixture::new()?;
    let module = server.url("/lib.star");
    let file = server.url("/data.txt");
    fixture.kizz_md(&one_task(&format!(
        "load(\"{module}#ttl=0\", \"greeting\")\nfetch(\"{file}\", \"in/\", ttl=0)\nrun(\"echo\", \
         greeting)\nrun(\"cat\", \"in/data.txt\")"
    )))?;

    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(
        output.contains("\n  step 1  echo stored  new  OK"),
        "{output}"
    );
    let online = server.requests().len();
    assert!(online > 0);

    fs::remove_file(fixture.project.join("in/data.txt"))?;
    let (status, output) = fixture.build(&["build", "--offline", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.read("in/data.txt")?, "data\n");
    assert_eq!(server.requests().len(), online, "{output}");
    assert!(!output.contains("cannot be verified"), "{output}");

    let (status, output) = fixture.kizz(&["run", "--offline", "use"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(output.contains("echo stored"), "{output}");
    assert_eq!(server.requests().len(), online, "{output}");

    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(server.requests().len() > online, "{output}");
    Ok(())
}

/// D11.3 for a single file, with an empty cache: an existing destination is used
/// as it is, with a warning that it cannot be verified, nothing is stored, and the
/// next online build downloads with no conditional request, since nothing was
/// recorded; a missing destination fails the task with status 1, under `kizz
/// build` and `kizz run`; a remote `load()` with no store entry fails the task
/// with a message that names the URL. No request reaches the server offline.
#[test]
fn offline_with_an_empty_store_falls_back_to_the_destination() -> TestResult {
    let server = Server::start(&[
        ("/lib.star", "greeting = \"stored\"\n"),
        ("/data.txt", "upstream\n"),
    ])?;
    let fixture = Fixture::new()?;
    let file = server.url("/data.txt");
    fixture.kizz_md(&one_task(&format!(
        "fetch(\"{file}\", \"in/\", ttl=0)\nrun(\"cat\", \"in/data.txt\")"
    )))?;
    fixture.write("in/data.txt", "local\n")?;

    let (status, output) = fixture.build(&["--verbose", "build", "--offline", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    let path = fixture.project.join("in/data.txt");
    assert!(
        output.contains(&format!(
            "the build is offline and the fetch store holds no copy of `{file}`, so {} is used \
             as it is and cannot be verified",
            path.display()
        )),
        "{output}"
    );
    assert!(
        output.contains(
            "\nwarning: 1 fetch warning; first: kizz.md:3; details: kizz why kizz.md:3\n  \
             kizz.md:5: the build is offline"
        ),
        "{output}"
    );
    assert_eq!(fixture.read("in/data.txt")?, "local\n");
    assert!(!fixture.stores_content()?);
    assert_eq!(server.requests(), []);

    fs::remove_file(&path)?;
    for command in [
        &["build", "--offline", "ci"][..],
        &["run", "--offline", "use"][..],
    ] {
        let (status, output) = if command.first() == Some(&"build") {
            fixture.build(command)?
        } else {
            fixture.kizz(command)?
        };
        assert_eq!(status, Some(1), "{command:?}: {output}");
        assert!(
            output.contains(&format!(
                "the build is offline, and `{file}` was never fetched on this machine, so {} \
                 cannot be written",
                path.display()
            )),
            "{command:?}: {output}"
        );
    }
    assert_eq!(server.requests(), []);

    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.read("in/data.txt")?, "upstream\n");
    assert!(
        server
            .requests()
            .iter()
            .all(|(_, matching)| matching.is_none()),
        "{:?}",
        server.requests()
    );

    let module = server.url("/lib.star");
    let before = server.requests().len();
    fixture.kizz_md(&one_task(&format!(
        "load(\"{module}\", \"greeting\")\nrun(\"echo\", greeting)"
    )))?;
    for command in [
        &["build", "--offline", "ci"][..],
        &["run", "--offline", "use"][..],
    ] {
        let (status, output) = if command.first() == Some(&"build") {
            fixture.build(command)?
        } else {
            fixture.kizz(command)?
        };
        assert_eq!(status, Some(1), "{command:?}: {output}");
        assert!(
            output.contains(&format!(
                "the module `{module}` was never fetched on this machine, and the build is \
                 offline, so it cannot be loaded"
            )),
            "{command:?}: {output}"
        );
    }
    assert_eq!(server.requests().len(), before);
    Ok(())
}

/// D11.3 and D11.4 for a mirror, with an empty cache and the upstream repository
/// moved away: an existing directory is used as it is, with one warning, and
/// nothing is written or stored; a missing directory fails the task with status 1.
/// The next online build applies the mirror table: an untracked file stops the
/// task, and once it is removed, a file with upstream's content is adopted and a
/// file whose content differs is overwritten.
#[test]
fn offline_uses_an_existing_mirror_and_the_next_build_applies_the_table() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.commit(&[("docs/a.md", "a\n"), ("docs/sub/b.md", "b upstream\n")])?;
    let url = fixture.tree_url();
    fixture.kizz_md(&one_task(&format!("fetch(\"{url}\", \"mirror/\")")))?;
    fixture.write("mirror/a.md", "a\n")?;
    fixture.write("mirror/sub/b.md", "b local\n")?;
    fixture.write("mirror/stray.md", "mine\n")?;

    fixture.hide_upstream()?;
    let (status, output) = fixture.build(&["--verbose", "build", "--offline", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(output.contains("cannot be verified"), "{output}");
    assert!(
        output.contains(
            "\nwarning: 1 fetch warning; first: kizz.md:3; details: kizz why kizz.md:3\n"
        ),
        "{output}"
    );
    assert!(output.contains("holds no copy of `git+file://"), "{output}");
    assert_eq!(fixture.read("mirror/sub/b.md")?, "b local\n");
    assert_eq!(fixture.read("mirror/stray.md")?, "mine\n");
    assert!(!fixture.stores_content()?);

    fixture.kizz_md(&one_task(&format!("fetch(\"{url}\", \"absent/\")")))?;
    let (status, output) = fixture.kizz(&["run", "--offline", "use"])?;
    assert_eq!(status, Some(1), "{output}");
    assert!(
        output.contains("was never fetched on this machine"),
        "{output}"
    );
    assert!(!fixture.project.join("absent").exists());
    fixture.restore_upstream()?;

    fixture.kizz_md(&one_task(&format!("fetch(\"{url}\", \"mirror/\")")))?;
    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(1), "{output}");
    assert!(
        output.contains("would delete files that no fetch wrote there: stray.md"),
        "{output}"
    );
    assert_eq!(fixture.read("mirror/sub/b.md")?, "b local\n");

    fs::remove_file(fixture.project.join("mirror/stray.md"))?;
    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    assert_eq!(fixture.read("mirror/a.md")?, "a\n");
    assert_eq!(fixture.read("mirror/sub/b.md")?, "b upstream\n");
    Ok(())
}

/// D11.3 with `vendor=True`: offline, with an empty cache and the upstream
/// repository moved away, a vendored tree is verified against its `.kizz.vendor`:
/// a tree that matches gives no warning, and after a local edit only the edited
/// file is warned about, and nothing is rewritten.
#[test]
fn offline_verifies_a_vendored_tree_against_its_file() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.commit(&[("docs/a.md", "a\n"), ("docs/sub/b.md", "b\n")])?;
    let url = fixture.tree_url();
    fixture.kizz_md(&format!(
        "# Vendor\n\n```starlark vendor-docs runnable\nfetch(\"{url}\", \"vendored/\", \
         vendor=True)\n```\n"
    ))?;
    let (status, output) = fixture.kizz(&["run", "vendor-docs"])?;
    assert_eq!(status, Some(0), "{output}");
    let listed = fixture.read("vendored/.kizz.vendor")?;

    fixture.empty_cache()?;
    fixture.hide_upstream()?;
    let (status, output) = fixture.kizz(&["run", "--offline", "vendor-docs"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains("does not match"), "{output}");
    assert!(!output.contains("cannot be verified"), "{output}");

    fixture.write("vendored/a.md", "edited\n")?;
    let (status, output) = fixture.kizz(&["run", "--offline", "vendor-docs"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(output.contains("does not match `.kizz.vendor`"), "{output}");
    assert!(output.contains("a.md does not match"), "{output}");
    assert!(!output.contains("b.md does not match"), "{output}");
    assert_eq!(fixture.read("vendored/a.md")?, "edited\n");
    assert_eq!(fixture.read("vendored/.kizz.vendor")?, listed);
    assert!(!fixture.stores_content()?);
    fixture.restore_upstream()
}

/// D11.1: `--offline` stops only kizz's own fetches. A command of the task still
/// connects to the loopback server and sends its request, while the stored
/// `fetch()` sends none; `kizz why` lists the command's connection as usual.
#[test]
fn offline_does_not_block_the_network_of_commands() -> TestResult {
    let server = Server::start(&[("/data.txt", "data\n"), ("/command", "answer\n")])?;
    let fixture = Fixture::new()?;
    let file = server.url("/data.txt");
    let port = server.port;
    fixture.kizz_md(&one_task(&format!(
        r#"fetch("{file}", "in/", ttl=0)
run("bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/{port}; printf 'GET /command HTTP/1.0\\r\\n\\r\\n' >&3; cat <&3", network = True, always = True, expect = [0], inline_shell_reason = "offline test: the shell script is the step under test or the simplest stand-in for one")"#
    )))?;
    let (status, output) = fixture.build(&["build", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    let online = server.requests();

    let (status, output) = fixture.build(&["build", "--offline", "ci"])?;
    assert_eq!(status, Some(0), "{output}");
    let offline = server.requests();
    let new: Vec<&str> = offline
        .iter()
        .skip(online.len())
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(new, ["/command"], "{output}");

    let (status, output) = fixture.kizz(&["why"])?;
    assert_eq!(status, Some(0), "{output}");
    assert!(
        output.contains(&format!("connections:\n      127.0.0.1:{port}\n")),
        "{output}"
    );
    Ok(())
}
