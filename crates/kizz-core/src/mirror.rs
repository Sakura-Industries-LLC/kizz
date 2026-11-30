// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Mirroring a fetched tree into a destination directory, for `fetch()` with a tree
//! source: a `git+` or `s3` URL whose path ends in `/`.
//!
//! A mirror is planned in full, and the plan is checked, before anything is written,
//! on every call, whether or not upstream changed. The plan compares three things:
//! the upstream entries that pass `match` ([`TreeMatch`]), the destination record of
//! the directory in the fetch store, which names the files that earlier fetches wrote
//! and the directories they created, and the files actually in the directory. Each
//! file gets the action of the mirror table of `architecture.md`:
//!
//! | File in the destination | Recorded by an earlier fetch | No record |
//! | --- | --- | --- |
//! | Same content as upstream | Nothing to do | Adopt it into the record |
//! | In upstream, content differs | Overwrite (a warning when it was edited locally) | Overwrite |
//! | Not in upstream, or filtered out | Delete | Stop and complain |
//! | Recorded file is missing locally | Restore | n/a |
//!
//! The plan fails, and nothing at all is written or deleted, when a path that the
//! store gives (a tree entry, a recorded file or a recorded created directory)
//! breaks the entry path rules, when an entry that passes `match` is a symbolic
//! link or a submodule, when a file in the way is a directory that the fetch did
//! not create or that holds anything but the fetch's files, or when the mirror
//! would have to delete files that no fetch wrote; the message names every
//! offending path. Content is then fetched for the entries that pass `match` and
//! whose content the store does not hold, in one batch, and only for them: an entry
//! that `match` skips is never downloaded.
//!
//! Applying the plan deletes the files that no longer belong, removes the
//! directories the fetch created where upstream now has a file, replaces a symbolic
//! link or another file that is not regular at a path it writes (it never writes
//! through one), writes each file whose content or executable bit differs through
//! [`Files::write_stored`], which leaves a file that holds the content untouched,
//! removes every directory that a fetch created once it is empty (never the
//! destination itself), and then writes the destination record. The record is also
//! written before the first change and after a failed one, so it names every file
//! kizz wrote on disk; after an interrupted call it may also name files that the
//! call was about to write. Every deletion is a `write` access and a change, so the task
//! is the last writer of what it wrote or removed, and a pass that changed the
//! mirror does work.
//!
//! A vendored mirror, `fetch(..., vendor=True)`, keeps its record in the
//! `.kizz.vendor` file of its root ([`crate::vendor`]) instead: the fetch store's
//! destination record of the directory is neither read nor written, the file's
//! SHA-256 hashes tell whether a recorded file was edited locally, the directories
//! that hold its files count as created by the fetch, and the file is written after
//! the tree's files, through [`Files::write_stored`], only when its content changes.
//! `.kizz.vendor` is never mirrored, deleted or matched; a mirror without `vendor`
//! that finds one stops on it as on any file that no fetch wrote.
//!
//! Kizz's own temporary files, `.<name>.kizz-fetch.<pid>.<n>`, that a killed process
//! left in the directory are removed while the plan is made, before the check for
//! files that no fetch wrote; those of the running process are left alone.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use kizz_fetch::{Source, validate_entry_path};
use kizz_store::{
    ContentHashes, DestinationRecord, FileContent, RelativePath, Sha256Hash, SourceContent,
    SourceRecord, TreeEntry, TreeEntryKind,
};
use kizz_trace::AbsolutePath;
use regex::bytes::RegexSet;

use crate::{
    fetch::{FetchCache, FileCounts, LoadNotice},
    files::{Files, StoredFile, blake3_of_file, sha256_of_file},
    patterns::{PatternError, REGEX_PREFIX},
    vendor::{self, VENDOR_FILE, VendorList},
};

/// The characters that make a `match` pattern a glob.
const GLOB_CHARACTERS: [char; 4] = ['*', '?', '[', '{'];

/// The `match` patterns of a tree `fetch()`, matched against the path of each entry
/// relative to the fetched tree's root: a literal path, a glob, in which `*` and `?`
/// stay within one component and `**` crosses components, or a regular expression
/// after `re:`, which sees the relative path.
#[derive(Debug, Clone)]
pub struct TreeMatch {
    /// Whether every entry matches: `match` was omitted or `None`.
    everything: bool,
    /// The literal paths, normalized.
    paths: BTreeSet<PathBuf>,
    /// The globs.
    globs: GlobSet,
    /// The regular expressions.
    regexes: RegexSet,
}

/// A pattern with its `.` components and repeated separators removed.
fn normalized(pattern: &str) -> String {
    pattern
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect::<Vec<_>>()
        .join("/")
}

