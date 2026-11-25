// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! An in-memory fake fetcher, for the tests of kizz's crates.
//!
//! [`FakeFetcher`] serves every scheme from content that a test scripts, and logs
//! every call it receives, so a test can prove that a check was or was not made.
//! It opens no socket and starts no thread. Register it in a
//! [`Registry`](crate::Registry) for the schemes a test uses, keep another handle
//! to it, and script it between the calls of the code under test.
//!
//! Content is scripted by source URL, which the fake reads by its canonical form,
//! so `git://h/r.git//f?ref=main` and `git+https://h/r.git//f?ref=main` script the
//! same file.
//!
//! * `github` and `git+` URLs script a repository: each change makes a new commit on the
//!   URL's `ref` with the change applied to the ref's tree, so every file of one
//!   repository and ref shares the commits. A `ref` that is a full commit ID reads that
//!   commit. The validator is the commit ID and the ID of the object at the path, so a
//!   moved ref whose object at the path is unchanged answers "unchanged" with the new
//!   commit. The revision is the commit ID.
//! * `https`, `http` and `s3` URLs script one object each, a file or, for an `s3` prefix,
//!   a tree. Each change makes a new version with a new `ETag`, which is the validator
//!   (an `ETag`, an S3 `ETag` or a listing digest) and the revision. Content is read at
//!   the version that the resolved validator names. These schemes have no executable bit:
//!   their files are never executable, and scripting an executable one is an error.
//!
//! [`FakeFetcher::get`] writes at most [`CHUNK_SIZE`] bytes at a time, checking for
//! cancellation before each write, and reports the scripted executable bit; the bit is
//! part of a file's object ID, so changing only the bit changes the validator. Headers
//! are accepted on `https` and `http` URLs only. A scripted failure comes back with
//! its problem, and so in its class.

use std::{collections::BTreeMap, io, sync::Mutex};

use kizz_threads::LockError;

use crate::{
    Entry, EntryKind, FetchError, FetchProblem, Fetcher, FileInfo, Location, Request, Resolution,
    Resolved, Revision, Scheme, Source, SourceError, SourceKind, Validator, ValidatorKind,
    sink_error,
};

/// The largest part of a file that the fake writes to a sink at once.
pub const CHUNK_SIZE: usize = 8 * 1024;

/// One fetcher operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    /// [`Fetcher::resolve`], the cheap check.
    Resolve,
    /// [`Fetcher::get`], the content of a file source.
    Get,
    /// [`Fetcher::list`], the entries of a tree source.
    List,
    /// [`Fetcher::get_entry`], the content of one entry of a tree; the default
    /// [`Fetcher::get_batch`] calls it for each entry.
    GetEntry,
}

/// One call that the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The operation.
    pub operation: Operation,
    /// The source's canonical URL.
    pub url: String,
    /// For [`Operation::Resolve`], the previous validator that the caller passed.
    pub previous: Option<Validator>,
    /// For the content operations, the resolved revision that the caller passed.
    pub at: Option<Resolved>,
    /// For [`Operation::GetEntry`], the entry's relative path.
    pub entry: Option<String>,
}

/// One entry of a scripted tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeEntry {
    /// The path relative to the tree's root; the fake does not check it, so a test
    /// can script a path that the entry path rules reject.
    pub path: String,
    /// File, symbolic link or submodule.
    pub kind: EntryKind,
    /// Whether the entry is executable.
    pub executable: bool,
    /// The content: a file's bytes, a link's target or a submodule's commit.
    pub content: Vec<u8>,
    /// Whether the listing gives the entry's size, its content's length, as an S3
    /// listing does; `false` lists it with no size, as git does. `true` unless
    /// [`FakeEntry::with_unknown_size`] made it.
    pub size_listed: bool,
}

