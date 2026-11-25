// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `git` helper: where it is, the environment and the command line it runs
//! with, and how it runs.
//!
//! The helper is an ordinary child process, never traced. It runs in a new session
//! with no controlling terminal, whose process group it leads, with standard input
//! from `/dev/null` and `GIT_TERMINAL_PROMPT=0`, so that neither git nor ssh can wait
//! for an answer on the terminal. kizz sets neither `GIT_SSH_COMMAND` nor `GIT_SSH`:
//! the caller's own, and its git configuration, `core.sshCommand` included, reach
//! the helper untouched. Its standard output and standard error are read on the
//! calling thread: both pipes are made non-blocking and awaited with `poll` in short
//! slices, so that the request's cancellation is seen between slices and no thread
//! is started to read them. A cancelled run kills the helper's whole process group,
//! the group of its session, and reaps the helper.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt, io,
    os::{
        fd::{AsRawFd as _, RawFd},
        unix::{fs::PermissionsExt as _, process::CommandExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::Duration,
};

use kizz_fetch::{FetchError, FetchProblem, Request, Source};

use crate::http::{BUFFER_SIZE, INACTIVITY_TIMEOUT};

/// `PATH`: where the fetcher looks for the `git` binary, in the caller
/// environment.
pub const PATH: &str = "PATH";

/// `GIT_TERMINAL_PROMPT`, which the helper always gets as `0`, so that git never
/// asks for credentials on the terminal.
const GIT_TERMINAL_PROMPT: &str = "GIT_TERMINAL_PROMPT";

/// `GIT_LITERAL_PATHSPECS`, which the helper always gets as `1`, so that a path
/// in a repository is never read as a pattern.
const GIT_LITERAL_PATHSPECS: &str = "GIT_LITERAL_PATHSPECS";

/// `LC_ALL`, which the helper always gets as `C`, so that git's messages are
/// the untranslated ones that the fetcher recognizes.
const LC_ALL: &str = "LC_ALL";

/// The variables of the caller environment that the helper never gets: those
/// that point git at another repository, object store, index or configuration,
/// and the pathspec modes that conflict with literal pathspecs.
const DROPPED: [&str; 20] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_QUARANTINE_PATH",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// The prefixes of the numbered configuration variables, `GIT_CONFIG_KEY_<n>`
/// and `GIT_CONFIG_VALUE_<n>`, which the helper never gets either.
const DROPPED_PREFIXES: [&str; 2] = ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"];

/// The settings of every run, given with `-c`: no automatic garbage collection or
/// maintenance (which would leave a process behind), no reflog, protocol version
/// 2 (which fetches an object by its ID), and the inactivity bound of the HTTP
/// transport.
const SETTINGS: [&str; 4] = [
    "gc.auto=0",
    "maintenance.auto=false",
    "core.logAllRefUpdates=false",
    "protocol.version=2",
];

/// How long the run loop waits for output before it looks at the cancellation
/// again.
const SLICE: Duration = Duration::from_millis(20);

/// The most bytes of the helper's standard error that are kept: the end of it.
const KEPT_ERRORS: usize = 16 * 1024;

/// The longest summary of the helper's standard error in an error message, in
/// characters.
const LONGEST_SUMMARY: usize = 600;

/// The `git` binary and the environment it runs with.
#[derive(Clone)]
pub struct Helper {
    /// The `git` binary on the caller's `PATH`, or `None` when there is none.
    program: Option<PathBuf>,
    /// The helper's environment: the caller environment, without [`DROPPED`],
    /// with the prompt settings.
    environment: BTreeMap<String, String>,
}

impl Helper {
    /// The helper of the caller environment `given`.
    pub fn new(given: &BTreeMap<String, String>) -> Self {
        Self {
            program: find_program(given.get(PATH).map(String::as_str)),
            environment: environment(given),
        }
    }

    /// Run the helper with `arguments`, handing each part of its standard output
    /// to `output` as it comes, and return how it ended with the end of its
    /// standard error.
    ///
    /// # Errors
    ///
    /// [`FetchProblem::Cancelled`] when the request is cancelled while it runs,
    /// after its process group is killed; a local error when `git` is not on the
    /// caller's `PATH` or cannot be started or read; and the error of `output`.
    pub fn run(
        &self,
        source: &Source,
        request: &Request,
        arguments: &[OsString],
        output: &mut dyn FnMut(&[u8]) -> Result<(), FetchError>,
    ) -> Result<Finished, FetchError> {
        request.check_cancelled(source)?;
        let program = self.program.as_ref().ok_or_else(|| missing_git(source))?;
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env_clear()
            .envs(&self.environment)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: the closure runs in the child between `fork` and `exec` and only
        // calls `setsid`, which is async-signal-safe, and reads `errno`; it touches
        // no Rust state of the parent. The child leads no process group yet, so
        // `setsid` makes it the leader of a new session and of a new process group
        // whose ID is its process ID, with no controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command.spawn().map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                missing_git(source)
            } else {
                local(source, &format!("cannot start `git`: {error}"))
            }
        })?;
        let mut running = Running { child: Some(child) };
        let errors = running.read(source, request, output)?;
        let status = running.wait(source, request)?;
        Ok(Finished { status, errors })
    }

    /// Run the helper with `arguments` and return its whole standard output.
    ///
    /// # Errors
    ///
    /// As [`Helper::run`].
    pub fn capture(
        &self,
        source: &Source,
        request: &Request,
        arguments: &[OsString],
    ) -> Result<(Finished, Vec<u8>), FetchError> {
        let mut captured = Vec::new();
        let finished = self.run(source, request, arguments, &mut |bytes| {
            captured.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok((finished, captured))
    }
}

impl fmt::Debug for Helper {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("Helper")
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

/// How a run of the helper ended.
#[derive(Debug)]
pub struct Finished {
    /// The helper's exit status.
    pub status: ExitStatus,
    /// The end of its standard error, at most [`KEPT_ERRORS`] bytes.
    pub errors: Vec<u8>,
}

impl Finished {
    /// Whether the helper exited with status 0.
    pub fn success(&self) -> bool {
        self.status.success()
    }

    /// The exit code, if the helper exited.
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// The standard error, as text.
    pub fn error_text(&self) -> String {
        String::from_utf8_lossy(&self.errors).into_owned()
    }
}

/// The helper while it runs. Dropped before it is reaped, it kills the helper's
/// process group and reaps the helper, so that no early return leaves a process
/// behind.
struct Running {
    /// The helper, until it is reaped.
    child: Option<Child>,
}

impl Running {
    /// Read the helper's standard output into `output` and keep the end of its
    /// standard error, until both are closed; return the kept standard error.
    fn read(
        &mut self,
        source: &Source,
        request: &Request,
        output: &mut dyn FnMut(&[u8]) -> Result<(), FetchError>,
    ) -> Result<Vec<u8>, FetchError> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| local(source, "the `git` helper is gone"))?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(local(source, "the `git` helper has no output pipes"));
        };
        set_nonblocking(stdout.as_raw_fd())
            .and_then(|()| set_nonblocking(stderr.as_raw_fd()))
            .map_err(|error| local(source, &format!("cannot read `git`: {error}")))?;
        let mut buffer = vec![0_u8; BUFFER_SIZE];
        let mut errors = Vec::new();
        let mut out_open = true;
        let mut err_open = true;
        while out_open || err_open {
            request.check_cancelled(source)?;
            wait_readable(
                out_open.then_some(stdout.as_raw_fd()),
                err_open.then_some(stderr.as_raw_fd()),
            )
            .map_err(|error| local(source, &format!("cannot read `git`: {error}")))?;
            if out_open {
                out_open = drain(&mut stdout, &mut buffer, &mut |bytes| output(bytes))
                    .map_err(|problem| problem.into_error(source))?;
            }
            if err_open {
                err_open = drain(&mut stderr, &mut buffer, &mut |bytes| {
                    keep_end(&mut errors, bytes);
                    Ok(())
                })
                .map_err(|problem| problem.into_error(source))?;
            }
        }
        Ok(errors)
    }

    /// Wait for the helper to exit, in slices, looking at the cancellation between
    /// them, and reap it.
    fn wait(
        &mut self,
        source: &Source,
        request: &Request,
    ) -> Result<ExitStatus, FetchError> {
        loop {
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| local(source, "the `git` helper is gone"))?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    return Ok(status);
                },
                Ok(None) => {},
                Err(error) => {
                    return Err(local(source, &format!("cannot wait for `git`: {error}")));
                },
            }
            request.check_cancelled(source)?;
            thread::sleep(SLICE);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_group(&child);
            // The helper is killed: reaping it cannot block for long, and there is
            // nothing to do about a failure while dropping.
            let reaped = child.wait();
            drop(reaped);
        }
    }
}

