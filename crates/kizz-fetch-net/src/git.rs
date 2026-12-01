// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The git fetcher: files and trees of git repositories, for `git+https` URLs (and
//! their alias `git`), `git+ssh` URLs and `git+file` URLs, through the `git` binary.
//!
//! * `git` is found on the caller's `PATH` and runs as an untraced helper with the caller
//!   environment, so ssh agents, credential helpers and proxies work. It runs in a new
//!   session with no controlling terminal, with `GIT_TERMINAL_PROMPT=0` and standard
//!   input from `/dev/null`, so that neither git nor ssh can wait for an answer on the
//!   terminal. kizz sets neither `GIT_SSH_COMMAND` nor `GIT_SSH`: the caller's own, and
//!   its git configuration, `core.sshCommand` included, pass through untouched. The
//!   helper also gets literal pathspecs and the C locale, and never the variables that
//!   would point it at another repository (`GIT_DIR` and the like). Without `git` on
//!   `PATH`, an operation fails with an error that says `git` is needed only by builds
//!   that use `git+` URLs.
//! * A `git+ssh` or `git+https` (or `git`) URL whose host or user name begins with `-`,
//!   as written or percent-encoded, is a usage error before any process starts and before
//!   anything is created in the cache: git could read such a name as an option.
//! * Each remote has one bare, partial (`--filter=blob:none`) repository in the directory
//!   that the fetcher is given, `<cache>/fetch/git/`, named by the hexadecimal BLAKE3
//!   hash of the remote's canonical URL, so two URLs of one remote that differ only in
//!   userinfo share it, and two `git+ssh` URLs with different user names do not. The
//!   repository's configuration names the remote `origin` as a promisor with no URL: the
//!   URL as written, which may hold a credential, is given to the helper on its command
//!   line only, and no `FETCH_HEAD` or reflog is written. A lock file beside the
//!   repository serializes the operations on it.
//! * The cheap check, [`Fetcher::resolve`], is `git ls-remote`: a short `ref` is the tag
//!   `refs/tags/<ref>` before the branch `refs/heads/<ref>`, git's order, a full
//!   `refs/...` name is taken as written, and a full commit ID needs no `ls-remote`. The
//!   commit is fetched without blobs, and the object at the path decides: a moved commit
//!   whose object at the path is unchanged is "unchanged", with the new commit.
//! * Every validator holds the resolved commit as its [`ValidatorKind::Commit`] part and
//!   the object at the path as its [`ValidatorKind::Object`] part: for a tree its tree
//!   ID, and for a file its mode and blob ID, such as `100755 <blob ID>`, because a
//!   change of mode alone keeps the blob ID. The revision is the commit.
//! * [`Fetcher::list`] lists every entry below the tree path, with its path relative to
//!   it, blob ID, executable bit and kind (file, symbolic link or submodule), from git's
//!   tree objects alone (`git ls-tree -r -z`): a listing reads and transfers no blob, so
//!   every entry's size is unknown (`None`). Entry paths are checked by the entry path
//!   rules, with no `.` segment, and must be unique, before they are returned.
//! * [`Fetcher::get`], [`Fetcher::get_entry`] and [`Fetcher::get_batch`] fetch, in one
//!   batch, the blobs asked for that the repository lacks, and stream each blob's content
//!   to the sink. The blobs that it lacks are found by walking the objects below a tree
//!   that the repository holds (the file's directory, or the tree source's tree) with
//!   `git rev-list --objects --missing=print`: a blob that may be missing is never a
//!   starting point of the walk, which git before 2.45 refuses. Only the blobs of the
//!   file or entries asked for are transferred. [`Fetcher::get`] reports git's executable
//!   bit.
//! * The oldest git that the fetcher's commands need is 2.29, which added `git fetch
//!   --no-write-fetch-head`; every other feature that it uses is older (partial clone
//!   with `--filter=blob:none`, `git rev-list --missing=print`, and `--no-object-names`,
//!   from 2.23).
//! * A ref that does not exist, a path that is not in the tree, a file where a tree was
//!   asked for and the reverse are "definite"; a remote that git cannot reach, an
//!   authentication that cannot prompt and any other transport failure are "no answer".
//! * The request's cancellation kills the helper's process group, the group of its
//!   session, and ends the operation with [`FetchProblem::Cancelled`].
//! * No error, validator, revision, repository name or repository configuration holds a
//!   password, or, for a scheme other than `git+ssh`, any userinfo.

mod helper;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt,
    fs::{self, File, OpenOptions},
    io,
    os::fd::AsRawFd as _,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

pub use helper::PATH;
use helper::{Finished, Helper, command_line, local, summary};
use kizz_fetch::{
    BatchSink, Entry, EntryKind, FetchError, FetchProblem, Fetcher, FileInfo, Location, Request,
    Resolution, Resolved, Revision, Scheme, Source, SourceKind, Validator, ValidatorKind,
    is_full_commit_id, sink_error, validate_entry_path,
};

/// The configuration of a new bare repository: format version 1, whose
/// extension makes `origin` the promisor remote of a partial clone that leaves
/// out every blob. It names no URL.
const CONFIGURATION: [(&str, &str); 4] = [
    ("core.repositoryformatversion", "1"),
    ("extensions.partialClone", "origin"),
    ("remote.origin.promisor", "true"),
    ("remote.origin.partialclonefilter", "blob:none"),
];

/// The most object IDs that one `git` command line names: missing objects are
/// fetched in batches of this many.
const BATCH: usize = 1_000;

/// How long an operation waits between two attempts to take the lock of a
/// repository that another operation holds.
const LOCK_SLICE: Duration = Duration::from_millis(10);

/// The prefix of the refs that keep the fetched commits.
const KEPT_REFS: &str = "refs/kizz/";