impl FakeEntry {
    /// A regular file that is not executable.
    pub fn file(
        path: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: EntryKind::File,
            executable: false,
            content: content.into(),
            size_listed: true,
        }
    }

    /// An executable regular file.
    pub fn executable(
        path: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            executable: true,
            ..Self::file(path, content)
        }
    }

    /// A symbolic link to `target`.
    pub fn symbolic_link(
        path: impl Into<String>,
        target: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            kind: EntryKind::SymbolicLink,
            ..Self::file(path, target)
        }
    }

    /// A submodule at `commit`.
    pub fn submodule(
        path: impl Into<String>,
        commit: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            kind: EntryKind::Submodule,
            ..Self::file(path, commit)
        }
    }

    /// This entry, listed with no size, as git lists every entry.
    #[must_use]
    pub fn with_unknown_size(self) -> Self {
        Self {
            size_listed: false,
            ..self
        }
    }

    /// The entry as a fetcher lists it, with its path relative to a tree's root.
    fn listed(
        &self,
        path: String,
    ) -> Entry {
        Entry {
            path,
            id: digest(&[self.content.as_slice()]),
            size: self
                .size_listed
                .then(|| u64::try_from(self.content.len()).unwrap_or(u64::MAX)),
            executable: self.executable,
            kind: self.kind,
        }
    }

    /// The ID of the entry's object: a digest of its kind, executable bit and
    /// content.
    fn object(&self) -> String {
        digest(&[
            kind_name(self.kind).as_bytes(),
            [u8::from(self.executable)].as_slice(),
            self.content.as_slice(),
        ])
    }
}

/// What a test did wrong when it scripted the fake, or a lock that stayed held.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FakeError {
    /// The URL does not parse.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// The fake's state stayed locked.
    #[error(transparent)]
    Lock(#[from] LockError),
    /// The script asks for something that the URL's scheme cannot have, such as a
    /// tree on an `https` URL.
    #[error("{0}")]
    Script(String),
}

/// A fake fetcher that serves scripted content from memory and logs every call.
#[derive(Debug, Default)]
pub struct FakeFetcher {
    /// The scripted content, the scripted failures and the call log.
    state: Mutex<State>,
}

/// The state of a [`FakeFetcher`].
#[derive(Debug, Default)]
struct State {
    /// The last number given to a commit or version.
    counter: u64,
    /// The repositories of `github` and `git+` URLs, by repository key.
    repositories: BTreeMap<String, Repository>,
    /// The objects of `https`, `http` and `s3` URLs, by canonical URL.
    objects: BTreeMap<String, Object>,
    /// The scripted failures, by canonical URL.
    failures: BTreeMap<String, Vec<Failure>>,
    /// Every call, in order.
    calls: Vec<Call>,
}

/// A scripted repository.
#[derive(Debug, Default)]
struct Repository {
    /// The commit of each ref.
    refs: BTreeMap<String, String>,
    /// The tree of each commit: the entries by path in the repository.
    commits: BTreeMap<String, Tree>,
}

/// The entries of a tree, by path.
type Tree = BTreeMap<String, FakeEntry>;

/// A scripted `https`, `http` or `s3` object.
#[derive(Debug, Default)]
struct Object {
    /// Every version, oldest first.
    versions: Vec<Version>,
    /// Whether the object was removed after its last version.
    removed: bool,
}

/// One version of an object.
#[derive(Debug, Clone)]
struct Version {
    /// The version's `ETag`.
    tag: String,
    /// Its content.
    content: Content,
}

/// The content of a version: a file or a tree.
#[derive(Debug, Clone)]
enum Content {
    /// A file; an object's executable bit is not kept, as S3 keeps none.
    File(Vec<u8>),
    /// A tree's entries, by path relative to its root.
    Tree(Tree),
}

/// A scripted failure.
#[derive(Debug, Clone)]
struct Failure {
    /// The operation that fails, or `None` for every operation.
    operation: Option<Operation>,
    /// The problem it fails with.
    problem: FetchProblem,
    /// Whether it fails once only.
    once: bool,
}

