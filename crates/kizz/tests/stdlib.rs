// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests of the repository's `stdlib/service/github.star`: the built
//! `kizz` loads it by its absolute path in a temporary project, and its
//! `github_meta` fetches a fixture of GitHub's Meta API from a loopback HTTP
//! server that the test runs, through `fetch()`.
//!
//! Every run of `kizz` gets a cache in a temporary directory and an explicit
//! environment. No test reaches the network: the server listens on `127.0.0.1`,
//! and every test passes the server's URL as `url`. Every run also gets
//! `KIZZ_TEST_RESOLV_CONF`, naming a `resolv.conf` in its home directory that
//! names only the loopback nameserver `127.0.0.1` at a port where nothing listens
//! ([`UNUSED_PORT`]), so no list of rules reads the machine's resolver
//! configuration.
//!
//! One test loads the repository's `build/common.star` the same way, to check
//! the lookup of a tool on `PATH` that kizz's own build uses.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert, lock and start the server's thread"
)]

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    io::{self, Read as _, Write as _},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError},
    thread,
};

use kizz_core::network::NetworkRule;
use tempfile::TempDir;

mod support;

/// The result of a test or a test helper.
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The global options of every run: no color and no banner.
const PLAIN: [&str; 3] = ["--color", "never", "--no-banner"];

/// The `PATH` every run of `kizz` gets, and its tasks inherit.
const PATH: &str = "/usr/bin:/bin";

/// The port of the test resolver configuration, where nothing listens.
const UNUSED_PORT: u16 = 1;

/// The longest request head that the server reads.
const LONGEST_HEAD: usize = 64 * 1024;

/// The fixture of the Meta API: IPv4, IPv6 and `/32` blocks under `git`, `web`
/// and `api`, with blocks that two keys share, and a key that is no list.
const META: &str = r#"{
  "verifiable_password_authentication": false,
  "git": ["192.30.252.0/22", "140.82.112.0/20", "2a0a:a440::/29", "20.201.28.151/32", "192.30.252.0/22"],
  "web": ["192.30.252.0/22", "20.201.28.151/32", "2a0a:a440::/29"],
  "api": ["192.30.252.0/22", "4.208.26.197/32", "2606:50c0::/32"]
}"#;

/// The marker before the JSON of the rules that a task prints.
const MARK: &str = "RULES ";

/// What the loopback server serves, and how many requests it received.
#[derive(Debug, Default)]
struct Served {
    /// The body of every answer.
    body: String,
    /// The `ETag` of the body, quotes included.
    etag: String,
    /// The number of requests so far.
    requests: usize,
    /// Whether every answer is `503 Service Unavailable`, which is no answer.
    unavailable: bool,
}

/// A loopback HTTP server that serves one body at every path, and 304 to a
/// request whose `If-None-Match` names the current `ETag`. It runs until the test
/// executable ends.
struct Server {
    /// The port on `127.0.0.1`.
    port: u16,
    /// What it serves, and its count of requests.
    served: Arc<Mutex<Served>>,
}