/// The fetcher of `git+https`, `git`, `git+ssh` and `git+file` URLs.
///
/// It is built from the caller environment and the directory of its bare
/// repositories, and keeps no other state. Its `Debug` form shows the directory
/// and the `git` binary, never the environment.
pub struct GitFetcher {
    /// The helper.
    helper: Helper,
    /// The directory of the bare repositories, `<cache>/fetch/git`.
    directory: PathBuf,
}

impl GitFetcher {
    /// The fetcher of the caller environment `environment`, which keeps a bare
    /// repository for each remote in `directory`, `<cache>/fetch/git`. It looks for
    /// `git` on the `PATH` of `environment`, and never reads the process
    /// environment.
    #[must_use]
    pub fn new(
        environment: &BTreeMap<String, String>,
        directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            helper: Helper::new(environment),
            directory: directory.into(),
        }
    }

    /// The bare repository of the remote of the `git+` source `source`, whether or
    /// not it exists: `<directory>/<hexadecimal BLAKE3 hash of the canonical remote
    /// URL>.git`. `None` for a source of another scheme.
    #[must_use]
    pub fn repository(
        &self,
        source: &Source,
    ) -> Option<PathBuf> {
        match source.location() {
            Location::Git { repository, .. } => {
                Some(self.directory.join(repository_name(repository)))
            },
            Location::Http { .. } | Location::Github { .. } | Location::S3 { .. } => None,
        }
    }

    /// The operation's view of the `git+` source `source`, refused before
    /// anything runs when its host or user name begins with `-`.
    fn target<'s>(
        &self,
        source: &'s Source,
    ) -> Result<Target<'s>, FetchError> {
        let (Location::Git { path, git_ref, .. }, Some(remote), Some(repository)) =
            (source.location(), source.remote(), self.repository(source))
        else {
            return Err(FetchError::new(
                source,
                FetchProblem::Usage("the git fetcher serves `git+` URLs only".to_owned()),
            ));
        };
        refuse_option_names(source, remote)?;
        Ok(Target {
            source,
            path,
            git_ref,
            remote,
            repository,
        })
    }

    /// The commit that the `ref` of `target` names upstream, by `git ls-remote`.
    fn ls_remote(
        &self,
        target: &Target<'_>,
        request: &Request,
    ) -> Result<String, FetchError> {
        let names = ref_names(target.git_ref);
        let patterns = ls_remote_patterns(&names);
        let mut arguments = vec!["ls-remote", target.remote];
        arguments.extend(patterns.iter().map(String::as_str));
        let (finished, output) = self.helper.capture(
            target.source,
            request,
            &command_line(None, None, &arguments),
        )?;
        if !finished.success() {
            return Err(remote_failure(target, &finished));
        }
        let listed = String::from_utf8_lossy(&output);
        pick_commit(&listed, &names).ok_or_else(|| {
            FetchError::new(
                target.source,
                FetchProblem::RefNotFound(target.git_ref.to_owned()),
            )
            .with_hint(if target.git_ref.starts_with("refs/") {
                "the repository has no ref of that name".to_owned()
            } else {
                "it is neither a tag nor a branch of the repository; a commit is named by its full \
                 ID"
                .to_owned()
            })
        })
    }

    /// The repository of `target`, locked for this operation and created when it
    /// does not exist yet.
    fn open<'f, 's>(
        &'f self,
        target: &'f Target<'s>,
        request: &'f Request,
    ) -> Result<Session<'f, 's>, FetchError> {
        fs::create_dir_all(&self.directory).map_err(|error| {
            local(
                target.source,
                &format!(
                    "cannot create the directory of git repositories `{}`: {error}",
                    self.directory.display()
                ),
            )
        })?;
        let lock = lock(target, request)?;
        let session = Session {
            fetcher: self,
            target,
            request,
            _lock: lock,
        };
        session.create()?;
        Ok(session)
    }
}

impl fmt::Debug for GitFetcher {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.debug_struct("GitFetcher")
            .field("helper", &self.helper)
            .field("directory", &self.directory)
            .finish()
    }
}

/// A `git+` source, as the operations use it.
struct Target<'s> {
    /// The source.
    source: &'s Source,
    /// The percent-decoded path in the repository: empty for the whole repository,
    /// ending in `/` for any other tree.
    path: &'s str,
    /// The `ref`.
    git_ref: &'s str,
    /// The URL that git connects with, userinfo included: given to the helper on
    /// its command line only.
    remote: &'s str,
    /// The bare repository of the remote.
    repository: PathBuf,
}

/// An operation on a locked repository.
struct Session<'f, 's> {
    /// The fetcher.
    fetcher: &'f GitFetcher,
    /// The source.
    target: &'f Target<'s>,
    /// The request, whose cancellation stops the helper.
    request: &'f Request,
    /// The lock of the repository, held while the session lives.
    _lock: File,
}

/// What is at a path of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Object {
    /// The entry's mode, such as `0o100644`; `0o040000` for a tree.
    mode: u32,
    /// The type that git names: `blob`, `tree` or `commit`.
    kind: String,
    /// The object ID.
    id: String,
}

impl Object {
    /// The value of the [`ValidatorKind::Object`] part: the tree ID of a tree, and
    /// the mode and blob ID of a file.
    fn validator(&self) -> String {
        if self.kind == "tree" {
            self.id.clone()
        } else {
            format!("{:06o} {}", self.mode, self.id)
        }
    }
}

impl Session<'_, '_> {
    /// The source.
    const fn source(&self) -> &Source {
        self.target.source
    }

    /// The command line of a run in the repository, with the remote.
    fn line(
        &self,
        arguments: &[&str],
    ) -> Vec<OsString> {
        command_line(
            Some(self.target.repository.as_path()),
            Some(self.target.remote),
            arguments,
        )
    }