impl TreeMatch {
    /// The patterns of `match`: `None` matches everything.
    ///
    /// # Errors
    ///
    /// A message for an empty list, an absolute pattern or one that starts with
    /// `~/`, and the [`PatternError`] of a malformed glob or regular expression.
    pub fn new(patterns: Option<&[String]>) -> Result<Self, String> {
        let Some(patterns) = patterns else {
            return Ok(Self {
                everything: true,
                paths: BTreeSet::new(),
                globs: GlobSet::empty(),
                regexes: RegexSet::empty(),
            });
        };
        if patterns.is_empty() {
            return Err(
                "`match` is an empty list, which would match nothing; omit `match`, or give it \
                 None, to take every file of the tree"
                    .to_owned(),
            );
        }
        let mut paths = BTreeSet::new();
        let mut globs = GlobSetBuilder::new();
        let mut regexes = Vec::new();
        for pattern in patterns {
            if let Some(regex) = pattern.strip_prefix(REGEX_PREFIX) {
                regex::bytes::Regex::new(regex).map_err(|error| {
                    PatternError::Regex {
                        pattern: pattern.clone(),
                        message: error.to_string(),
                    }
                    .to_string()
                })?;
                regexes.push(regex.to_owned());
                continue;
            }
            if pattern.starts_with('/') || pattern.starts_with("~/") {
                return Err(format!(
                    "the `match` pattern {pattern:?} is not relative; `match` patterns are \
                     relative to the root of the fetched tree, such as \"docs/**/*.md\""
                ));
            }
            let rest = normalized(pattern);
            if rest.contains(GLOB_CHARACTERS) {
                let glob = GlobBuilder::new(&rest)
                    .literal_separator(true)
                    .backslash_escape(true)
                    .build()
                    .map_err(|error| {
                        PatternError::Glob {
                            pattern: pattern.clone(),
                            message: error.kind().to_string(),
                        }
                        .to_string()
                    })?;
                globs.add(glob);
            } else {
                paths.insert(PathBuf::from(rest));
            }
        }
        let globs = globs.build().map_err(|error| {
            PatternError::Glob {
                pattern: error.glob().unwrap_or_default().to_owned(),
                message: error.kind().to_string(),
            }
            .to_string()
        })?;
        let regexes = RegexSet::new(&regexes).map_err(|error| {
            PatternError::Regex {
                pattern: regexes
                    .iter()
                    .map(|regex| format!("{REGEX_PREFIX}{regex}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                message: error.to_string(),
            }
            .to_string()
        })?;
        Ok(Self {
            everything: false,
            paths,
            globs,
            regexes,
        })
    }

    /// Whether `path`, relative to the tree's root, passes `match`.
    #[must_use]
    pub fn matches(
        &self,
        path: &Path,
    ) -> bool {
        self.everything
            || self.paths.contains(path)
            || self.globs.is_match(path)
            || self.regexes.is_match(path.to_string_lossy().as_bytes())
    }
}

/// What a path in the destination directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Local {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link, or anything else that is not a regular file or a directory.
    Other,
}

/// The name of the target and whether the process that wrote it is this one, when
/// `name` is exactly the name of kizz's temporary file of a write,
/// `.<name>.kizz-fetch.<pid>.<n>`, with a name that is not empty and a process ID
/// and a number of decimal digits.
fn temporary_of(name: &OsStr) -> Option<(&str, bool)> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let rest = name.to_str()?.strip_prefix('.')?;
    let (rest, number) = rest.rsplit_once('.')?;
    let (rest, pid) = rest.rsplit_once('.')?;
    let target = rest.strip_suffix(".kizz-fetch")?;
    (digits(number) && digits(pid) && !target.is_empty())
        .then(|| (target, pid == std::process::id().to_string()))
}

/// What is under a mirror's directory.
#[derive(Debug, Default)]
struct Walked {
    /// Every path under it, relative to it, with what it is, except kizz's own
    /// temporary files.
    local: BTreeMap<PathBuf, Local>,
    /// Kizz's temporary files that another process left, relative to it.
    stale: Vec<PathBuf>,
}

/// Every path under `root`, relative to it, with what it is, without following
/// symbolic links; empty when `root` is missing. Kizz's temporary files are kept
/// apart: those of another process as stale, and those of this process, a write
/// in progress, not at all.
fn walk(root: &Path) -> io::Result<Walked> {
    let mut found = Walked::default();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let entries = match fs::read_dir(root.join(&relative)) {
            Ok(entries) => entries,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && relative.as_os_str().is_empty() =>
            {
                return Ok(found);
            },
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let path = relative.join(&name);
            let kind = entry.file_type()?;
            let local = if kind.is_dir() {
                pending.push(path.clone());
                Local::Directory
            } else if kind.is_file() {
                if let Some((_, ours)) = temporary_of(&name) {
                    if !ours {
                        found.stale.push(path);
                    }
                    continue;
                }
                Local::File
            } else {
                Local::Other
            };
            found.local.insert(path, local);
        }
    }
    Ok(found)
}

/// Remove `path`, kizz's temporary file that another process left; one that is
/// already gone is fine.
fn remove_temporary(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(format!(
                "cannot remove {}, a temporary file that an interrupted kizz left: {error}",
                path.display()
            ))
        },
        _ => Ok(()),
    }
}

/// Remove the temporary files of kizz that another process left beside the
/// single-file destination `path`: those whose name is exactly
/// `.<name>.kizz-fetch.<pid>.<n>` for the name of `path`.
///
/// # Errors
///
/// A message when the directory cannot be read or a file cannot be removed.
pub(crate) fn remove_temporaries_beside(path: &AbsolutePath) -> Result<(), String> {
    let (Some(parent), Some(name)) = (path.as_path().parent(), path.as_path().file_name()) else {
        return Ok(());
    };
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        },
        Err(error) => return Err(format!("cannot read {}: {error}", parent.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read {}: {error}", parent.display()))?;
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let entry_name = entry.file_name();
        if temporary_of(&entry_name)
            .is_some_and(|(target, ours)| !ours && OsStr::new(target) == name)
        {
            remove_temporary(&entry.path())?;
        }
    }
    Ok(())
}