/// Kill the process group of `child`, which leads its own session and so its
/// own group.
fn kill_group(child: &Child) {
    let Some(group) = i32::try_from(child.id()).ok().and_then(i32::checked_neg) else {
        return;
    };
    // SAFETY: `kill` takes no pointer; a negative ID names the process group that
    // the helper leads, which holds only the helper and its descendants. A group
    // that is already gone is no failure.
    let _status: libc::c_int = unsafe { libc::kill(group, libc::SIGKILL) };
}

/// A failure while reading one of the helper's pipes.
enum ReadProblem {
    /// The pipe could not be read.
    Io(io::Error),
    /// The consumer of the bytes failed.
    Consumer(FetchError),
}

impl ReadProblem {
    /// The fetch error of this problem, about `source`.
    fn into_error(
        self,
        source: &Source,
    ) -> FetchError {
        match self {
            Self::Io(error) => local(source, &format!("cannot read `git`: {error}")),
            Self::Consumer(error) => error,
        }
    }
}

/// Read what `pipe` holds now into `consume`; return whether it is still open.
fn drain(
    pipe: &mut impl io::Read,
    buffer: &mut [u8],
    consume: &mut dyn FnMut(&[u8]) -> Result<(), FetchError>,
) -> Result<bool, ReadProblem> {
    loop {
        match pipe.read(buffer) {
            Ok(0) => return Ok(false),
            Ok(read) => {
                let bytes = buffer.get(..read).unwrap_or_default();
                consume(bytes).map_err(ReadProblem::Consumer)?;
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
            Err(error) => return Err(ReadProblem::Io(error)),
        }
    }
}

/// Add `bytes` to `kept`, keeping its last [`KEPT_ERRORS`] bytes.
fn keep_end(
    kept: &mut Vec<u8>,
    bytes: &[u8],
) {
    kept.extend_from_slice(bytes);
    if let Some(excess) = kept.len().checked_sub(KEPT_ERRORS)
        && excess > 0
    {
        *kept = kept.get(excess..).map_or_default(<[u8]>::to_vec);
    }
}

/// Make the descriptor `fd` non-blocking.
fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl` with `F_GETFL` takes no pointer.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fcntl` with `F_SETFL` takes an integer of flags, no pointer.
    let set = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if set < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait at most [`SLICE`] until one of the open descriptors can be read.
fn wait_readable(
    out: Option<RawFd>,
    err: Option<RawFd>,
) -> io::Result<()> {
    let mut polls = [out, err].map(|fd| {
        libc::pollfd {
            // A negative descriptor is skipped by `poll`.
            fd: fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        }
    });
    let milliseconds = libc::c_int::try_from(SLICE.as_millis()).unwrap_or(libc::c_int::MAX);
    let count = libc::nfds_t::try_from(polls.len()).unwrap_or(0);
    // SAFETY: `polls` holds `count` valid `pollfd`s for the call.
    let ready = unsafe { libc::poll(polls.as_mut_ptr(), count, milliseconds) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// The `git` binary in the directories of `path`, the caller's `PATH`: the first
/// executable file named `git`. Empty entries are skipped.
fn find_program(path: Option<&str>) -> Option<PathBuf> {
    path?
        .split(':')
        .filter(|directory| !directory.is_empty())
        .map(|directory| Path::new(directory).join("git"))
        .find(|candidate| {
            candidate.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

/// The helper's environment of the caller environment `given`: every variable
/// but [`DROPPED`] and the numbered configuration variables, with
/// `GIT_TERMINAL_PROMPT=0`, literal pathspecs and the C locale. Every other
/// caller variable, `GIT_SSH_COMMAND` and `GIT_SSH` included, passes through with
/// its value, an empty one too; kizz sets neither.
pub fn environment(given: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut environment: BTreeMap<String, String> = given
        .iter()
        .filter(|(name, _)| {
            !DROPPED.contains(&name.as_str())
                && !DROPPED_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    environment.insert(GIT_TERMINAL_PROMPT.to_owned(), "0".to_owned());
    environment.insert(GIT_LITERAL_PATHSPECS.to_owned(), "1".to_owned());
    environment.insert(LC_ALL.to_owned(), "C".to_owned());
    environment
}

/// The command line of a run of the helper: the settings of every run, the
/// remote `origin` at `remote` when one is given (on the command line only, never
/// in the repository's configuration), the repository `repository` when one is
/// given, then `arguments`.
pub fn command_line(
    repository: Option<&Path>,
    remote: Option<&str>,
    arguments: &[&str],
) -> Vec<OsString> {
    let mut line: Vec<OsString> = Vec::new();
    let low_speed_time = INACTIVITY_TIMEOUT.as_secs().to_string();
    let settings = SETTINGS
        .iter()
        .map(|setting| (*setting).to_owned())
        .chain([
            "http.lowSpeedLimit=1".to_owned(),
            format!("http.lowSpeedTime={low_speed_time}"),
        ])
        .chain(remote.map(|remote| format!("remote.origin.url={remote}")));
    for setting in settings {
        line.push("-c".into());
        line.push(setting.into());
    }
    if let Some(repository) = repository {
        let mut option = OsString::from("--git-dir=");
        option.push(repository);
        line.push(option);
    }
    line.extend(arguments.iter().map(OsString::from));
    line
}

/// The error of a `git` that is not on the caller's `PATH`.
fn missing_git(source: &Source) -> FetchError {
    FetchError::new(
        source,
        FetchProblem::Local(
            "`git` is not on `PATH`: it is needed only by builds that use `git+` URLs".to_owned(),
        ),
    )
    .with_hint("install git, or put the directory that holds it on `PATH`")
}

/// The local error `text` about `source`.
pub fn local(
    source: &Source,
    text: &str,
) -> FetchError {
    FetchError::new(source, FetchProblem::Local(text.to_owned()))
}

/// A summary of `errors`, the standard error of a run, for an error message: its
/// `fatal:` and `error:` lines, else its last line, with the userinfo of every
/// URL in it removed (a `git+ssh` source keeps its user name) and every secret of
/// `source`'s URL replaced, at most [`LONGEST_SUMMARY`] characters.
pub fn summary(
    errors: &str,
    source: &Source,
) -> String {
    let lines: Vec<&str> = errors
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let marked: Vec<&str> = lines
        .iter()
        .filter_map(|line| {
            line.strip_prefix("fatal: ")
                .or_else(|| line.strip_prefix("error: "))
        })
        .collect();
    let chosen = if marked.is_empty() {
        lines.last().map_or_default(|line| vec![*line])
    } else {
        marked
    };
    let joined = if chosen.is_empty() {
        "git gave no reason".to_owned()
    } else {
        chosen.join("; ")
    };
    let redacted = redact(&joined, source);
    if redacted.chars().count() > LONGEST_SUMMARY {
        let mut short: String = redacted.chars().take(LONGEST_SUMMARY).collect();
        short.push_str("...");
        short
    } else {
        redacted
    }
}

/// The shortest secret of a source's URL that [`redact`] replaces wherever it
/// appears: shorter ones are replaced only inside a URL, so that a short user
/// name does not garble the text around it.
const SHORTEST_SECRET: usize = 6;

/// `text` with the userinfo of every URL in it removed, except the user name of
/// an `ssh` URL when `source` is a `git+ssh` source, and every secret of the URL
/// of `source` (its password, and its user name unless it is a `git+ssh` source)
/// of at least [`SHORTEST_SECRET`] characters replaced by `***`.
pub fn redact(
    text: &str,
    source: &Source,
) -> String {
    let keep_user = source.scheme() == kizz_fetch::Scheme::GitSsh;
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("://") {
        result.push_str(before);
        result.push_str("://");
        let end = after
            .find(|character: char| {
                character == '/'
                    || character.is_whitespace()
                    || matches!(character, '\'' | '"' | '<' | '>' | '`')
            })
            .unwrap_or(after.len());
        let (authority, tail) = after.split_at_checked(end).unwrap_or((after, ""));
        match authority.rsplit_once('@') {
            Some((userinfo, host)) => {
                if keep_user {
                    let user = userinfo.split_once(':').map_or(userinfo, |(user, _)| user);
                    result.push_str(user);
                    result.push('@');
                }
                result.push_str(host);
            },
            None => result.push_str(authority),
        }
        rest = tail;
    }
    result.push_str(rest);
    for secret in secrets(source, keep_user) {
        if secret.chars().count() >= SHORTEST_SECRET {
            result = result.replace(&secret, "***");
        }
    }
    result
}

/// The secrets of the URL of `source`: its password, and its user name unless
/// `keep_user`.
fn secrets(
    source: &Source,
    keep_user: bool,
) -> Vec<String> {
    let Some((_, after)) = source.remote().and_then(|remote| remote.split_once("://")) else {
        return Vec::new();
    };
    let authority = after.split('/').next().unwrap_or_default();
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return Vec::new();
    };
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let mut found = Vec::new();
    if !password.is_empty() {
        found.push(password.to_owned());
    }
    if !keep_user && !user.is_empty() {
        found.push(user.to_owned());
    }
    found
}

/// Unit tests for the helper.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{collections::BTreeMap, ffi::OsString, path::Path};

    use kizz_fetch::Source;

    use super::{command_line, environment, redact, summary};

    /// A caller environment of `pairs`.
    fn caller(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The prompt settings are always there, the variables that point git at
    /// another repository are dropped, and kizz sets no ssh of its own: with
    /// neither ssh variable in the caller environment the helper has neither, and
    /// the caller's `GIT_SSH_COMMAND` and `GIT_SSH` arrive unchanged, empty ones
    /// included.
    #[test]
    fn the_environment_never_prompts() {
        let plain = environment(&caller(&[
            ("HOME", "/home/user"),
            ("GIT_TERMINAL_PROMPT", "1"),
            ("GIT_DIR", "/elsewhere/.git"),
            ("GIT_CONFIG_PARAMETERS", "'core.x'='y'"),
            ("GIT_CONFIG_KEY_0", "remote.origin.url"),
            ("GIT_CONFIG_VALUE_0", "https://elsewhere"),
            ("GIT_GLOB_PATHSPECS", "1"),
        ]));
        assert_eq!(
            plain.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            plain.get("GIT_LITERAL_PATHSPECS").map(String::as_str),
            Some("1")
        );
        assert_eq!(plain.get("LC_ALL").map(String::as_str), Some("C"));
        assert!(!plain.contains_key("GIT_SSH_COMMAND"));
        assert!(!plain.contains_key("GIT_SSH"));
        assert_eq!(plain.get("HOME").map(String::as_str), Some("/home/user"));
        for dropped in [
            "GIT_DIR",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_GLOB_PATHSPECS",
        ] {
            assert!(!plain.contains_key(dropped), "{dropped}");
        }

        for (name, value) in [
            ("GIT_SSH_COMMAND", "ssh -i key"),
            ("GIT_SSH", "/usr/bin/plink"),
            ("GIT_SSH_COMMAND", ""),
            ("GIT_SSH", ""),
        ] {
            let own = environment(&caller(&[(name, value)]));
            assert_eq!(own.get(name).map(String::as_str), Some(value), "{name}");
            let other = if name == "GIT_SSH" {
                "GIT_SSH_COMMAND"
            } else {
                "GIT_SSH"
            };
            assert!(!own.contains_key(other), "{name}");
        }
    }

    /// The command line holds the settings of every run, the remote's URL as a
    /// command-line setting only, the repository, then the arguments.
    #[test]
    fn the_command_line_names_the_remote_on_the_command_line_only() {
        let line = command_line(
            Some(Path::new("/cache/fetch/git/abc.git")),
            Some("https://user:secret@host/org/repo.git"),
            &["fetch", "origin"],
        );
        let expected: Vec<OsString> = [
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.logAllRefUpdates=false",
            "-c",
            "protocol.version=2",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=60",
            "-c",
            "remote.origin.url=https://user:secret@host/org/repo.git",
            "--git-dir=/cache/fetch/git/abc.git",
            "fetch",
            "origin",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(line, expected);
        let local = command_line(None, None, &["ls-remote"]);
        assert!(
            !local
                .iter()
                .any(|part| part.to_string_lossy().contains("remote.origin"))
        );
        assert!(
            !local
                .iter()
                .any(|part| part.to_string_lossy().starts_with("--git-dir"))
        );
    }

    /// Userinfo in the text of an error is removed, but for the user name of a
    /// `git+ssh` source, and the source's own secrets are replaced.
    #[test]
    fn errors_hold_no_userinfo() {
        let https =
            Source::parse("git+https://token123:password9@host/repo.git//f?ref=main").unwrap();
        assert_eq!(
            redact(
                "unable to access 'https://token123:password9@host/repo.git/': refused; \
                 token123 password9",
                &https
            ),
            "unable to access 'https://host/repo.git/': refused; *** ***"
        );
        let ssh = Source::parse("git+ssh://git:password9@host/repo.git//f?ref=main").unwrap();
        assert_eq!(
            redact("ssh://git:password9@host/repo.git: denied, password9", &ssh),
            "ssh://git@host/repo.git: denied, ***"
        );
        assert_eq!(
            summary(
                "warning: something\nfatal: could not read https://a:b@h/r\n",
                &https
            ),
            "could not read https://h/r"
        );
        assert_eq!(summary("", &https), "git gave no reason");
        assert_eq!(summary("hint: x\nlast line\n", &https), "last line");
    }
}