    /// Run `arguments` in the repository, and return the standard output; a
    /// failure is a local error.
    fn run_local(
        &self,
        arguments: &[&str],
    ) -> Result<Vec<u8>, FetchError> {
        let (finished, output) =
            self.fetcher
                .helper
                .capture(self.source(), self.request, &self.line(arguments))?;
        if finished.success() {
            Ok(output)
        } else {
            Err(local(
                self.source(),
                &format!(
                    "`git {}` failed: {}",
                    arguments.first().copied().unwrap_or_default(),
                    summary(&finished.error_text(), self.source())
                ),
            ))
        }
    }

    /// Create the bare repository when it does not exist: made under another name
    /// and renamed into place, so that it only ever appears complete.
    fn create(&self) -> Result<(), FetchError> {
        let repository = &self.target.repository;
        if repository.join("HEAD").exists() {
            return Ok(());
        }
        let source = self.source();
        let fail = |action: &str, path: &Path, error: &dyn fmt::Display| {
            local(
                source,
                &format!("cannot {action} `{}`: {error}", path.display()),
            )
        };
        let building = repository.with_extension("init");
        match fs::remove_dir_all(&building) {
            Ok(()) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(fail("remove", &building, &error)),
        }
        let mut init: Vec<OsString> =
            command_line(None, None, &["init", "--bare", "--quiet", "--template="]);
        init.push(building.clone().into_os_string());
        let (finished, _) = self.fetcher.helper.capture(source, self.request, &init)?;
        if !finished.success() {
            return Err(fail(
                "create the git repository",
                &building,
                &summary(&finished.error_text(), source),
            ));
        }
        for (name, value) in CONFIGURATION {
            let line = command_line(Some(building.as_path()), None, &["config", name, value]);
            let (finished, _) = self.fetcher.helper.capture(source, self.request, &line)?;
            if !finished.success() {
                return Err(fail(
                    "configure the git repository",
                    &building,
                    &summary(&finished.error_text(), source),
                ));
            }
        }
        fs::rename(&building, repository).map_err(|error| fail("rename", &building, &error))
    }