/// What the record of a mirror says of one of its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    /// Both hashes, from the destination record of the fetch store.
    Hashes(ContentHashes),
    /// The SHA-256 hash, from `.kizz.vendor`.
    Sha256(Sha256Hash),
}

impl Recorded {
    /// The SHA-256 hash.
    const fn sha256(self) -> Sha256Hash {
        match self {
            Self::Hashes(hashes) => hashes.sha256,
            Self::Sha256(hash) => hash,
        }
    }

    /// Both hashes, which the destination record holds.
    const fn hashes(self) -> Option<ContentHashes> {
        match self {
            Self::Hashes(hashes) => Some(hashes),
            Self::Sha256(_) => None,
        }
    }

    /// Whether the file at `path`, which the record holds as this, was edited
    /// locally and differs from `upstream` too: its content has neither hash.
    fn edited(
        self,
        path: &Path,
        upstream: &ContentHashes,
    ) -> io::Result<bool> {
        Ok(match self {
            Self::Hashes(written) => {
                let now = blake3_of_file(path)?;
                now != written.blake3.0 && now != upstream.blake3.0
            },
            Self::Sha256(written) => {
                let now = sha256_of_file(path)?;
                now != written.0 && now != upstream.sha256.0
            },
        })
    }
}

/// The record of a mirror before a call: its files and the directories that its
/// fetches created, relative to its directory; empty without a record.
#[derive(Debug, Default)]
struct Previous {
    /// The recorded files.
    files: BTreeMap<PathBuf, Recorded>,
    /// The directories that the fetch created; the empty path is the mirror's own.
    created: BTreeSet<PathBuf>,
}

impl Previous {
    /// The record that the destination record `record` of the fetch store holds.
    fn of_record(record: DestinationRecord) -> Self {
        Self {
            files: record
                .files
                .into_iter()
                .map(|(path, hashes)| (path.0, Recorded::Hashes(hashes)))
                .collect(),
            created: record.created_dirs.into_iter().map(|dir| dir.0).collect(),
        }
    }

    /// The record that `.kizz.vendor` holds as `list`: its files, and every
    /// directory that holds one of them, which a vendored mirror counts as created
    /// by the fetch, since the file names no directory.
    fn of_vendor(list: VendorList) -> Self {
        let files: BTreeMap<PathBuf, Recorded> = list
            .into_iter()
            .map(|(path, hash)| (PathBuf::from(path), Recorded::Sha256(hash)))
            .collect();
        let created = files
            .keys()
            .flat_map(|path| path.ancestors().skip(1))
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .collect();
        Self { files, created }
    }
}

/// A file that the mirror holds once the plan is applied.
#[derive(Debug, Clone)]
struct Wanted {
    /// The hashes of its content.
    hashes: ContentHashes,
    /// Its size in bytes.
    size: u64,
    /// Whether it is executable.
    executable: bool,
    /// Whether the path holds a symbolic link or another file that is not regular,
    /// which is removed before the file is written, so the write never goes through
    /// a link out of the mirror.
    replace: bool,
    /// Whether it was edited locally since it was fetched and changed upstream too,
    /// so writing it overwrites the edit.
    edited: bool,
}

/// The checked plan of one mirror, which [`Plan::apply`] carries out.
#[derive(Debug)]
pub(crate) struct Plan {
    /// The destination directory.
    dir: AbsolutePath,
    /// The files the mirror holds afterwards, by their paths relative to `dir`.
    wanted: BTreeMap<PathBuf, Wanted>,
    /// The files to delete, relative to `dir`.
    deleted: Vec<PathBuf>,
    /// The directories that the fetch created and that upstream turned into files,
    /// relative to `dir`, deepest first: removed once their files are deleted.
    cleared: Vec<PathBuf>,
    /// The directories that the fetch created, by earlier calls or by this one,
    /// relative to `dir`; the empty path is `dir` itself.
    created: BTreeSet<PathBuf>,
    /// The files of the mirror's record before this call, with their hashes.
    recorded: BTreeMap<PathBuf, Recorded>,
    /// Whether the mirror is vendored: its record is `.kizz.vendor`.
    vendored: bool,
}

/// The name of a tree entry kind, for messages.
const fn kind_name(kind: TreeEntryKind) -> &'static str {
    match kind {
        TreeEntryKind::File => "file",
        TreeEntryKind::SymbolicLink => "symbolic link",
        TreeEntryKind::Submodule => "submodule",
    }
}