/// Where a parsed source lives in the fake.
enum Place {
    /// A path in a repository at a ref.
    Repository {
        /// The repository key.
        key: String,
        /// The ref.
        git_ref: String,
        /// The path in the repository: empty for the whole repository, ending in
        /// `/` for any other tree.
        path: String,
    },
    /// An object, by canonical URL.
    Object(String),
}

/// The place of `source`.
fn place(source: &Source) -> Place {
    match source.location() {
        Location::Github {
            owner,
            repository,
            path,
            git_ref,
        } => {
            Place::Repository {
                key: format!("github://{owner}/{repository}"),
                git_ref: git_ref.clone(),
                path: path.clone(),
            }
        },
        Location::Git {
            repository,
            path,
            git_ref,
        } => {
            Place::Repository {
                key: repository.clone(),
                git_ref: git_ref.clone(),
                path: path.clone(),
            }
        },
        Location::Http { .. } | Location::S3 { .. } => Place::Object(source.canonical().to_owned()),
    }
}

/// The name of an entry kind, for object IDs.
const fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::SymbolicLink => "link",
        EntryKind::Submodule => "submodule",
    }
}

/// A 64-bit FNV-1a digest of `parts`, each ended by a `0xff` byte, in hexadecimal.
fn digest(parts: &[&[u8]]) -> String {
    /// The FNV-1a prime.
    const PRIME: u64 = 0x0100_0000_01B3;
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for part in parts {
        for byte in part.iter().chain([0xFF].iter()) {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(PRIME);
        }
    }
    format!("{hash:016x}")
}

/// The entries of `tree` under `prefix`, empty or ending in `/`, by path relative
/// to it.
fn subtree(
    tree: &Tree,
    prefix: &str,
) -> Tree {
    tree.iter()
        .filter_map(|(path, entry)| {
            path.strip_prefix(prefix)
                .map(|relative| (relative.to_owned(), entry.clone()))
        })
        .collect()
}

/// The ID of a tree's object: a digest of each entry's path and object.
fn tree_object(tree: &Tree) -> String {
    let parts: Vec<String> = tree
        .iter()
        .map(|(path, entry)| format!("{path}\0{}", entry.object()))
        .collect();
    let bytes: Vec<&[u8]> = parts.iter().map(String::as_bytes).collect();
    digest(&bytes)
}

/// The entries of `tree` as a fetcher lists them, sorted by path.
fn listing(tree: &Tree) -> Vec<Entry> {
    tree.iter()
        .map(|(path, entry)| entry.listed(path.clone()))
        .collect()
}

/// The validator kind of an object's version, by the source's scheme and kind.
fn object_kind(source: &Source) -> ValidatorKind {
    match (source.scheme(), source.kind()) {
        (Scheme::S3, SourceKind::Tree) => ValidatorKind::Listing,
        (Scheme::S3, SourceKind::File) => ValidatorKind::S3ETag,
        _ => ValidatorKind::ETag,
    }
}

impl State {
    /// A new number for a commit or version.
    fn next(&mut self) -> u64 {
        self.counter = self.counter.saturating_add(1);
        self.counter
    }

    /// Record a call.
    fn log(
        &mut self,
        operation: Operation,
        source: &Source,
        previous: Option<&Validator>,
        at: Option<&Resolved>,
        entry: Option<&Entry>,
    ) {
        self.calls.push(Call {
            operation,
            url: source.canonical().to_owned(),
            previous: previous.cloned(),
            at: at.cloned(),
            entry: entry.map(|entry| entry.path.clone()),
        });
    }