    /// Whether the repository keeps `commit`, fetched before.
    fn has_commit(
        &self,
        commit: &str,
    ) -> Result<bool, FetchError> {
        let name = format!("{KEPT_REFS}{commit}");
        let (finished, _) = self.fetcher.helper.capture(
            self.source(),
            self.request,
            &self.line(&["show-ref", "--verify", "--quiet", &name]),
        )?;
        match finished.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => {
                Err(local(
                    self.source(),
                    &format!(
                        "`git show-ref` failed: {}",
                        summary(&finished.error_text(), self.source())
                    ),
                ))
            },
        }
    }

    /// Fetch `wanted`, refspecs or object IDs, from the remote, without blobs
    /// other than those that `wanted` names.
    fn fetch(
        &self,
        wanted: &[String],
    ) -> Result<(), FetchError> {
        let mut arguments = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--filter=blob:none",
            "origin",
        ];
        arguments.extend(wanted.iter().map(String::as_str));
        let (finished, _) =
            self.fetcher
                .helper
                .capture(self.source(), self.request, &self.line(&arguments))?;
        if finished.success() {
            Ok(())
        } else {
            Err(remote_failure(self.target, &finished))
        }
    }

    /// Make sure the repository holds `commit` and its trees, fetching it when it
    /// does not.
    fn ensure_commit(
        &self,
        commit: &str,
    ) -> Result<(), FetchError> {
        if self.has_commit(commit)? {
            return Ok(());
        }
        self.fetch(&[format!("+{commit}:{KEPT_REFS}{commit}")])?;
        let peeled = format!("{commit}^{{commit}}");
        let (finished, _) = self.fetcher.helper.capture(
            self.source(),
            self.request,
            &self.line(&["rev-parse", "--verify", "--quiet", &peeled]),
        )?;
        if finished.success() {
            Ok(())
        } else {
            Err(FetchError::new(
                self.source(),
                FetchProblem::RefNotFound(self.target.git_ref.to_owned()),
            )
            .with_hint(format!("`{commit}` names no commit of the repository")))
        }
    }

    /// The object at the path of the source at `commit`, which the repository
    /// holds, checked against the source's kind.
    fn object(
        &self,
        commit: &str,
    ) -> Result<Object, FetchError> {
        let source = self.source();
        let kind = source.kind();
        let path = self.target.path.trim_end_matches('/');
        if path.is_empty() {
            return Ok(Object {
                mode: 0o040_000,
                kind: "tree".to_owned(),
                id: self.root_tree(commit)?,
            });
        }
        let Some(object) = self.at_path(commit, path)? else {
            return Err(
                FetchError::new(source, FetchProblem::PathNotInTree(path.to_owned()))
                    .with_hint(format!("it is not at the commit `{commit}`")),
            );
        };
        let type_name = object.kind.clone();
        match (kind, type_name.as_str(), object.mode) {
            (SourceKind::File, "blob", mode) if mode & 0o170_000 == 0o100_000 => Ok(object),
            (SourceKind::File, "blob", _) => {
                Err(
                    FetchError::new(source, FetchProblem::NotAFile(path.to_owned()))
                        .with_hint("it is a symbolic link, which kizz does not fetch"),
                )
            },
            (SourceKind::File, "tree", _) => {
                Err(FetchError::new(source, FetchProblem::TreeNotFile))
            },
            (SourceKind::File, ..) => {
                Err(
                    FetchError::new(source, FetchProblem::NotAFile(path.to_owned()))
                        .with_hint("it is a submodule, which kizz does not fetch"),
                )
            },
            (SourceKind::Tree, "tree", _) => Ok(object),
            (SourceKind::Tree, "blob", _) => {
                Err(FetchError::new(source, FetchProblem::FileNotTree))
            },
            (SourceKind::Tree, ..) => {
                Err(
                    FetchError::new(source, FetchProblem::FileNotTree).with_hint(format!(
                        "`{path}` is a submodule, which kizz does not fetch"
                    )),
                )
            },
        }
    }

    /// The ID of the root tree of `commit`, which the repository holds.
    fn root_tree(
        &self,
        commit: &str,
    ) -> Result<String, FetchError> {
        let root = format!("{commit}^{{tree}}");
        let output = self.run_local(&["rev-parse", "--verify", &root])?;
        let id = String::from_utf8_lossy(&output).trim().to_owned();
        checked_id(self.source(), &id)
    }

    /// The entry at `path`, not empty, of the root tree of `commit`, which the
    /// repository holds, read from the tree objects alone (`git ls-tree` without
    /// `-l`); `None` when there is none.
    fn at_path(
        &self,
        commit: &str,
        path: &str,
    ) -> Result<Option<Object>, FetchError> {
        let output = self.run_local(&["ls-tree", "-z", commit, "--", path])?;
        let found = output
            .split(|byte| *byte == 0)
            .filter_map(parse_record)
            .find(|record| record.path == path.as_bytes());
        found
            .map(|record| {
                Ok(Object {
                    mode: record.mode,
                    kind: record.kind.to_owned(),
                    id: checked_id(self.source(), record.id)?,
                })
            })
            .transpose()
    }

    /// The tree that holds the file of the source at `commit`: the directory of
    /// its path, which the repository holds once it holds `commit`.
    fn directory_tree(
        &self,
        commit: &str,
    ) -> Result<String, FetchError> {
        let path = self.target.path.trim_end_matches('/');
        let Some((directory, _)) = path.rsplit_once('/') else {
            return self.root_tree(commit);
        };
        match self.at_path(commit, directory)? {
            Some(object) if object.kind == "tree" => Ok(object.id),
            _ => {
                Err(local(
                    self.source(),
                    &format!("`git ls-tree` found no directory `{directory}` at `{commit}`"),
                ))
            },
        }
    }

    /// The IDs of `wanted` that the repository lacks. The objects below `tree`, a
    /// tree that the repository holds, are walked without fetching anything
    /// (`git rev-list --objects --missing=print`, whose only starting point is
    /// `tree`): an ID of `wanted` that the walk reports present is not missing, and
    /// any other is, whether the walk reports it missing or does not reach it.
    fn missing(
        &self,
        tree: &str,
        wanted: &[String],
    ) -> Result<Vec<String>, FetchError> {
        let mut lacking: BTreeSet<&str> = wanted.iter().map(String::as_str).collect();
        let output = self.run_local(&walk_arguments(tree))?;
        for line in String::from_utf8_lossy(&output).lines() {
            let line = line.trim();
            if !line.starts_with('?') {
                lacking.remove(line);
            }
        }
        Ok(lacking.into_iter().map(str::to_owned).collect())
    }

    /// Fetch the blobs of `wanted` that the repository lacks, found by a walk of
    /// `tree`, in as few batches as the command line allows, and no other blob.
    fn fetch_missing(
        &self,
        tree: &str,
        wanted: &[String],
    ) -> Result<(), FetchError> {
        let missing = self.missing(tree, wanted)?;
        for batch in batches(&missing) {
            self.fetch(batch)?;
        }
        Ok(())
    }

    /// The tree of the tree source at `commit`, which the repository holds once
    /// it holds `commit`, fetched without blobs when it does not yet.
    fn source_tree(
        &self,
        commit: &str,
    ) -> Result<String, FetchError> {
        if self.source().kind() != SourceKind::Tree {
            return Err(FetchError::new(
                self.source(),
                FetchProblem::Usage("the entries of a tree are read from a tree URL".to_owned()),
            ));
        }
        self.ensure_commit(commit)?;
        Ok(self.object(commit)?.id)
    }

    /// Stream the content of the blob `id`, which the repository holds, to
    /// `write`.
    fn stream(
        &self,
        id: &str,
        write: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), FetchError> {
        let source = self.source();
        let finished = self.fetcher.helper.run(
            source,
            self.request,
            &self.line(&["cat-file", "blob", id]),
            &mut |bytes| write(bytes).map_err(|error| sink_error(source, &error)),
        )?;
        if finished.success() {
            Ok(())
        } else {
            Err(local(
                source,
                &format!(
                    "`git cat-file` could not read the blob `{id}`: {}",
                    summary(&finished.error_text(), source)
                ),
            ))
        }
    }

    /// The entries below the tree `tree`, sorted by path.
    fn entries(
        &self,
        tree: &str,
    ) -> Result<Vec<Entry>, FetchError> {
        let source = self.source();
        let output = self.run_local(&listing_arguments(tree))?;
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        for raw in output
            .split(|byte| *byte == 0)
            .filter(|raw| !raw.is_empty())
        {
            let record = parse_record(raw).ok_or_else(|| {
                local(
                    source,
                    "`git ls-tree` listed an entry that kizz cannot read",
                )
            })?;
            let path = checked_path(source, record.path, &mut seen)?;
            let kind = match record.mode & 0o170_000 {
                0o100_000 => EntryKind::File,
                0o120_000 => EntryKind::SymbolicLink,
                0o160_000 => EntryKind::Submodule,
                _ => {
                    return Err(local(
                        source,
                        &format!(
                            "`git ls-tree` listed the entry {path:?} with the unknown mode {:o}",
                            record.mode
                        ),
                    ));
                },
            };
            entries.push(Entry {
                path,
                id: checked_id(source, record.id)?,
                size: None,
                executable: kind == EntryKind::File && record.mode & 0o111 != 0,
                kind,
            });
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }
}

/// One record of `git ls-tree -z`, without sizes.
struct Record<'a> {
    /// The mode.
    mode: u32,
    /// The type: `blob`, `tree` or `commit`.
    kind: &'a str,
    /// The object ID.
    id: &'a str,
    /// The path.
    path: &'a [u8],
}