/// The paths of `paths`, joined for a message.
fn listed<'p>(paths: impl IntoIterator<Item = &'p PathBuf>) -> String {
    paths
        .into_iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why `path`, a path that the store gave for a mirror, breaks the rules of a
/// listed tree entry path, if it does: the entry path rules, and no `.` component.
pub(crate) fn path_problem(path: &Path) -> Option<String> {
    let Some(text) = path.to_str() else {
        return Some("it is not valid UTF-8".to_owned());
    };
    if let Err(error) = validate_entry_path(text) {
        return Some(error.problem.to_string());
    }
    if text.split('/').any(|segment| segment == ".") {
        return Some("it has a `.` component".to_owned());
    }
    None
}

/// Check every path that the store gives for the mirror of `source`, shown as
/// `shown`, into `dir` by the rules of a listed entry path: the paths of the tree's
/// `entries`, which may be served without a new listing, and the recorded files
/// and created directories (other than `dir` itself) of the destination record
/// `previous`. A damaged store therefore cannot make the mirror write or remove
/// anything outside `dir`.
///
/// # Errors
///
/// A message that names every rejected path.
fn check_stored_paths(
    shown: &str,
    dir: &AbsolutePath,
    entries: &BTreeMap<RelativePath, TreeEntry>,
    previous: Option<&DestinationRecord>,
) -> Result<(), String> {
    let mut rejected = Vec::new();
    let mut check = |what: &str, path: &Path| {
        if let Some(problem) = path_problem(path) {
            rejected.push(format!(
                "{what} {:?} ({problem})",
                path.display().to_string()
            ));
        }
    };
    for path in entries.keys() {
        check("the tree entry", path.as_path());
    }
    if let Some(record) = previous {
        for path in record.files.keys() {
            check("the recorded file", path.as_path());
        }
        for path in &record.created_dirs {
            if !path.as_path().as_os_str().is_empty() {
                check("the recorded created directory", path.as_path());
            }
        }
    }
    if rejected.is_empty() {
        return Ok(());
    }
    Err(format!(
        "mirroring `{shown}` into {dir} stopped before any change, because the fetch store \
         names paths that are rejected: {}; a path in a mirror is relative, with no `.` or `..` \
         component, no empty segment, and no NUL, newline or backslash",
        rejected.join(", ")
    ))
}

/// Check what is in the destination `dir`, `local`, against the entries that the
/// mirror writes, `selected`, and the files that earlier fetches wrote and the
/// directories they created, `previous`: every file that the mirror would delete
/// must be recorded, and a file that it writes may be a directory only when the
/// fetch created that directory and it holds nothing but recorded files and
/// directories the fetch created. Returns those directories and every directory
/// inside them, deepest first, to remove once their files are deleted.
///
/// # Errors
///
/// A message for `source`, shown as `shown`, that names every offending path.
fn check_destination(
    shown: &str,
    dir: &AbsolutePath,
    selected: &BTreeMap<&PathBuf, &TreeEntry>,
    local: &BTreeMap<PathBuf, Local>,
    previous: &Previous,
    vendored: bool,
) -> Result<Vec<PathBuf>, String> {
    let recorded_file = |path: &Path| previous.files.contains_key(path);
    let created_dir = |path: &Path| previous.created.contains(path);
    let mut cleared = Vec::new();
    let mut in_the_way = Vec::new();
    for path in selected.keys().copied() {
        if local.get(path) != Some(&Local::Directory) {
            continue;
        }
        let inside: Vec<(&PathBuf, &Local)> = local
            .iter()
            .filter(|(inner, _)| inner.starts_with(path) && *inner != path)
            .collect();
        let removable = created_dir(path)
            && inside.iter().all(|(inner, kind)| {
                if **kind == Local::Directory {
                    created_dir(inner)
                } else {
                    recorded_file(inner)
                }
            });
        if removable {
            cleared.push(path.clone());
            cleared.extend(
                inside
                    .into_iter()
                    .filter(|(_, kind)| **kind == Local::Directory)
                    .map(|(inner, _)| inner.clone()),
            );
        } else {
            in_the_way.push(path);
        }
    }
    if !in_the_way.is_empty() {
        return Err(format!(
            "mirroring `{shown}` into {dir} would write files where directories are that the \
             fetch did not create, or that hold files that no fetch wrote: {}; remove them",
            listed(in_the_way)
        ));
    }
    let untracked: Vec<&PathBuf> = local
        .iter()
        .filter(|(path, kind)| {
            **kind != Local::Directory && !selected.contains_key(path) && !recorded_file(path)
        })
        .map(|(path, _)| path)
        .collect();
    if !untracked.is_empty() {
        let hint = if !vendored && untracked.iter().any(|path| *path == Path::new(VENDOR_FILE)) {
            format!(
                "; `{VENDOR_FILE}` is the record of a vendored mirror, so if this directory is \
                 one, give this fetch() `vendor=True`"
            )
        } else {
            String::new()
        };
        return Err(format!(
            "mirroring `{shown}` into {dir} would delete files that no fetch wrote there: {}; \
             move or remove them, because a mirrored directory holds only the mirror's files{hint}",
            listed(untracked)
        ));
    }
    cleared.sort_by_key(|path| Reverse(path.components().count()));
    Ok(cleared)
}

/// The record of the mirror into `dir` of the tree whose `entries` the store holds,
/// shown as `shown`: `.kizz.vendor` for a `vendored` mirror, and otherwise the
/// destination record of the fetch store, whose paths are checked with the
/// entries' ([`check_stored_paths`]); the store's record of a vendored mirror is
/// never read. An upstream file named `.kizz.vendor` at the tree's root is an
/// error.
///
/// # Errors
///
/// A message for a rejected path, an upstream `.kizz.vendor`, a malformed
/// `.kizz.vendor`, or a store that cannot be read.
fn previous_record(
    fetch: &FetchCache<'_>,
    shown: &str,
    dir: &AbsolutePath,
    entries: &BTreeMap<RelativePath, TreeEntry>,
    vendored: bool,
) -> Result<Previous, String> {
    let previous = if vendored {
        check_stored_paths(shown, dir, entries, None)?;
        vendor::read(dir.as_path())?.map(Previous::of_vendor)
    } else {
        let record = fetch
            .destination(dir.as_path())
            .map_err(|error| error.to_string())?;
        check_stored_paths(shown, dir, entries, record.as_ref())?;
        record.map(Previous::of_record)
    };
    if entries.contains_key(&RelativePath::new(VENDOR_FILE)) {
        return Err(format!(
            "`{shown}` has a file named `{VENDOR_FILE}` at its root, which kizz never mirrors, \
             because that name is the record of a vendored mirror; rename or remove it upstream, \
             or mirror a subdirectory of the tree"
        ));
    }
    Ok(previous.unwrap_or_default())
}

/// Plan the mirror of the tree `source`, whose record the store now holds as
/// `record`, into `dir`, with the entries that pass `matcher`, and check the plan;
/// a `vendored` mirror's record is its `.kizz.vendor`. Kizz's temporary files that
/// another process left in `dir` are removed first. The content of every entry
/// that passes and is not stored is fetched, in one batch, once the rest of the
/// plan is known to be acceptable.
///
/// # Errors
///
/// A message that names every offending path when the plan cannot be carried out,
/// or the failure of the fetch of the content; nothing was written then.
pub(crate) fn plan(
    fetch: &FetchCache<'_>,
    source: &Source,
    dir: &AbsolutePath,
    record: &SourceRecord,
    matcher: &TreeMatch,
    vendored: bool,
) -> Result<Plan, String> {
    let shown = source.display();
    let SourceContent::Tree { entries } = &record.content else {
        return Err(format!(
            "`{shown}`: upstream has a file here, not a tree: remove the trailing `/` from the \
             URL to fetch the file"
        ));
    };
    let previous = previous_record(fetch, shown, dir, entries, vendored)?;
    let selected: BTreeMap<&PathBuf, &TreeEntry> = entries
        .iter()
        .filter(|(path, _)| matcher.matches(path.as_path()))
        .map(|(path, entry)| (&path.0, entry))
        .collect();
    let unsupported: Vec<String> = selected
        .iter()
        .filter(|(_, entry)| entry.kind != TreeEntryKind::File)
        .map(|(path, entry)| format!("`{}` is a {}", path.display(), kind_name(entry.kind)))
        .collect();
    if !unsupported.is_empty() {
        return Err(format!(
            "`{shown}`: kizz mirrors only files, and entries that pass `match` are not: {}; \
             leave them out with `match`",
            unsupported.join(", ")
        ));
    }
    let Walked { mut local, stale } =
        walk(dir.as_path()).map_err(|error| format!("cannot read {dir}: {error}"))?;
    for path in &stale {
        remove_temporary(&dir.as_path().join(path))?;
    }
    if vendored {
        local.remove(Path::new(VENDOR_FILE));
    }
    let cleared = check_destination(shown, dir, &selected, &local, &previous, vendored)?;
    let paths: Vec<RelativePath> = selected
        .keys()
        .map(|path| RelativePath::new(*path))
        .collect();
    let fetched = if paths.is_empty() {
        record.clone()
    } else {
        fetch
            .fetch_entries(source, &paths)
            .map_err(|error| error.to_string())?
    };
    let SourceContent::Tree { entries: fetched } = fetched.content else {
        return Err(format!(
            "`{shown}`: the store holds no entry list of this tree"
        ));
    };
    let mut wanted = BTreeMap::new();
    for path in selected.keys() {
        let entry = fetched.get(&RelativePath::new(*path));
        let Some((hashes, size, executable)) =
            entry.and_then(|entry| Some((entry.stored?, entry.size?, entry.executable)))
        else {
            return Err(format!(
                "`{shown}`: the content of the tree entry `{}` is not stored",
                path.display()
            ));
        };
        let kind = local.get(*path).copied();
        let edited = match (previous.files.get(*path), kind) {
            (Some(written), Some(Local::File)) => {
                let path = dir.as_path().join(path);
                written
                    .edited(&path, &hashes)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?
            },
            _ => false,
        };
        wanted.insert((*path).clone(), Wanted {
            hashes,
            size,
            executable,
            replace: kind == Some(Local::Other),
            edited,
        });
    }
    let Previous {
        files: recorded,
        created,
    } = previous;
    let created = created_dirs(dir, created, &wanted, &local);
    let deleted = local
        .into_iter()
        .filter(|(path, kind)| *kind != Local::Directory && !wanted.contains_key(path))
        .map(|(path, _)| path)
        .collect();
    Ok(Plan {
        dir: dir.clone(),
        wanted,
        deleted,
        cleared,
        created,
        recorded,
        vendored,
    })
}

/// The directories that the fetch created, relative to `dir`: those of the
/// mirror's record, `previous`, `dir` itself when it is missing, and every
/// parent directory of a `wanted` file that is not a directory in `local` now, which
/// the plan's writes create.
fn created_dirs(
    dir: &AbsolutePath,
    previous: BTreeSet<PathBuf>,
    wanted: &BTreeMap<PathBuf, Wanted>,
    local: &BTreeMap<PathBuf, Local>,
) -> BTreeSet<PathBuf> {
    let mut created = previous;
    if fs::symlink_metadata(dir.as_path()).is_err() {
        created.insert(PathBuf::new());
    }
    for path in wanted.keys() {
        for ancestor in path.ancestors().skip(1) {
            if !ancestor.as_os_str().is_empty() && local.get(ancestor) != Some(&Local::Directory) {
                created.insert(ancestor.to_path_buf());
            }
        }
    }
    created
}

/// The destination record of a mirror of the source whose canonical URL is
/// `source`, with `files` and the created directories `created`.
fn destination_record<'p>(
    source: &str,
    files: impl IntoIterator<Item = (&'p PathBuf, ContentHashes)>,
    created: impl IntoIterator<Item = &'p PathBuf>,
) -> DestinationRecord {
    DestinationRecord {
        source: source.to_owned(),
        files: files
            .into_iter()
            .map(|(path, hashes)| (RelativePath::new(path), hashes))
            .collect(),
        created_dirs: created.into_iter().map(RelativePath::new).collect(),
    }
}

impl Plan {
    /// The relative paths of the files that the mirror holds, sorted in byte order.
    pub(crate) fn files(&self) -> Vec<String> {
        let mut files: Vec<String> = self
            .wanted
            .keys()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        files.sort();
        files
    }

    /// Carry out the plan through `files`, take each file's content from the store
    /// of `fetch`, warn of each overwritten local edit as the call at `site` of
    /// `source`, and write the mirror's record: the destination record, or
    /// `.kizz.vendor` for a vendored mirror. Returns whether a file was created,
    /// changed or removed, `.kizz.vendor` included, and how many of the tree's
    /// files were written, removed and adopted.
    ///
    /// The destination record names every file that kizz wrote on disk and every
    /// directory it created. Before the first change it is written by
    /// [`Plan::ahead_record`]: the files of the previous record with their recorded
    /// hashes, the new paths with their upstream hashes, and every planned created
    /// directory, so that a failure of the last record write, or a process death
    /// part way, leaves no file kizz wrote unrecorded and no false "edited locally"
    /// warning for a file that was not edited. When a change fails, the record is
    /// written as the disk now is: the files written so far with their new hashes,
    /// the recorded files not reached with their old ones, the deleted files
    /// dropped, and every created directory that exists. The next build therefore
    /// neither calls a file that kizz wrote untracked nor leaks a directory that it
    /// created.
    ///
    /// `.kizz.vendor` is written only after the tree's files, and only when its
    /// content changes; when a change fails, it is written as the disk now is, as
    /// the destination record would be, if the directory exists.
    ///
    /// # Errors
    ///
    /// A message for a file operation or a store operation that failed.
    pub(crate) fn apply(
        mut self,
        files: &mut Files<'_>,
        fetch: &FetchCache<'_>,
        source: &Source,
        site: &str,
    ) -> Result<Applied, String> {
        let canonical = source.canonical().to_owned();
        if !self.vendored {
            self.put(fetch, &self.ahead_record(&canonical))?;
        }
        let mut held = self.recorded.clone();
        match self.carry_out(files, fetch, source, site, &mut held) {
            Ok(applied) => {
                if self.vendored {
                    let written = self.write_vendor(
                        files,
                        self.wanted
                            .iter()
                            .map(|(path, wanted)| (path, wanted.hashes.sha256)),
                    )?;
                    return Ok(Applied {
                        changed: applied.changed || written,
                        ..applied
                    });
                }
                self.put(
                    fetch,
                    &destination_record(
                        &canonical,
                        self.wanted
                            .iter()
                            .map(|(path, wanted)| (path, wanted.hashes)),
                        &self.created,
                    ),
                )?;
                Ok(applied)
            },
            Err(error) => {
                let (stored, what) = if self.vendored {
                    let stored = if fs::symlink_metadata(self.dir.as_path())
                        .is_ok_and(|metadata| metadata.is_dir())
                    {
                        self.write_vendor(
                            files,
                            held.iter()
                                .map(|(path, recorded)| (path, recorded.sha256())),
                        )
                        .map(|_| ())
                    } else {
                        Ok(())
                    };
                    (stored, VENDOR_FILE)
                } else {
                    let existing: Vec<&PathBuf> = self
                        .created
                        .iter()
                        .filter(|relative| {
                            fs::symlink_metadata(self.dir.as_path().join(relative))
                                .is_ok_and(|metadata| metadata.is_dir())
                        })
                        .collect();
                    let record = destination_record(
                        &canonical,
                        held.iter()
                            .filter_map(|(path, recorded)| Some((path, recorded.hashes()?))),
                        existing,
                    );
                    (self.put(fetch, &record), "the destination record")
                };
                match stored {
                    Ok(()) => Err(error),
                    Err(stored) => {
                        Err(format!(
                            "{error}; {what} could not be updated either: {stored}"
                        ))
                    },
                }
            },
        }
    }

    /// Write `.kizz.vendor` in the plan's directory, listing `listed`, through
    /// `files`, unless it already holds that content. Returns whether it changed.
    fn write_vendor<'p>(
        &self,
        files: &mut Files<'_>,
        listed: impl IntoIterator<Item = (&'p PathBuf, Sha256Hash)>,
    ) -> Result<bool, String> {
        let list: VendorList = listed
            .into_iter()
            .map(|(path, hash)| (path.to_string_lossy().into_owned(), hash))
            .collect();
        let text = vendor::render(&list).into_bytes();
        let stored = StoredFile {
            size: u64::try_from(text.len()).unwrap_or(u64::MAX),
            blake3: *blake3::hash(&text).as_bytes(),
            executable: false,
        };
        files
            .write_stored(&self.dir.join(VENDOR_FILE), &stored, move || {
                Ok::<_, io::Error>(io::Cursor::new(text))
            })
            .map_err(|error| error.to_string())
    }

    /// The destination record written before the first change of the plan, for the
    /// source whose canonical URL is `canonical`: every file of the previous record
    /// with its recorded hash, which it keeps until it is overwritten (the plan's
    /// deletions included), every wanted path that the previous record does not hold
    /// with its upstream hash, and every directory the plan holds as created.
    fn ahead_record(
        &self,
        canonical: &str,
    ) -> DestinationRecord {
        let mut ahead: BTreeMap<PathBuf, ContentHashes> = self
            .recorded
            .iter()
            .filter_map(|(path, recorded)| Some((path.clone(), recorded.hashes()?)))
            .collect();
        for (path, wanted) in &self.wanted {
            ahead.entry(path.clone()).or_insert(wanted.hashes);
        }
        destination_record(
            canonical,
            ahead.iter().map(|(path, hashes)| (path, *hashes)),
            &self.created,
        )
    }

    /// Store `record` as the destination record of the plan's directory.
    fn put(
        &self,
        fetch: &FetchCache<'_>,
        record: &DestinationRecord,
    ) -> Result<(), String> {
        fetch
            .put_destination(self.dir.as_path(), record)
            .map_err(|error| error.to_string())
    }

    /// Carry out the changes of the plan, as [`Plan::apply`] describes, keeping in
    /// `held` the files that kizz wrote and that are on disk, with their hashes.
    fn carry_out(
        &mut self,
        files: &mut Files<'_>,
        fetch: &FetchCache<'_>,
        source: &Source,
        site: &str,
        held: &mut BTreeMap<PathBuf, Recorded>,
    ) -> Result<Applied, String> {
        let dir = self.dir.clone();
        let mut changed = false;
        let mut counts = FileCounts::default();
        for path in &self.deleted {
            if files
                .remove_file(&dir.join(path))
                .map_err(|error| error.to_string())?
            {
                changed = true;
                counts.removed = counts.removed.saturating_add(1);
            }
            held.remove(path);
        }
        for relative in &self.cleared {
            if files
                .remove_empty_dir(&dir.join(relative))
                .map_err(|error| error.to_string())?
            {
                changed = true;
                self.created.remove(relative);
            }
        }
        for (path, wanted) in &self.wanted {
            if wanted.replace {
                changed |= files
                    .remove_file(&dir.join(path))
                    .map_err(|error| error.to_string())?;
                held.remove(path);
            }
        }
        files
            .create_dir_all(&dir)
            .map_err(|error| error.to_string())?;
        for (path, wanted) in &self.wanted {
            let target = dir.join(path);
            if wanted.edited {
                fetch
                    .notify(LoadNotice::Overwritten {
                        site: site.to_owned(),
                        url: source.display().to_owned(),
                        path: target.to_string(),
                    })
                    .map_err(|error| error.to_string())?;
            }
            let content = FileContent {
                hashes: wanted.hashes,
                size: wanted.size,
                executable: wanted.executable,
            };
            let stored = StoredFile {
                size: wanted.size,
                blake3: wanted.hashes.blake3.0,
                executable: wanted.executable,
            };
            let wrote = files
                .write_stored(&target, &stored, || {
                    fetch.open_file(&content).map_err(io::Error::other)
                })
                .map_err(|error| error.to_string())?;
            if wrote || wanted.replace {
                counts.written = counts.written.saturating_add(1);
            } else if !self.recorded.contains_key(path) {
                counts.adopted = counts.adopted.saturating_add(1);
            }
            changed |= wrote;
            held.insert(path.clone(), Recorded::Hashes(wanted.hashes));
        }
        let created: Vec<PathBuf> = self.created.iter().rev().cloned().collect();
        for relative in created {
            if relative.as_os_str().is_empty() {
                continue;
            }
            let path = dir.join(&relative);
            if files
                .remove_empty_dir(&path)
                .map_err(|error| error.to_string())?
            {
                changed = true;
                self.created.remove(&relative);
            } else if fs::symlink_metadata(path.as_path()).is_err() {
                self.created.remove(&relative);
            }
        }
        Ok(Applied { changed, counts })
    }
}

/// What carrying out a mirror plan did: whether it changed a file or a directory,
/// `.kizz.vendor` included, and how many of the tree's files it wrote, removed and
/// adopted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    /// Whether a file or a directory was created, changed or removed.
    pub(crate) changed: bool,
    /// The tree's files written, removed and adopted.
    pub(crate) counts: FileCounts,
}