    /// The scripted failure of `operation` on `source`, if any; a failure that
    /// fails once is used up.
    fn failure(
        &mut self,
        operation: Operation,
        source: &Source,
    ) -> Option<FetchProblem> {
        let failures = self.failures.get_mut(source.canonical())?;
        let position = failures
            .iter()
            .position(|failure| failure.operation.is_none_or(|only| only == operation))?;
        let failure = failures.get(position)?.clone();
        if failure.once {
            let rest = failures
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != position)
                .map(|(_, failure)| failure.clone())
                .collect();
            *failures = rest;
        }
        Some(failure.problem)
    }

    /// Apply `change` to the tree of `source`'s ref, as a new commit, or as a new
    /// version of its object, and return the new revision.
    fn change(
        &mut self,
        source: &Source,
        change: &Change,
    ) -> Result<Revision, FakeError> {
        let number = self.next();
        match place(source) {
            Place::Repository { key, git_ref, path } => {
                let repository = self.repositories.entry(key).or_default();
                let mut tree = repository
                    .refs
                    .get(&git_ref)
                    .and_then(|commit| repository.commits.get(commit))
                    .cloned()
                    .unwrap_or_default();
                match change {
                    Change::File(content, executable) => {
                        let directory = format!("{path}/");
                        tree.retain(|known, _| !known.starts_with(&directory));
                        tree.insert(path.clone(), FakeEntry {
                            path,
                            kind: EntryKind::File,
                            executable: *executable,
                            content: content.clone(),
                            size_listed: true,
                        });
                    },
                    Change::Tree(entries) => {
                        tree.retain(|known, _| !known.starts_with(&path));
                        tree.remove(path.trim_end_matches('/'));
                        for entry in entries {
                            let full = format!("{path}{}", entry.path);
                            tree.insert(full.clone(), FakeEntry {
                                path: full,
                                ..entry.clone()
                            });
                        }
                    },
                    Change::Remove => {
                        if path.is_empty() || path.ends_with('/') {
                            tree.retain(|known, _| !known.starts_with(&path));
                        } else {
                            tree.remove(&path);
                        }
                    },
                    Change::Move => {},
                }
                let commit = format!("{number:040x}");
                repository.commits.insert(commit.clone(), tree);
                repository.refs.insert(git_ref, commit.clone());
                Ok(Revision::new(commit))
            },
            Place::Object(url) => {
                let object = self.objects.entry(url).or_default();
                let content = match change {
                    Change::File(content, executable) => object_file(source, content, *executable)?,
                    Change::Tree(entries) => {
                        if source.kind() == SourceKind::File {
                            return Err(FakeError::Script(format!(
                                "`{}` is a file URL: only `git+` and `s3` URLs that end in `/` \
                                 are trees",
                                source.display()
                            )));
                        }
                        Content::Tree(
                            entries
                                .iter()
                                .map(|entry| (entry.path.clone(), entry.clone()))
                                .collect(),
                        )
                    },
                    Change::Remove => {
                        object.removed = true;
                        return Ok(Revision::new(String::new()));
                    },
                    Change::Move => {
                        match object.versions.last() {
                            Some(version) if !object.removed => version.content.clone(),
                            _ => {
                                return Err(FakeError::Script(format!(
                                    "`{}` has no content to move",
                                    source.display()
                                )));
                            },
                        }
                    },
                };
                let tag = format!("\"v{number}\"");
                object.versions.push(Version {
                    tag: tag.clone(),
                    content,
                });
                object.removed = false;
                Ok(Revision::new(tag))
            },
        }
    }

    /// The commit that `git_ref` names in the repository `key`, and its tree.
    fn commit(
        &self,
        source: &Source,
        key: &str,
        git_ref: &str,
    ) -> Result<(String, &Tree), FetchError> {
        let repository = self
            .repositories
            .get(key)
            .ok_or_else(|| FetchError::new(source, FetchProblem::NotFound))?;
        let commit = repository
            .refs
            .get(git_ref)
            .cloned()
            .or_else(|| {
                repository
                    .commits
                    .contains_key(git_ref)
                    .then(|| git_ref.to_owned())
            })
            .ok_or_else(|| {
                FetchError::new(source, FetchProblem::RefNotFound(git_ref.to_owned()))
            })?;
        let tree = repository
            .commits
            .get(&commit)
            .ok_or_else(|| FetchError::new(source, FetchProblem::RefNotFound(commit.clone())))?;
        Ok((commit, tree))
    }

    /// The tree of the commit that the validator `at` names, in the repository
    /// `key`.
    fn tree_at(
        &self,
        source: &Source,
        key: &str,
        at: &Resolved,
    ) -> Result<&Tree, FetchError> {
        let commit = at
            .validator
            .get(ValidatorKind::Commit)
            .ok_or_else(|| not_resolved(source))?;
        self.repositories
            .get(key)
            .and_then(|repository| repository.commits.get(commit))
            .ok_or_else(|| not_resolved(source))
    }

    /// The version of the object `url` that the validator `at` names.
    fn version_at(
        &self,
        source: &Source,
        url: &str,
        at: &Resolved,
    ) -> Result<&Version, FetchError> {
        let object = self
            .objects
            .get(url)
            .ok_or_else(|| FetchError::new(source, FetchProblem::NotFound))?;
        if object.removed {
            return Err(FetchError::new(source, FetchProblem::NotFound));
        }
        let tag = at
            .validator
            .get(object_kind(source))
            .ok_or_else(|| not_resolved(source))?;
        object
            .versions
            .iter()
            .find(|version| version.tag == tag)
            .ok_or_else(|| not_resolved(source))
    }

    /// The current version of the object `url`, or the definite error that a
    /// missing one is.
    fn current_version(
        &self,
        source: &Source,
        url: &str,
    ) -> Result<&Version, FetchError> {
        let current = self
            .objects
            .get(url)
            .filter(|object| !object.removed)
            .and_then(|object| object.versions.last());
        if let Some(version) = current {
            return Ok(version);
        }
        let other = match source.kind() {
            SourceKind::File => format!("{url}/"),
            SourceKind::Tree => url.trim_end_matches('/').to_owned(),
        };
        let mismatch = self
            .objects
            .get(&other)
            .is_some_and(|object| !object.removed && !object.versions.is_empty());
        Err(FetchError::new(
            source,
            if mismatch {
                kind_mismatch(source)
            } else {
                FetchProblem::NotFound
            },
        ))
    }
}