impl Server {
    /// A server that serves `body` with the `ETag` `etag`.
    fn start(
        body: &str,
        etag: &str,
    ) -> TestResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let served = Arc::new(Mutex::new(Served {
            body: body.to_owned(),
            etag: etag.to_owned(),
            requests: 0,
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

    /// The number of requests so far.
    fn requests(&self) -> usize {
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
    }

    /// The URL of the fixture on the server.
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/meta", self.port)
    }
}

/// Read one request from `stream`, count it in `state`, and answer it.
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
        served.requests = served.requests.saturating_add(1);
        if served.unavailable {
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        } else if matching.as_deref() == Some(served.etag.as_str()) {
            format!(
                "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nContent-Length: 0\r\nConnection: \
                 close\r\n\r\n",
                served.etag
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Type: application/json\r\nContent-Length: \
                 {}\r\nConnection: close\r\n\r\n{}",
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

impl Run {
    /// The rules that the task printed after [`MARK`], the same in every pass.
    fn rules(&self) -> TestResult<Vec<String>> {
        let mut printed: Vec<Vec<String>> = Vec::new();
        for line in self.stdout.lines() {
            if let Some((_, json)) = line.split_once(MARK) {
                printed.push(serde_json::from_str(json)?);
            }
        }
        let first = printed.first().cloned().ok_or("no rules printed")?;
        assert!(printed.iter().all(|rules| *rules == first), "{self:?}");
        Ok(first)
    }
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
    /// An empty project, an empty cache and a home that holds only the
    /// `resolv.conf` of `KIZZ_TEST_RESOLV_CONF`.
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let home = tempfile::tempdir()?;
        fs::write(home.path().join("resolv.conf"), "nameserver 127.0.0.1\n")?;
        Ok(Self {
            _dir: dir,
            root,
            cache: tempfile::tempdir()?,
            home,
        })
    }

    /// Write the `kizz.md` of the project with one task of target `ci` for each
    /// heading and body of `tasks`, in order; each body follows a `load` of the
    /// repository's `github.star` by its absolute path and
    /// `env.inherit("PATH")`.
    fn kizz_md(
        &self,
        tasks: &[(&str, &str)],
    ) -> TestResult {
        let module = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../stdlib/service/github.star")
            .canonicalize()?;
        let module = module.to_str().ok_or("the module's path is not UTF-8")?;
        let mut content = String::new();
        for (heading, body) in tasks {
            writeln!(
                content,
                "# {heading}\n\n```starlark {heading} tags=[ci]\nload(\"{module}\", \
                 \"github_meta\", \"github_network\", \"github_rules\")\n\nenv.inherit(\"PATH\")\n{body}\n```\n"
            )?;
        }
        fs::write(self.root.join("kizz.md"), content)?;
        Ok(())
    }

    /// Run `kizz build ci` in the project, with `extra` global options first.
    fn build(
        &self,
        extra: &[&str],
    ) -> TestResult<Run> {
        let mut args = extra.to_vec();
        args.extend(["build", "ci"]);
        self.kizz(&args)
    }

    /// Run `kizz` with `args` in the project, with an explicit environment: the
    /// cache, a fixed `PATH`, a home of its own and the test resolver
    /// configuration in that home.
    fn kizz(
        &self,
        args: &[&str],
    ) -> TestResult<Run> {
        let resolv_conf = format!(
            "{UNUSED_PORT}:{}",
            self.home.path().join("resolv.conf").display()
        );
        let output = Command::new(env!("CARGO_BIN_EXE_kizz"))
            .args(PLAIN)
            .args(args)
            .env_clear()
            .env("KIZZ_CACHE_DIR", self.cache.path())
            .env("PATH", PATH)
            .env("HOME", self.home.path())
            .env("KIZZ_TEST_RESOLV_CONF", resolv_conf)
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

/// The body of a task that fetches the fixture from `url` with the extra
/// arguments `options` of `github_meta`, and prints the rules of `git` on port
/// 22 and of `web` and `api` on the default port after [`MARK`].
fn printing(
    url: &str,
    options: &str,
) -> String {
    format!(
        "meta = github_meta(\"build/meta.json\", url = \"{url}\"{options})\nprint(\"{MARK}\" + \
         json.encode(github_rules(meta, [\"git\"], port = 22) + github_rules(meta, [\"web\", \
         \"api\"])))"
    )
}

/// The rules of the fixture that [`printing`] prints.
const EXPECTED: [&str; 9] = [
    "TCP:192.30.252.0/22:22",
    "TCP:140.82.112.0/20:22",
    "TCP:[2a0a:a440::/29]:22",
    "TCP:20.201.28.151/32:22",
    "TCP:192.30.252.0/22:443",
    "TCP:20.201.28.151/32:443",
    "TCP:[2a0a:a440::/29]:443",
    "TCP:4.208.26.197/32:443",
    "TCP:[2606:50c0::/32]:443",
];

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

/// A loopback port on which nothing listens.
fn closed_port() -> TestResult<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

/// Whether a build `run` failed only because the tracer could not inspect the
/// socket, as when a seccomp filter installed before kizz's own refuses
/// `pidfd_getfd`, and `KIZZ_TEST_SKIP_BLOCKED_SYSCALLS` is `1`, which then skips
/// the test with a notice.
fn skipped_uninspectable(run: &Run) -> TestResult<bool> {
    let skip =
        std::env::var_os("KIZZ_TEST_SKIP_BLOCKED_SYSCALLS").is_some_and(|value| value == "1");
    if skip && run.status != Some(0) && run.stdout.contains("socket not inspected") {
        writeln!(
            io::stderr(),
            "NOTICE: the tracer could not inspect the socket, as when a seccomp filter \
             installed before kizz's own refuses `pidfd_getfd`, so \
             KIZZ_TEST_SKIP_BLOCKED_SYSCALLS=1 skipped the test"
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// `github_rules` writes the fixture's IPv4, IPv6 and `/32` blocks as rules with
/// the given or the default port, IPv6 in brackets, in order and without
/// duplicates, and each rule parses as a `network` rule.
#[test]
fn the_rules_of_the_fixture_are_exact_and_parse() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    project.kizz_md(&[("Rules", &printing(&server.url(), ""))])?;
    let run = project.build(&["--verbose"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    assert_eq!(run.rules()?, EXPECTED, "{run:?}");
    for rule in EXPECTED {
        NetworkRule::parse(rule)?;
    }
    Ok(())
}

/// `github_network` gives the fixture's `git` blocks on ports 22 and 443 for SSH,
/// its `web` blocks on port 443 for HTTPS, both for both, and nothing for neither;
/// each rule parses as a `network` rule.
#[test]
fn github_network_gives_ssh_on_22_and_443_and_https_on_443() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let url = server.url();
    let ssh = [
        "TCP:192.30.252.0/22:22",
        "TCP:140.82.112.0/20:22",
        "TCP:[2a0a:a440::/29]:22",
        "TCP:20.201.28.151/32:22",
        "TCP:192.30.252.0/22:443",
        "TCP:140.82.112.0/20:443",
        "TCP:[2a0a:a440::/29]:443",
        "TCP:20.201.28.151/32:443",
    ];
    let https = [
        "TCP:192.30.252.0/22:443",
        "TCP:20.201.28.151/32:443",
        "TCP:[2a0a:a440::/29]:443",
    ];
    let both: Vec<&str> = ssh.iter().chain(https.iter()).copied().collect();
    for (arguments, expected) in [
        ("ssh = True", ssh.to_vec()),
        ("https = True", https.to_vec()),
        ("ssh = True, https = True", both),
        ("", Vec::new()),
    ] {
        let project = Project::new()?;
        project.kizz_md(&[(
            "Network",
            &format!(
                "meta = github_meta(\"build/meta.json\", url = \"{url}\")\nprint(\"{MARK}\" + \
                 json.encode(github_network(meta{}{arguments})))",
                if arguments.is_empty() { "" } else { ", " }
            ),
        )])?;
        let run = project.build(&["--verbose"])?;
        assert_eq!(run.status, Some(0), "{arguments}: {run:?}");
        assert_eq!(run.rules()?, expected, "{arguments}: {run:?}");
        for rule in &expected {
            NetworkRule::parse(rule)?;
        }
    }
    Ok(())
}

/// A step whose `network` is the helper's rules of a fixture whose `git` holds
/// `127.0.0.0/8` connects to a loopback listener; a step with the rules of a key
/// that does not hold loopback is denied, and the report names the rules.
#[test]
fn a_step_connects_through_the_helpers_block_rules() -> TestResult {
    let server = Server::start(
        r#"{"git": ["127.0.0.0/8"], "web": ["10.0.0.0/8"]}"#,
        "\"v1\"",
    )?;
    let (listener, port) = tcp_listener()?;
    let connect = |key: &str| -> TestResult<Run> {
        let project = Project::new()?;
        project.kizz_md(&[(
            "Connect",
            &format!(
                "meta = github_meta(\"build/meta.json\", url = \"{}\")\nrun(\"bash\", \"-c\", \
                 \"exec 3<>/dev/tcp/127.0.0.1/{port}\", network = github_rules(meta, \
                 [\"{key}\"], port = {port}), expect = [0], inline_shell_reason = \"stdlib test: the \
                 shell script is the step under test or the simplest stand-in for one\")",
                server.url()
            ),
        )])?;
        project.build(&[])
    };

    let inside = connect("git")?;
    if skipped_uninspectable(&inside)? {
        return Ok(());
    }
    assert_eq!(inside.status, Some(0), "{inside:?}");
    assert!(!inside.stdout.contains("denied"), "{inside:?}");
    assert!(accepted(&listener)?, "no connection: {inside:?}");

    let outside = connect("web")?;
    assert_eq!(outside.status, Some(1), "{outside:?}");
    assert!(
        outside.stdout.contains("network call denied: connect to ")
            && outside.stdout.contains(&format!(
                "the step's network rules: network=[\"TCP:10.0.0.0/8:{port}\"]"
            )),
        "{outside:?}"
    );
    assert!(
        !accepted(&listener)?,
        "the denied step connected: {outside:?}"
    );
    Ok(())
}

/// With the default `ttl`, a second build makes no request, and the rules are
/// the same.
#[test]
fn a_second_build_within_the_ttl_asks_nothing() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    project.kizz_md(&[("Rules", &printing(&server.url(), ""))])?;
    let first = project.build(&["--verbose"])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    // One check of new content: the conditional request, then the download.
    let asked = server.requests();
    assert_eq!(asked, 2, "{first:?}");

    let second = project.build(&["--verbose"])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert_eq!(second.rules()?, EXPECTED, "{second:?}");
    assert_eq!(server.requests(), asked, "{second:?}");
    Ok(())
}

/// Under `--offline`, after one online build, the stored copy gives the same
/// rules with no request, and the build succeeds.
#[test]
fn offline_uses_the_stored_copy() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    project.kizz_md(&[("Rules", &printing(&server.url(), ", ttl = 0"))])?;
    let first = project.build(&[])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    let asked = server.requests();

    server.make_unavailable();
    let offline = project.kizz(&["--verbose", "build", "--offline", "ci"])?;
    assert_eq!(offline.status, Some(0), "{offline:?}");
    assert_eq!(offline.rules()?, EXPECTED, "{offline:?}");
    assert_eq!(server.requests(), asked, "{offline:?}");
    Ok(())
}

/// Online, with a server that gives no answer, the default `on_failure`,
/// `"warn"`, uses the stored copy with the fetch warning; with an empty cache, no
/// destination and no server, the task fails.
#[test]
fn a_gone_server_warns_with_a_stored_copy_and_fails_without() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    project.kizz_md(&[("Rules", &printing(&server.url(), ", ttl = 0"))])?;
    let first = project.build(&[])?;
    assert_eq!(first.status, Some(0), "{first:?}");

    server.make_unavailable();
    let warned = project.build(&["--verbose"])?;
    assert_eq!(warned.status, Some(0), "{warned:?}");
    assert_eq!(warned.rules()?, EXPECTED, "{warned:?}");
    assert!(
        warned.stdout.contains("warning: 1 fetch warning;"),
        "{warned:?}"
    );

    let url = format!("http://127.0.0.1:{}/meta", closed_port()?);
    let empty = Project::new()?;
    empty.kizz_md(&[("Rules", &printing(&url, ""))])?;
    let failed = empty.build(&[])?;
    assert_eq!(failed.status, Some(1), "{failed:?}");
    assert!(
        support::final_line(&failed.stdout).starts_with("build failed"),
        "{failed:?}"
    );
    assert!(!empty.root.join("build/meta.json").exists(), "{failed:?}");
    Ok(())
}

/// A key that the meta data does not hold fails the task, and the message names
/// the key.
#[test]
fn a_missing_key_fails_and_names_the_key() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    project.kizz_md(&[(
        "Missing",
        &format!(
            "meta = github_meta(\"build/meta.json\", url = \"{}\")\ngithub_rules(meta, \
             [\"git\", \"hooks\"])",
            server.url()
        ),
    )])?;
    let run = project.build(&[])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let all = format!("{}{}", run.stdout, run.stderr);
    assert!(
        all.contains("github_cidrs: the GitHub meta data has no key \"hooks\""),
        "{run:?}"
    );

    project.kizz_md(&[(
        "NotAList",
        &format!(
            "meta = github_meta(\"build/meta.json\", url = \"{}\")\ngithub_rules(meta, \
             [\"verifiable_password_authentication\"])",
            server.url()
        ),
    )])?;
    let run = project.build(&[])?;
    assert_eq!(run.status, Some(1), "{run:?}");
    let all = format!("{}{}", run.stdout, run.stderr);
    assert!(
        all.contains(
            "github_cidrs: the key \"verifiable_password_authentication\" does not hold a list \
             of strings"
        ),
        "{run:?}"
    );
    Ok(())
}

/// D29: when the server serves other ranges, the fetched file changes, but the
/// cached `run` step whose `network` is the helper's rules stays cached: its
/// command, which appends a line to a file outside the project, does not run
/// again.
#[test]
fn changed_ranges_rerun_no_cached_command() -> TestResult {
    let server = Server::start(META, "\"v1\"")?;
    let project = Project::new()?;
    let outside = tempfile::tempdir()?;
    let runs = outside.path().canonicalize()?.join("runs.txt");
    let runs_text = runs.to_str().ok_or("the path is not UTF-8")?;
    project.kizz_md(&[(
        "Step",
        &format!(
            "meta = github_meta(\"build/meta.json\", url = \"{}\", ttl = 0)\nrun(\"sh\", \"-c\", \
             \"echo ran >> {runs_text}\", network = github_rules(meta, [\"git\"], port = 22), \
             expect = [0], inline_shell_reason = \"stdlib test: the shell script is the step under \
             test or the simplest stand-in for one\")",
            server.url()
        ),
    )])?;
    let first = project.build(&[])?;
    assert_eq!(first.status, Some(0), "{first:?}");
    assert_eq!(fs::read_to_string(&runs)?, "ran\n", "{first:?}");

    server.change(r#"{"git": ["198.51.100.0/24"]}"#, "\"v2\"");
    let second = project.build(&[])?;
    assert_eq!(second.status, Some(0), "{second:?}");
    assert!(
        fs::read_to_string(project.root.join("build/meta.json"))?.contains("198.51.100.0/24"),
        "{second:?}"
    );
    assert_eq!(fs::read_to_string(&runs)?, "ran\n", "{second:?}");
    Ok(())
}

/// Write an executable script `name` with `body` after a `#!/bin/sh` line to
/// `dir`.
fn script(
    dir: &std::path::Path,
    name: &str,
    body: &str,
) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The repository's `build/common.star`: `which()` walks the task's `PATH` and
/// gives the first directory's executable regular file of the tool's name, or
/// `None`, skipping, as `command -v` does, a file without an execute bit and a
/// directory of that name in earlier directories; `mise_tool()` uses that file
/// when its version is new enough, and otherwise, as when no executable of the
/// tool is on `PATH`, the pinned mise install, without the task failing. A fake
/// `mise` in the fixture's `bin` stands for mise.
#[test]
fn which_finds_the_tool_on_path_and_mise_tool_falls_back_to_mise() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let project = Project::new()?;
    let empty = project.root.join("empty");
    let plain = project.root.join("plain");
    let shadow = project.root.join("shadow");
    let tools = project.root.join("tools");
    let bin = project.root.join("bin");
    for dir in [&empty, &plain, &shadow, &tools, &bin] {
        fs::create_dir(dir)?;
    }
    fs::write(plain.join("fixture-tool"), "#!/bin/sh\necho plain 9.9.9\n")?;
    fs::set_permissions(
        plain.join("fixture-tool"),
        fs::Permissions::from_mode(0o644),
    )?;
    fs::create_dir(shadow.join("fixture-tool"))?;
    script(&tools, "fixture-tool", "echo fixture-tool 1.2.3")?;
    script(
        &bin,
        "mise",
        "if [ \"$1\" = config ]; then echo 1.2.3; else echo /mise/fixture-tool; fi",
    )?;
    let module = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/common.star")
        .canonicalize()?;
    let module = module.to_str().ok_or("the module's path is not UTF-8")?;
    let root = project.root.to_str().ok_or("the root is not UTF-8")?;
    let task = |heading: &str, path: &str| {
        format!(
            "# {heading}\n\n```starlark {heading} tags=[ci]\nload(\"{module}\", \"mise_tool\", \
             \"which\")\n\nenv.set(\"PATH\", \"{path}\")\nprint(\"{MARK}\" + \
             json.encode([which(\"fixture-tool\"), mise_tool(\"fixture-tool\")]))\n```\n"
        )
    };
    let found = format!("{root}/bin:{root}/empty:{root}/plain:{root}/shadow::{root}/tools:{PATH}");
    let absent = format!("{root}/bin:{root}/empty:{root}/plain:{root}/shadow:{PATH}");
    fs::write(
        project.root.join("kizz.md"),
        task("Found", &found) + "\n" + &task("Absent", &absent),
    )?;
    let run = project.build(&["--verbose"])?;
    assert_eq!(run.status, Some(0), "{run:?}");
    let printed: Vec<Vec<Option<String>>> = run
        .stdout
        .lines()
        .filter_map(|line| line.split_once(MARK))
        .map(|(_, json)| serde_json::from_str(json))
        .collect::<Result<_, _>>()?;
    let on_path = format!("{root}/tools/fixture-tool");
    assert!(
        printed.contains(&vec![Some(on_path.clone()), Some(on_path)]),
        "{run:?}"
    );
    assert!(
        printed.contains(&vec![None, Some("/mise/fixture-tool".to_owned())]),
        "{run:?}"
    );
    Ok(())
}