/// The relative paths of the files under `dir` that pass `matcher`, sorted, for a
/// mirror that is used as it is; empty when `dir` is missing. Kizz's temporary
/// files and `.kizz.vendor` in the root are not among them.
///
/// # Errors
///
/// A message when `dir` cannot be read.
pub(crate) fn local_files(
    dir: &AbsolutePath,
    matcher: &TreeMatch,
) -> Result<Vec<String>, String> {
    let mut files: Vec<String> = walk(dir.as_path())
        .map_err(|error| format!("cannot read {dir}: {error}"))?
        .local
        .into_iter()
        .filter(|(path, kind)| {
            *kind != Local::Directory && path != Path::new(VENDOR_FILE) && matcher.matches(path)
        })
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect();
    files.sort();
    Ok(files)
}

/// A vendored mirror checked against its `.kizz.vendor` without upstream, as an
/// offline build checks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Verified {
    /// The files that `.kizz.vendor` lists, by their paths relative to the
    /// directory, in byte order.
    pub(crate) files: Vec<String>,
    /// Each file that does not match, by its absolute path, with what is wrong.
    pub(crate) mismatches: Vec<(String, &'static str)>,
}

/// Check the vendored mirror `dir` against its `.kizz.vendor`, reading only: a
/// listed file that is missing, is not a regular file, or whose SHA-256 hash
/// differs, and a file that the list does not name, are mismatches. `None` when
/// `dir` has no `.kizz.vendor`. Kizz's temporary files are left alone and are
/// not mismatches.
///
/// # Errors
///
/// A message when `.kizz.vendor` is malformed, or a file cannot be read.
pub(crate) fn verify_vendored(dir: &AbsolutePath) -> Result<Option<Verified>, String> {
    let Some(list) = vendor::read(dir.as_path())? else {
        return Ok(None);
    };
    let mut local = walk(dir.as_path())
        .map_err(|error| format!("cannot read {dir}: {error}"))?
        .local;
    local.remove(Path::new(VENDOR_FILE));
    let mut mismatches = Vec::new();
    for (path, hash) in &list {
        let absolute = dir.as_path().join(path);
        let problem = match local.remove(Path::new(path)) {
            None => Some("it is missing"),
            Some(Local::File) => {
                let now = sha256_of_file(&absolute)
                    .map_err(|error| format!("cannot read {}: {error}", absolute.display()))?;
                (now != hash.0).then_some("its content differs from its hash in `.kizz.vendor`")
            },
            Some(_) => Some("it is not a regular file"),
        };
        if let Some(problem) = problem {
            mismatches.push((absolute.display().to_string(), problem));
        }
    }
    for (path, kind) in local {
        if kind != Local::Directory {
            mismatches.push((
                dir.as_path().join(path).display().to_string(),
                "`.kizz.vendor` does not list it",
            ));
        }
    }
    Ok(Some(Verified {
        files: list.into_keys().collect(),
        mismatches,
    }))
}