/// The content of the `https`, `http` or `s3` file `source` scripted with
/// `content`, or the script error of a tree URL, or of an executable file, which
/// these schemes cannot have.
fn object_file(
    source: &Source,
    content: &[u8],
    executable: bool,
) -> Result<Content, FakeError> {
    if source.kind() == SourceKind::Tree {
        return Err(FakeError::Script(format!(
            "`{}` is a tree URL: script a tree",
            source.display()
        )));
    }
    if executable {
        return Err(FakeError::Script(format!(
            "`{}` cannot be executable: `{}` URLs have no executable bit",
            source.display(),
            source.scheme()
        )));
    }
    Ok(Content::File(content.to_vec()))
}

/// The problem of a source whose kind upstream does not have.
const fn kind_mismatch(source: &Source) -> FetchProblem {
    match source.kind() {
        SourceKind::File => FetchProblem::TreeNotFile,
        SourceKind::Tree => FetchProblem::FileNotTree,
    }
}

/// The error of a content operation at a revision that the fake did not resolve.
fn not_resolved(source: &Source) -> FetchError {
    FetchError::new(
        source,
        FetchProblem::Usage("the revision was not resolved by this fetcher".to_owned()),
    )
}

/// The object at `path`, a file source's path, in `tree`, or its definite error.
fn file_in<'tree>(
    source: &Source,
    tree: &'tree Tree,
    path: &str,
) -> Result<&'tree FakeEntry, FetchError> {
    if let Some(entry) = tree.get(path) {
        return Ok(entry);
    }
    let directory = format!("{path}/");
    let problem = if tree.keys().any(|known| known.starts_with(&directory)) {
        FetchProblem::TreeNotFile
    } else {
        FetchProblem::PathNotInTree(path.to_owned())
    };
    Err(FetchError::new(source, problem))
}

/// The entries under `path`, a tree source's path, in `tree`, by path relative to
/// it, or its definite error.
fn tree_in(
    source: &Source,
    tree: &Tree,
    path: &str,
) -> Result<Tree, FetchError> {
    let entries = subtree(tree, path);
    if !entries.is_empty() || path.is_empty() {
        return Ok(entries);
    }
    let problem = if tree.contains_key(path.trim_end_matches('/')) {
        FetchProblem::FileNotTree
    } else {
        FetchProblem::PathNotInTree(path.to_owned())
    };
    Err(FetchError::new(source, problem))
}