/// The record `raw` of `git ls-tree -z` without `-l`: `<mode> <type>
/// <ID><TAB><path>`.
fn parse_record(raw: &[u8]) -> Option<Record<'_>> {
    let tab = raw.iter().position(|byte| *byte == b'\t')?;
    let (meta, rest) = raw.split_at_checked(tab)?;
    let path = rest.get(1..)?;
    let meta = std::str::from_utf8(meta).ok()?;
    let mut fields = meta.split_ascii_whitespace();
    let mode = u32::from_str_radix(fields.next()?, 8).ok()?;
    let kind = fields.next()?;
    let id = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    Some(Record {
        mode,
        kind,
        id,
        path,
    })
}

/// The arguments of the walk that finds the objects below `tree` that the
/// repository lacks, without fetching them: `tree` is its only starting point.
fn walk_arguments(tree: &str) -> [&str; 5] {
    [
        "rev-list",
        "--objects",
        "--missing=print",
        "--no-object-names",
        tree,
    ]
}

/// The arguments of the listing of the entries below `tree`: its tree objects
/// only, with no size (`-l` would read every blob, fetching the missing ones).
fn listing_arguments(tree: &str) -> [&str; 4] {
    ["ls-tree", "-r", "-z", tree]
}

/// The entry path `raw` of a tree of `source`, checked: UTF-8, by the entry path
/// rules, with no `.` segment, and not in `seen`, which it joins.
fn checked_path(
    source: &Source,
    raw: &[u8],
    seen: &mut BTreeSet<String>,
) -> Result<String, FetchError> {
    let rejected = |text: String| FetchError::new(source, FetchProblem::Usage(text));
    let path = String::from_utf8(raw.to_vec()).map_err(|_| {
        rejected(format!(
            "the tree has an entry whose path is not UTF-8: {:?}",
            String::from_utf8_lossy(raw)
        ))
    })?;
    validate_entry_path(&path).map_err(|error| rejected(error.to_string()))?;
    if path.split('/').any(|segment| segment == ".") {
        return Err(rejected(format!(
            "the tree entry path {path:?} is rejected because it has a `.` component"
        )));
    }
    if !seen.insert(path.clone()) {
        return Err(rejected(format!(
            "the tree lists the entry path {path:?} twice"
        )));
    }
    Ok(path)
}

/// `id` when it is an object ID: 40 or 64 hexadecimal digits, lower-cased.
fn checked_id(
    source: &Source,
    id: &str,
) -> Result<String, FetchError> {
    if is_full_commit_id(id) {
        Ok(id.to_ascii_lowercase())
    } else {
        Err(local(
            source,
            &format!("git gave {id:?} where an object ID belongs"),
        ))
    }
}

/// Whether `name`, a host or a user name as written in a URL, begins with `-`,
/// as written or percent-encoded (`%2D`).
fn begins_with_dash(name: &str) -> bool {
    name.starts_with('-')
        || name
            .get(..3)
            .is_some_and(|start| start.eq_ignore_ascii_case("%2d"))
}

/// Refuse the `git+ssh` or `git+https` (or `git`) source `source`, whose URL
/// that git connects with is `remote`, when its host or its user name begins with
/// `-`, which git could read as an option; `git+file` has no host.
fn refuse_option_names(
    source: &Source,
    remote: &str,
) -> Result<(), FetchError> {
    if !matches!(source.scheme(), Scheme::GitSsh | Scheme::GitHttps) {
        return Ok(());
    }
    let after = remote.split_once("://").map_or(remote, |(_, after)| after);
    let authority = after.split('/').next().unwrap_or_default();
    let (userinfo, host) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(userinfo, host)| (Some(userinfo), host));
    let user = userinfo.map(|userinfo| userinfo.split(':').next().unwrap_or_default());
    if begins_with_dash(host) || user.is_some_and(begins_with_dash) {
        return Err(FetchError::new(
            source,
            FetchProblem::Usage(format!(
                "the host or user name of `{}` begins with `-`, which git could read as an \
                 option: a host or user name may not begin with `-`",
                source.display()
            )),
        ));
    }
    Ok(())
}

/// The name of the bare repository of the remote whose canonical URL is
/// `canonical`: the hexadecimal BLAKE3 hash of the URL, then `.git`.
fn repository_name(canonical: &str) -> String {
    format!("{}.git", blake3::hash(canonical.as_bytes()).to_hex())
}

/// The full names that `git_ref` may stand for, in the order they are tried: a
/// full `refs/...` name as written, else the tag, then the branch.
fn ref_names(git_ref: &str) -> Vec<String> {
    if git_ref.starts_with("refs/") {
        vec![git_ref.to_owned()]
    } else {
        vec![
            format!("refs/tags/{git_ref}"),
            format!("refs/heads/{git_ref}"),
        ]
    }
}

/// The patterns that `git ls-remote` is asked for, to list `names`: each name,
/// and for a tag also its peeled form, `<name>^{}`, the commit that an annotated
/// tag points at.
fn ls_remote_patterns(names: &[String]) -> Vec<String> {
    names
        .iter()
        .flat_map(|name| {
            let peeled = name
                .starts_with("refs/tags/")
                .then(|| format!("{name}^{{}}"));
            std::iter::once(name.clone()).chain(peeled)
        })
        .collect()
}

/// The commit of the first of `names` in `listed`, the output of `git ls-remote`:
/// a tag's peeled commit when the listing has it.
fn pick_commit(
    listed: &str,
    names: &[String],
) -> Option<String> {
    let refs: BTreeMap<&str, &str> = listed
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| (name.trim(), id.trim()))
        .collect();
    names.iter().find_map(|name| {
        refs.get(format!("{name}^{{}}").as_str())
            .or_else(|| refs.get(name.as_str()))
            .filter(|id| is_full_commit_id(id))
            .map(|id| id.to_ascii_lowercase())
    })
}