/// Unit tests for the destination record written before the first change, and
/// for the names of kizz's temporary files.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::OsStr,
        path::PathBuf,
    };

    use kizz_store::{ContentHash, ContentHashes, RelativePath, Sha256Hash};
    use kizz_trace::AbsolutePath;

    use super::{Plan, Recorded, Wanted, temporary_of};

    /// Hashes that stand for the content `byte`.
    const fn hashes(byte: u8) -> ContentHashes {
        ContentHashes {
            blake3: ContentHash([byte; 32]),
            sha256: Sha256Hash([byte; 32]),
        }
    }

    /// A wanted file with the content `byte`.
    const fn wanted(byte: u8) -> Wanted {
        Wanted {
            hashes: hashes(byte),
            size: 1,
            executable: false,
            replace: false,
            edited: false,
        }
    }

    /// The record written before the first change keeps the recorded hash of a
    /// recorded path that the plan overwrites (`over.md`, recorded 1, upstream 2)
    /// and of one it leaves alone (`same.md`), gives a new path its upstream hash
    /// (`new.md`), keeps a recorded path the plan deletes (`gone.md`), and lists
    /// every planned created directory; the source is the canonical URL.
    #[test]
    fn the_record_ahead_keeps_recorded_hashes() {
        let path = PathBuf::from;
        let plan = Plan {
            dir: AbsolutePath::new("/m").unwrap(),
            wanted: BTreeMap::from([
                (path("over.md"), wanted(2)),
                (path("same.md"), wanted(3)),
                (path("sub/new.md"), wanted(4)),
            ]),
            deleted: vec![path("gone.md")],
            cleared: Vec::new(),
            created: BTreeSet::from([path(""), path("sub")]),
            recorded: BTreeMap::from([
                (path("over.md"), Recorded::Hashes(hashes(1))),
                (path("same.md"), Recorded::Hashes(hashes(3))),
                (path("gone.md"), Recorded::Hashes(hashes(5))),
            ]),
            vendored: false,
        };
        let record = plan.ahead_record("git+https://h/r.git//d/");
        assert_eq!(record.source, "git+https://h/r.git//d/");
        let files: Vec<(PathBuf, ContentHashes)> = record
            .files
            .into_iter()
            .map(|(relative, hashes)| (relative.0, hashes))
            .collect();
        assert_eq!(files, [
            (path("gone.md"), hashes(5)),
            (path("over.md"), hashes(1)),
            (path("same.md"), hashes(3)),
            (path("sub/new.md"), hashes(4)),
        ]);
        assert_eq!(
            record.created_dirs,
            BTreeSet::from([RelativePath(path("")), RelativePath(path("sub"))])
        );
    }

    /// Only the exact form `.<name>.kizz-fetch.<pid>.<n>` is a temporary file, with
    /// its target's name, and the running process's own ID is told apart.
    #[test]
    fn temporary_names_are_exact() {
        let ours = format!(".a.md.kizz-fetch.{}.7", std::process::id());
        assert_eq!(temporary_of(OsStr::new(&ours)), Some(("a.md", true)));
        let other = if std::process::id() == 1 { 2 } else { 1 };
        let theirs = format!(".a b.md.kizz-fetch.{other}.0");
        assert_eq!(temporary_of(OsStr::new(&theirs)), Some(("a b.md", false)));
        for name in [
            ".a.md.kizz-fetch.x1.7",
            ".a.md.kizz-fetch.1",
            ".a.md.kizz-fetch.1.",
            ".a.md.kizz-fetch.1.7x",
            "..kizz-fetch.1.7",
            "a.md.kizz-fetch.1.7",
            ".a.md.kizz-fetched.1.7",
            ".a.md.kizz-fetch..7",
        ] {
            assert_eq!(temporary_of(OsStr::new(name)), None, "{name}");
        }
    }
}