/// A scripted change.
enum Change {
    /// Set a file's content and executable bit.
    File(Vec<u8>, bool),
    /// Replace a tree's entries.
    Tree(Vec<FakeEntry>),
    /// Remove the file or tree.
    Remove,
    /// Move the ref, or make a new version, with the content unchanged.
    Move,
}

impl FakeFetcher {
    /// A fake with no content.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock the state.
    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>, LockError> {
        kizz_threads::lock(&self.state, "the fake fetcher's state")
    }

    /// Apply `change` to the source `url`.
    fn script(
        &self,
        url: &str,
        change: &Change,
    ) -> Result<Revision, FakeError> {
        let source = Source::parse(url)?;
        self.state()?.change(&source, change)
    }

    /// Script the file `url` with `content`, not executable, and return the new
    /// revision: a new commit on a repository's ref, or a new version.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse or is a tree URL.
    pub fn set_file(
        &self,
        url: &str,
        content: impl Into<Vec<u8>>,
    ) -> Result<Revision, FakeError> {
        self.script(url, &Change::File(content.into(), false))
    }

    /// Script the executable file `url` with `content`, as
    /// [`FakeFetcher::set_file`] does. Only `github` and `git+` files have an
    /// executable bit; changing only the bit of a file makes a new commit whose
    /// object at the path differs, so a check answers "changed".
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse, is a tree URL, or is an `https`,
    /// `http` or `s3` URL, whose schemes have no executable bit.
    pub fn set_executable_file(
        &self,
        url: &str,
        content: impl Into<Vec<u8>>,
    ) -> Result<Revision, FakeError> {
        self.script(url, &Change::File(content.into(), true))
    }

    /// Script the tree `url` with `entries`, paths relative to the tree's root,
    /// replacing what was there, and return the new revision.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse or is an `https`, `http` or `s3`
    /// file URL.
    pub fn set_tree(
        &self,
        url: &str,
        entries: impl IntoIterator<Item = FakeEntry>,
    ) -> Result<Revision, FakeError> {
        self.script(url, &Change::Tree(entries.into_iter().collect()))
    }

    /// Remove the file or tree `url`: from its ref's tree in a new commit, or the
    /// whole object, which is then not found.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse.
    pub fn remove(
        &self,
        url: &str,
    ) -> Result<(), FakeError> {
        self.script(url, &Change::Remove).map(|_| ())
    }

    /// Move the ref of `url` to a new commit with the same tree, or give its object
    /// a new version with the same content, and return the new revision.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse, or names an object with no
    /// content.
    pub fn move_ref(
        &self,
        url: &str,
    ) -> Result<Revision, FakeError> {
        self.script(url, &Change::Move)
    }

    /// Delete the ref of the `github` or `git+` URL `url`, which is then a ref
    /// that does not exist.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse or is not in a repository.
    pub fn delete_ref(
        &self,
        url: &str,
    ) -> Result<(), FakeError> {
        let source = Source::parse(url)?;
        let Place::Repository { key, git_ref, .. } = place(&source) else {
            return Err(FakeError::Script(format!(
                "`{}` is not in a repository",
                source.display()
            )));
        };
        if let Some(repository) = self.state()?.repositories.get_mut(&key) {
            repository.refs.remove(&git_ref);
        }
        Ok(())
    }

    /// Make every operation on `url` fail with `problem` until the failures are
    /// cleared.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse.
    pub fn fail(
        &self,
        url: &str,
        problem: FetchProblem,
    ) -> Result<(), FakeError> {
        self.add_failure(url, None, problem, false)
    }

    /// Make the next operation on `url` fail with `problem`.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse.
    pub fn fail_once(
        &self,
        url: &str,
        problem: FetchProblem,
    ) -> Result<(), FakeError> {
        self.add_failure(url, None, problem, true)
    }