/// The commit at which the content operations read `target`: the
/// [`ValidatorKind::Commit`] part of `at`, else the `ref` when it is a full commit
/// ID.
fn commit_of(
    target: &Target<'_>,
    at: &Resolved,
) -> Result<String, FetchError> {
    at.validator
        .get(ValidatorKind::Commit)
        .or_else(|| Some(target.git_ref).filter(|git_ref| is_full_commit_id(git_ref)))
        .filter(|commit| is_full_commit_id(commit))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            FetchError::new(
                target.source,
                FetchProblem::Usage(
                    "the revision to read names no commit: check the source first".to_owned(),
                ),
            )
        })
}

/// The error of a `git ls-remote` or `git fetch` that failed: a ref that the
/// remote does not have is "definite"; anything else, a remote that git cannot
/// reach or that refused it, is "no answer".
fn remote_failure(
    target: &Target<'_>,
    finished: &Finished,
) -> FetchError {
    let text = finished.error_text();
    let reason = summary(&text, target.source);
    let lower = text.to_ascii_lowercase();
    let missing_ref = [
        "not our ref",
        "couldn't find remote ref",
        "no such remote ref",
        "unadvertised object",
    ]
    .iter()
    .any(|known| lower.contains(known));
    if missing_ref {
        FetchError::new(
            target.source,
            FetchProblem::RefNotFound(target.git_ref.to_owned()),
        )
        .with_hint(format!("git says: {reason}"))
    } else {
        FetchError::new(target.source, FetchProblem::GitTransport(reason))
    }
}

/// `items` in batches of at most [`BATCH`].
fn batches(items: &[String]) -> impl Iterator<Item = &[String]> {
    let mut rest = items;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (batch, after) = rest.split_at_checked(BATCH.min(rest.len()))?;
        rest = after;
        Some(batch)
    })
}

/// Take the lock of the repository of `target`, a lock file beside it, waiting
/// while another operation holds it, until the request is cancelled.
fn lock(
    target: &Target<'_>,
    request: &Request,
) -> Result<File, FetchError> {
    let path = target.repository.with_extension("lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| {
            local(
                target.source,
                &format!("cannot open the lock file `{}`: {error}", path.display()),
            )
        })?;
    loop {
        request.check_cancelled(target.source)?;
        // SAFETY: `flock` takes no pointer, and `file` is open for the call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if locked == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ) {
            return Err(local(
                target.source,
                &format!("cannot lock `{}`: {error}", path.display()),
            ));
        }
        thread::sleep(LOCK_SLICE);
    }
}

impl Fetcher for GitFetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let target = self.target(source)?;
        let commit = if is_full_commit_id(target.git_ref) {
            target.git_ref.to_ascii_lowercase()
        } else {
            self.ls_remote(&target, request)?
        };
        let previous_object = previous.and_then(|known| known.get(ValidatorKind::Object));
        let previous_commit = previous.and_then(|known| known.get(ValidatorKind::Commit));
        if previous_object.is_some() && previous_commit == Some(commit.as_str()) {
            return Ok(Resolution::Unchanged(None));
        }
        let session = self.open(&target, request)?;
        session.ensure_commit(&commit)?;
        let object = session.object(&commit)?.validator();
        let resolved = Resolved {
            validator: Validator::new([
                (ValidatorKind::Commit, commit.clone()),
                (ValidatorKind::Object, object.clone()),
            ]),
            revision: Some(Revision::new(commit)),
        };
        if previous_object == Some(object.as_str()) {
            Ok(Resolution::Unchanged(Some(resolved)))
        } else {
            Ok(Resolution::Changed(resolved))
        }
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let target = self.target(source)?;
        let commit = commit_of(&target, at)?;
        let session = self.open(&target, request)?;
        session.ensure_commit(&commit)?;
        let object = session.object(&commit)?;
        let directory = session.directory_tree(&commit)?;
        session.fetch_missing(&directory, std::slice::from_ref(&object.id))?;
        session.stream(&object.id, &mut |bytes| sink.write_all(bytes))?;
        Ok(FileInfo {
            executable: object.mode & 0o111 != 0,
        })
    }

    fn list(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
    ) -> Result<Vec<Entry>, FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let target = self.target(source)?;
        let commit = commit_of(&target, at)?;
        let session = self.open(&target, request)?;
        session.ensure_commit(&commit)?;
        let tree = session.object(&commit)?;
        session.entries(&tree.id)
    }

    fn get_entry(
        &self,
        source: &Source,
        at: &Resolved,
        entry: &Entry,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let target = self.target(source)?;
        let ids = blob_ids(source, std::slice::from_ref(entry))?;
        let commit = commit_of(&target, at)?;
        let session = self.open(&target, request)?;
        let tree = session.source_tree(&commit)?;
        session.fetch_missing(&tree, &ids)?;
        session.stream(&entry.id, &mut |bytes| sink.write_all(bytes))
    }

    fn get_batch(
        &self,
        source: &Source,
        at: &Resolved,
        entries: &[Entry],
        request: &Request,
        sink: &mut dyn BatchSink,
    ) -> Result<(), FetchError> {
        request.refuse_headers(source)?;
        request.check_cancelled(source)?;
        let target = self.target(source)?;
        let ids = blob_ids(source, entries)?;
        let commit = commit_of(&target, at)?;
        let session = self.open(&target, request)?;
        let tree = session.source_tree(&commit)?;
        session.fetch_missing(&tree, &ids)?;
        for entry in entries {
            request.check_cancelled(source)?;
            sink.start(entry)
                .map_err(|error| sink_error(source, &error))?;
            session.stream(&entry.id, &mut |bytes| sink.write(entry, bytes))?;
            sink.finish(entry)
                .map_err(|error| sink_error(source, &error))?;
        }
        Ok(())
    }
}