    /// Make every `operation` on `url` fail with `problem` until the failures are
    /// cleared.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse.
    pub fn fail_on(
        &self,
        url: &str,
        operation: Operation,
        problem: FetchProblem,
    ) -> Result<(), FakeError> {
        self.add_failure(url, Some(operation), problem, false)
    }

    /// Clear the scripted failures of `url`.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when `url` does not parse.
    pub fn clear_failures(
        &self,
        url: &str,
    ) -> Result<(), FakeError> {
        let source = Source::parse(url)?;
        self.state()?.failures.remove(source.canonical());
        Ok(())
    }

    /// Script a failure.
    fn add_failure(
        &self,
        url: &str,
        operation: Option<Operation>,
        problem: FetchProblem,
        once: bool,
    ) -> Result<(), FakeError> {
        let source = Source::parse(url)?;
        self.state()?
            .failures
            .entry(source.canonical().to_owned())
            .or_default()
            .push(Failure {
                operation,
                problem,
                once,
            });
        Ok(())
    }

    /// Every call received so far, in order.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when the state stays locked.
    pub fn calls(&self) -> Result<Vec<Call>, FakeError> {
        Ok(self.state()?.calls.clone())
    }

    /// Every call received so far, in order, emptying the log.
    ///
    /// # Errors
    ///
    /// [`FakeError`] when the state stays locked.
    pub fn take_calls(&self) -> Result<Vec<Call>, FakeError> {
        Ok(std::mem::take(&mut self.state()?.calls))
    }

    /// Lock the state for an operation on `source`, log the call, and fail as
    /// scripted, as cancelled, or for headers that the scheme does not take.
    fn begin(
        &self,
        operation: Operation,
        source: &Source,
        previous: Option<&Validator>,
        at: Option<&Resolved>,
        entry: Option<&Entry>,
        request: &Request,
    ) -> Result<std::sync::MutexGuard<'_, State>, FetchError> {
        let mut state = self
            .state()
            .map_err(|error| FetchError::new(source, FetchProblem::Local(error.to_string())))?;
        state.log(operation, source, previous, at, entry);
        if let Some(problem) = state.failure(operation, source) {
            return Err(FetchError::new(source, problem));
        }
        request.check_cancelled(source)?;
        if !matches!(source.scheme(), Scheme::Https | Scheme::Http) {
            request.refuse_headers(source)?;
        }
        Ok(state)
    }
}

/// Write `content` to `sink` in parts of at most [`CHUNK_SIZE`] bytes, checking
/// for cancellation before each.
fn stream(
    source: &Source,
    content: &[u8],
    request: &Request,
    sink: &mut dyn io::Write,
) -> Result<(), FetchError> {
    let mut rest = content;
    while !rest.is_empty() {
        request.check_cancelled(source)?;
        let (part, tail) = rest
            .split_at_checked(CHUNK_SIZE.min(rest.len()))
            .unwrap_or((rest, &[]));
        sink.write_all(part)
            .map_err(|error| sink_error(source, &error))?;
        rest = tail;
    }
    sink.flush().map_err(|error| sink_error(source, &error))
}

impl Fetcher for FakeFetcher {
    fn resolve(
        &self,
        source: &Source,
        previous: Option<&Validator>,
        request: &Request,
    ) -> Result<Resolution, FetchError> {
        let state = self.begin(Operation::Resolve, source, previous, None, None, request)?;
        let (current, object) = match place(source) {
            Place::Repository { key, git_ref, path } => {
                let (commit, tree) = state.commit(source, &key, &git_ref)?;
                let object = match source.kind() {
                    SourceKind::File => file_in(source, tree, &path)?.object(),
                    SourceKind::Tree => tree_object(&tree_in(source, tree, &path)?),
                };
                let validator = Validator::new([
                    (ValidatorKind::Commit, commit.clone()),
                    (ValidatorKind::Object, object.clone()),
                ]);
                (
                    Resolved {
                        validator,
                        revision: Some(Revision::new(commit)),
                    },
                    Some(object),
                )
            },
            Place::Object(url) => {
                let version = state.current_version(source, &url)?;
                (
                    Resolved {
                        validator: Validator::new([(object_kind(source), version.tag.clone())]),
                        revision: Some(Revision::new(version.tag.clone())),
                    },
                    None,
                )
            },
        };
        let Some(previous) = previous else {
            return Ok(Resolution::Changed(current));
        };
        if previous.matches(&current.validator) {
            return Ok(Resolution::Unchanged(None));
        }
        let same_object = object
            .is_some_and(|object| previous.get(ValidatorKind::Object) == Some(object.as_str()));
        Ok(if same_object {
            Resolution::Unchanged(Some(current))
        } else {
            Resolution::Changed(current)
        })
    }

    fn get(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<FileInfo, FetchError> {
        let (content, executable) = {
            let state = self.begin(Operation::Get, source, None, Some(at), None, request)?;
            if source.kind() == SourceKind::Tree {
                return Err(FetchError::new(
                    source,
                    FetchProblem::Usage("a tree has no content of its own: list it".to_owned()),
                ));
            }
            match place(source) {
                Place::Repository { key, path, .. } => {
                    let entry = file_in(source, state.tree_at(source, &key, at)?, &path)?;
                    if entry.kind != EntryKind::File {
                        return Err(FetchError::new(source, FetchProblem::NotAFile(path)));
                    }
                    (entry.content.clone(), entry.executable)
                },
                Place::Object(url) => {
                    match &state.version_at(source, &url, at)?.content {
                        Content::File(content) => (content.clone(), false),
                        Content::Tree(_) => {
                            return Err(FetchError::new(source, FetchProblem::TreeNotFile));
                        },
                    }
                },
            }
        };
        stream(source, &content, request, sink)?;
        Ok(FileInfo { executable })
    }

    fn list(
        &self,
        source: &Source,
        at: &Resolved,
        request: &Request,
    ) -> Result<Vec<Entry>, FetchError> {
        let state = self.begin(Operation::List, source, None, Some(at), None, request)?;
        if source.kind() == SourceKind::File {
            return Err(FetchError::new(
                source,
                FetchProblem::Usage("a file source has no entries".to_owned()),
            ));
        }
        match place(source) {
            Place::Repository { key, path, .. } => {
                Ok(listing(&tree_in(
                    source,
                    state.tree_at(source, &key, at)?,
                    &path,
                )?))
            },
            Place::Object(url) => {
                match &state.version_at(source, &url, at)?.content {
                    Content::Tree(tree) => Ok(listing(tree)),
                    Content::File(..) => Err(FetchError::new(source, FetchProblem::FileNotTree)),
                }
            },
        }
    }

    fn get_entry(
        &self,
        source: &Source,
        at: &Resolved,
        entry: &Entry,
        request: &Request,
        sink: &mut dyn io::Write,
    ) -> Result<(), FetchError> {
        let content = {
            let state = self.begin(
                Operation::GetEntry,
                source,
                None,
                Some(at),
                Some(entry),
                request,
            )?;
            let tree = match place(source) {
                Place::Repository { key, path, .. } => {
                    tree_in(source, state.tree_at(source, &key, at)?, &path)?
                },
                Place::Object(url) => {
                    match &state.version_at(source, &url, at)?.content {
                        Content::Tree(tree) => tree.clone(),
                        Content::File(..) => {
                            return Err(FetchError::new(source, FetchProblem::FileNotTree));
                        },
                    }
                },
            };
            let found = tree.get(&entry.path).ok_or_else(|| {
                FetchError::new(source, FetchProblem::PathNotInTree(entry.path.clone()))
            })?;
            if found.kind != EntryKind::File {
                return Err(FetchError::new(
                    source,
                    FetchProblem::NotAFile(entry.path.clone()),
                ));
            }
            found.content.clone()
        };
        stream(source, &content, request, sink)
    }
}