/// The blob IDs of `entries`, which must be files with object IDs.
fn blob_ids(
    source: &Source,
    entries: &[Entry],
) -> Result<Vec<String>, FetchError> {
    entries
        .iter()
        .map(|entry| {
            if entry.kind == EntryKind::File && is_full_commit_id(&entry.id) {
                Ok(entry.id.to_ascii_lowercase())
            } else if entry.kind == EntryKind::File {
                Err(FetchError::new(
                    source,
                    FetchProblem::Usage(format!("the entry {:?} has no git object ID", entry.path)),
                ))
            } else {
                Err(FetchError::new(
                    source,
                    FetchProblem::NotAFile(entry.path.clone()),
                ))
            }
        })
        .collect()
}

/// Unit tests for the git fetcher.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::collections::BTreeMap;

    use kizz_fetch::{
        Cancellation, ErrorClass, FetchProblem, Fetcher as _, Request, Resolved, Revision, Source,
        Validator, ValidatorKind,
    };

    use super::{
        GitFetcher, Target, command_line, listing_arguments, ls_remote_patterns, parse_record,
        pick_commit, ref_names, walk_arguments,
    };

    /// An object ID made of `digit`.
    fn id(digit: char) -> String {
        std::iter::repeat_n(digit, 40).collect()
    }

    /// A fetcher with no `git`, whose repositories are in `/cache/fetch/git`.
    fn fetcher() -> GitFetcher {
        GitFetcher::new(&BTreeMap::new(), "/cache/fetch/git")
    }

    /// The target of `url`.
    fn target_of<'s>(
        fetcher: &GitFetcher,
        source: &'s Source,
    ) -> Target<'s> {
        fetcher.target(source).unwrap()
    }

    /// The repository is named by the canonical remote URL: userinfo does not
    /// change it for `git+https` and `git+file`, a `git+ssh` user name does, and
    /// the name holds no userinfo.
    #[test]
    fn the_repository_is_named_by_the_canonical_remote() {
        let fetcher = fetcher();
        let path = |url: &str| fetcher.repository(&Source::parse(url).unwrap()).unwrap();
        let plain = path("git+https://host/org/repo.git//a.txt?ref=main");
        assert_eq!(
            plain,
            path("git+https://user:secret@host/org/repo.git//docs/?ref=v1")
        );
        assert_eq!(plain, path("git://token@HOST/org/repo.git//?ref=main"));
        assert_eq!(
            path("git+file:///srv/repo.git//a?ref=main"),
            path("git+file://user:secret@/srv/repo.git//b/?ref=x")
        );
        assert_ne!(
            path("git+ssh://git@host/org/repo.git//a?ref=main"),
            path("git+ssh://deploy@host/org/repo.git//a?ref=main")
        );
        assert_eq!(
            path("git+ssh://git@host/org/repo.git//a?ref=main"),
            path("git+ssh://git:secret@host/org/repo.git//b?ref=x")
        );
        assert_ne!(plain, path("git+https://host/org/other.git//a?ref=main"));
        let expected = format!(
            "{}.git",
            blake3::hash(b"git+https://host/org/repo.git").to_hex()
        );
        assert_eq!(
            plain,
            std::path::Path::new("/cache/fetch/git").join(expected)
        );
        for url in [
            "git+https://user:secret@host/org/repo.git//a?ref=main",
            "git+ssh://git:secret@host/org/repo.git//a?ref=main",
        ] {
            let shown = path(url).display().to_string();
            assert!(
                !shown.contains("secret") && !shown.contains("user"),
                "{shown}"
            );
        }
        assert_eq!(
            fetcher.repository(&Source::parse("https://host/a").unwrap()),
            None
        );
    }

    /// The URL as written, userinfo included, is on the helper's command line
    /// only; a `git+ssh` URL becomes the `ssh` remote that git expects.
    #[test]
    fn the_remote_is_on_the_command_line() {
        let fetcher = fetcher();
        let source = Source::parse("git+ssh://git@host/org/repo.git//p?ref=main").unwrap();
        let target = target_of(&fetcher, &source);
        assert_eq!(target.remote, "ssh://git@host/org/repo.git");
        let line = command_line(None, None, &["ls-remote", target.remote, "refs/tags/main"]);
        assert_eq!(
            line.iter()
                .rev()
                .take(3)
                .map(|part| part.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["refs/tags/main", "ssh://git@host/org/repo.git", "ls-remote"]
        );

        let secret =
            Source::parse("git+https://user:secret@host/org/repo.git//p?ref=main").unwrap();
        let target = target_of(&fetcher, &secret);
        assert_eq!(target.remote, "https://user:secret@host/org/repo.git");
        let line = command_line(Some(target.repository.as_path()), Some(target.remote), &[
            "fetch", "origin",
        ]);
        let with_secret: Vec<String> = line
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .filter(|part| part.contains("secret"))
            .collect();
        assert_eq!(with_secret, [
            "remote.origin.url=https://user:secret@host/org/repo.git"
        ]);

        let file = Source::parse("git+file:///srv/repo.git//p?ref=main").unwrap();
        assert_eq!(target_of(&fetcher, &file).remote, "file:///srv/repo.git");
        let alias = Source::parse("git://host/org/repo.git//p?ref=main").unwrap();
        assert_eq!(
            target_of(&fetcher, &alias).remote,
            "https://host/org/repo.git"
        );
    }

    /// A short name is the tag before the branch, a full name is taken as
    /// written, and a tag's peeled commit is the one picked.
    #[test]
    fn short_names_are_tags_then_branches() {
        assert_eq!(ref_names("v1"), ["refs/tags/v1", "refs/heads/v1"]);
        assert_eq!(ref_names("feature/x"), [
            "refs/tags/feature/x",
            "refs/heads/feature/x"
        ]);
        assert_eq!(ref_names("refs/heads/v1"), ["refs/heads/v1"]);
        assert_eq!(ls_remote_patterns(&ref_names("v1")), [
            "refs/tags/v1",
            "refs/tags/v1^{}",
            "refs/heads/v1"
        ]);
        assert_eq!(ls_remote_patterns(&ref_names("refs/heads/v1")), [
            "refs/heads/v1"
        ]);
        let tag = id('a');
        let peeled = id('b');
        let branch = id('c');
        let listed =
            format!("{branch}\trefs/heads/v1\n{tag}\trefs/tags/v1\n{peeled}\trefs/tags/v1^{{}}\n");
        assert_eq!(pick_commit(&listed, &ref_names("v1")), Some(peeled.clone()));
        assert_eq!(
            pick_commit(&listed, &ref_names("refs/heads/v1")),
            Some(branch)
        );
        let light = format!("{tag}\trefs/tags/v2\n");
        assert_eq!(pick_commit(&light, &ref_names("v2")), Some(tag));
        assert_eq!(pick_commit(&listed, &ref_names("v3")), None);
        assert_eq!(
            pick_commit("nonsense\trefs/tags/v1\n", &ref_names("v1")),
            None
        );
    }

    /// Records of `git ls-tree -z` without sizes are read; malformed ones, and
    /// the records of `-l`, which hold a size, are not.
    #[test]
    fn tree_records_are_read() {
        let id = id('d');
        let plain = format!("100755 blob {id}\tdir/run.sh");
        let record = parse_record(plain.as_bytes()).unwrap();
        assert_eq!(
            (record.mode, record.kind, record.id, record.path),
            (0o100_755, "blob", id.as_str(), b"dir/run.sh".as_slice())
        );
        let newline = format!("100644 blob {id}\ta\nb");
        assert_eq!(
            parse_record(newline.as_bytes()).unwrap().path,
            b"a\nb".as_slice()
        );
        let submodule = format!("160000 commit {id}\tsub");
        assert_eq!(parse_record(submodule.as_bytes()).unwrap().kind, "commit");
        let sized = format!("100644 blob {id}     123\ta");
        assert!(parse_record(sized.as_bytes()).is_none());
        assert!(parse_record(b"100644 blob\tname").is_none());
        assert!(parse_record(b"no tab here").is_none());
    }

    /// The command lines that touch objects: the walk that finds missing blobs
    /// has one starting point, the tree it is given, never a blob ID; and the
    /// listing of a tree asks for no size (`-l`, `--long`), which would read every
    /// blob, and is neither a fetch nor a `cat-file`.
    #[test]
    fn the_walk_starts_at_a_tree_and_the_listing_reads_no_blob() {
        let tree = id('e');
        let walk = walk_arguments(&tree);
        assert_eq!(walk.first(), Some(&"rev-list"));
        let starting_points: Vec<&str> = walk
            .iter()
            .skip(1)
            .copied()
            .filter(|argument| !argument.starts_with('-'))
            .collect();
        assert_eq!(starting_points, [tree.as_str()]);
        assert!(walk.contains(&"--missing=print"));
        assert!(
            !walk
                .iter()
                .any(|argument| argument.starts_with("--allow-missing"))
        );

        let listing = listing_arguments(&tree);
        assert_eq!(listing, ["ls-tree", "-r", "-z", tree.as_str()]);
        let line = command_line(None, None, &listing);
        for refused in ["-l", "--long", "fetch", "cat-file"] {
            assert!(
                !line.iter().any(|part| part == refused),
                "{refused}: {line:?}"
            );
        }
    }

    /// A `git+ssh` host or user name or a `git+https` (or `git`) host that begins
    /// with `-`, written literally or percent-encoded, is a usage error that
    /// names the URL without its secret, raised before anything runs; a `-`
    /// elsewhere is accepted, and `git+file` has no host to check.
    #[test]
    fn a_host_or_user_name_that_begins_with_a_dash_is_refused() {
        let fetcher = fetcher();
        for url in [
            "git+ssh://-oProxyCommand=x/org/repo.git//f?ref=main",
            "git+ssh://-oProxyCommand=x@host/org/repo.git//f?ref=main",
            "git+ssh://-oProxyCommand=x:secret@host/org/repo.git//f?ref=main",
            "git+https://-host/org/repo.git//f?ref=main",
            "git+https://user:secret@-host/org/repo.git//f?ref=main",
            "git://-host/org/repo.git//f?ref=main",
            "git+ssh://%2DoProxyCommand=x/org/repo.git//f?ref=main",
            "git+ssh://%2doProxyCommand=x@host/org/repo.git//f?ref=main",
            "git+https://%2Dhost/org/repo.git//f?ref=main",
        ] {
            let source = Source::parse(url).unwrap();
            let Err(error) = fetcher.target(&source) else {
                panic!("{url}: accepted");
            };
            assert_eq!(error.class(), ErrorClass::Usage, "{url}: {error}");
            let shown = error.to_string();
            assert!(shown.contains("may not begin with `-`"), "{url}: {shown}");
            assert!(shown.contains(source.display()), "{url}: {shown}");
            assert!(!shown.contains("secret"), "{url}: {shown}");
            let at = Resolved {
                validator: Validator::new([(ValidatorKind::Commit, id('a'))]),
                revision: Some(Revision::new(id('a'))),
            };
            let request = Request::new(Cancellation::new());
            let resolved = fetcher.resolve(&source, None, &request).unwrap_err();
            let got = fetcher
                .get(&source, &at, &request, &mut Vec::new())
                .unwrap_err();
            for error in [resolved, got] {
                assert!(
                    matches!(error.problem(), FetchProblem::Usage(text) if text.contains("`-`")),
                    "{url}: {error}"
                );
            }
        }
        for url in [
            "git+ssh://git-user@my-host/org/repo.git//f?ref=main",
            "git+https://my-host/org/repo.git//f?ref=main",
            "git+https://git-user@my-host/org/repo.git//f?ref=main",
            "git+ssh://my-host-/org/repo.git//f?ref=main",
            "git+file:///srv/-repo.git//f?ref=main",
        ] {
            let source = Source::parse(url).unwrap();
            assert!(fetcher.target(&source).is_ok(), "{url}");
        }
    }
}
