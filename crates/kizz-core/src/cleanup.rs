// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Cleaning up the cache: the entries `kizz cache clean` removes because the files
//! they are about are gone, and the entries `kizz cache reset` wipes for the tasks
//! under a path.
//!
//! Both change cache entries only, never a project file, except that a reset's
//! caller may delete the files of the mirrors whose records it removes, and both run
//! under the cache lock, which the caller holds, so no build changes the cache
//! meanwhile.
//!
//! Every step record carries its owners, the tasks that produced or used it (see
//! [`StepRecord::owners`]): the engine adds a task when the task runs the step or
//! finds it cached. A task is under a path when its `kizz.md` is in the path or under
//! it, compared by path components.
//!
//! * [`clean`] checks every recorded path concurrently, on the command's worker pool, the
//!   `kizz.md` of every owner of a step record included. A step record that depends on a
//!   path that existed when kizz recorded it and no longer exists is removed as a whole;
//!   the step's working directory counts as such a dependency. From each step record it
//!   keeps, it takes out the owners whose `kizz.md` no longer exists, and it removes no
//!   record for that alone, so a record may be left with no owner. Task records, step
//!   positions, and learned order for `kizz.md` files that no longer exist are removed,
//!   as are last-writer entries for paths that no longer exist. A dependency on a path
//!   that did not exist when it was recorded is still valid and is kept, and so are
//!   untracked `/proc` and `/sys` accesses, which are never dependencies. In the fetch
//!   store, it removes the destination records of mirrors whose directory no longer
//!   exists, and then the content files that no source record references and the
//!   temporary files left by writes that did not finish; it keeps source records, which
//!   builds share by URL, their content, and the git repositories.
//! * [`plan_reset`] selects every entry for the tasks under a directory: their task
//!   records, step positions, and learned order, the last-writer entries for paths under
//!   it, the destination records of the mirrors in it or under it, and the step records
//!   they own. A step record is removed when it has an owner and every owner is a task
//!   under the directory; a step record that also has owners outside it is kept, and the
//!   reset only takes the tasks under the directory out of its owners; and a step record
//!   with no owner is no task's entry, so no path reset removes or changes it. Neither a
//!   step position nor a record's working directory decides which step records a reset
//!   removes. Source records and the fetched content are kept, since builds share them by
//!   URL. [`ResetPlan::apply`] then removes the entries and changes the owners in one
//!   transaction.
//! * For each mirror whose destination record a reset removes, the plan holds a
//!   [`MirrorFiles`]: what `kizz cache reset --remove-mirrors` deletes of it, the one
//!   case where a cache command changes project files. [`MirrorFiles::remove`] deletes
//!   them, and the caller does so before it removes the records.
//!
//! Both leave markers for a clone's merge, in the transaction that removes the entries:
//! a delete marker for every key they delete, and for a path reset, the reset marker of
//! its directory (see [`Txn::delete_marked`]). Neither counts nor prints them.

use std::{
    collections::{BTreeSet, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
};

use kizz_store::{
    ContentHash, DestinationRecord, EntryCounts, LastWriter, LearnedOrder, OutputKind, PathKey,
    PathState, PositionKey, ResetMarker, SourceRecord, StepKey, StepPosition, StepRecord, Store,
    StoreError, TaskId, TaskRecord, Txn, path_prefix,
};
use rayon::iter::{IntoParallelIterator as _, ParallelIterator as _};

use crate::{files::blake3_of_file, mirror::path_problem, pool::WorkerPool};

/// What [`clean`] found and removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleaned {
    /// How many distinct recorded paths it checked.
    pub checked: usize,
    /// How many of them no longer exist.
    pub gone: usize,
    /// The entries it removed, and the step records it kept that lost owners.
    pub removed: EntryCounts,
    /// How many content files of the fetch store it removed because no source
    /// record references them.
    pub content_files: usize,
    /// How many temporary files of the fetch store it removed, which writes that did
    /// not finish left behind.
    pub temporary_files: usize,
}

/// Removes the cache entries about files and dependencies that existed when kizz
/// recorded them but no longer exist, and takes the tasks whose `kizz.md` no longer
/// exists out of the owners of the step records it keeps, after checking every
/// recorded path concurrently on `pool`, in one transaction. The destination records
/// of mirrors whose directory no longer exists go with them.
///
/// After the transaction commits, it cleans the fetch store's files: it removes the
/// content files that no source record references and the temporary files that
/// writes which did not finish left behind. Source records, the content they
/// reference, and the git repositories are kept.
///
/// # Errors
///
/// A [`StoreError`] when the cache cannot be read or the removal cannot be
/// committed, and then nothing is removed; or when the fetch store's files cannot
/// be read or removed, after the entries were removed.
pub fn clean(
    store: &Store,
    pool: &WorkerPool,
) -> Result<Cleaned, StoreError> {
    let mut txn = store.write()?;
    let steps = txn.scan::<StepRecord>(&[])?;
    let positions: Vec<PositionKey> = keys(txn.scan::<StepPosition>(&[])?);
    let tasks: Vec<TaskId> = keys(txn.scan::<TaskRecord>(&[])?);
    let orders: Vec<TaskId> = keys(txn.scan::<LearnedOrder>(&[])?);
    let writers: Vec<PathKey> = keys(txn.scan::<LastWriter>(&[])?);
    let destinations: Vec<PathKey> = keys(txn.scan::<DestinationRecord>(&[])?);
    let referenced: HashSet<ContentHash> = txn
        .scan::<SourceRecord>(&[])?
        .iter()
        .flat_map(|(_, record)| record.content.content_hashes().copied())
        .collect();

    let mut paths: BTreeSet<&Path> = BTreeSet::new();
    for (_, record) in &steps {
        paths.extend(dependencies(record));
        paths.extend(record.owners.iter().map(|owner| owner.file.as_path()));
    }
    paths.extend(positions.iter().map(|key| key.task.file.as_path()));
    paths.extend(tasks.iter().chain(&orders).map(|id| id.file.as_path()));
    paths.extend(writers.iter().map(|key| key.0.as_path()));
    paths.extend(destinations.iter().map(|key| key.0.as_path()));
    let checked = paths.len();
    let gone: HashSet<PathBuf> = pool.install(|| {
        paths
            .into_par_iter()
            .filter(|path| is_gone(path))
            .map(Path::to_path_buf)
            .collect()
    });

    let mut removed = Removal::default();
    for (key, record) in &steps {
        if dependencies(record).any(|path| gone.contains(path)) {
            removed.steps.push(*key);
            continue;
        }
        let vanished: BTreeSet<TaskId> = record
            .owners
            .iter()
            .filter(|owner| gone.contains(owner.file.as_path()))
            .cloned()
            .collect();
        if !vanished.is_empty() {
            removed.disowned.push((*key, vanished));
        }
    }
    removed.positions = positions
        .into_iter()
        .filter(|key| gone.contains(key.task.file.as_path()))
        .collect();
    removed.tasks = tasks
        .into_iter()
        .filter(|id| gone.contains(id.file.as_path()))
        .collect();
    removed.orders = orders
        .into_iter()
        .filter(|id| gone.contains(id.file.as_path()))
        .collect();
    removed.writers = writers
        .into_iter()
        .filter(|key| gone.contains(key.0.as_path()))
        .collect();
    removed.destinations = destinations
        .into_iter()
        .filter(|key| gone.contains(key.0.as_path()))
        .collect();
    let gone = gone.len();
    let removed_step_keys: HashSet<StepKey> = removed.steps.iter().copied().collect();
    let referenced_outputs: BTreeSet<ContentHash> = steps
        .iter()
        .filter(|(key, _)| !removed_step_keys.contains(key))
        .flat_map(|(_, record)| output_hashes(record))
        .collect();
    removed.delete(&mut txn)?;
    txn.commit()?;
    let files = store.fetch_files();
    let fetch_content = files.remove_unreferenced(|hash| referenced.contains(hash))?;
    let fetch_temporary = files.remove_temporary()?;
    let outputs = store.output_files();
    let output_content = outputs.remove_unreferenced(&referenced_outputs)?;
    let output_temporary = outputs.remove_temporary()?;
    Ok(Cleaned {
        checked,
        gone,
        removed: removed.counts(),
        content_files: fetch_content
            .saturating_add(usize::try_from(output_content).unwrap_or(usize::MAX)),
        temporary_files: fetch_temporary
            .saturating_add(usize::try_from(output_temporary).unwrap_or(usize::MAX)),
    })
}

/// Every entry for the tasks under one directory, which [`ResetPlan::apply`]
/// removes, and the shared step records it takes those tasks out of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetPlan {
    /// The directory.
    dir: PathBuf,
    /// The entries.
    removal: Removal,
    /// The mirrors whose destination records the plan removes, in key order.
    mirrors: Vec<MirrorFiles>,
}

impl ResetPlan {
    /// The directory whose tasks the plan wipes.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many entries the plan removes, and for how many tasks: the step records
    /// it removes, and apart from them the shared step records that only lose
    /// owners; the tasks count every task under the directory with a task record, a
    /// step position, learned order, or a step record it owns. A plan whose only
    /// change is to owner sets is not empty.
    #[must_use]
    pub fn counts(&self) -> EntryCounts {
        self.removal.counts()
    }

    /// The mirrors whose destination records the plan removes, with the files of
    /// each that `--remove-mirrors` would delete, in the order of their directories.
    #[must_use]
    pub fn mirrors(&self) -> &[MirrorFiles] {
        &self.mirrors
    }

    /// Removes the entries and takes the tasks under the directory out of the
    /// owners of the shared step records, all in one transaction, which also writes
    /// a delete marker for every removed key and the reset marker of the directory.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] when the removal cannot be committed; then nothing is
    /// removed or changed.
    pub fn apply(
        &self,
        store: &Store,
    ) -> Result<(), StoreError> {
        let mut txn = store.write()?;
        self.removal.delete(&mut txn)?;
        if !store.is_clone() {
            txn.put(&PathKey(self.dir.clone()), &ResetMarker)?;
        }
        txn.commit()?;
        if !self.removal.steps.is_empty() {
            let read_txn = store.read()?;
            let referenced_outputs: BTreeSet<ContentHash> = read_txn
                .scan::<StepRecord>(&[])?
                .iter()
                .flat_map(|(_, record)| output_hashes(record))
                .collect();
            drop(read_txn);
            let outputs = store.output_files();
            let _ = outputs.remove_unreferenced(&referenced_outputs)?;
            let _ = outputs.remove_temporary()?;
        }
        Ok(())
    }
}

/// Selects every entry for the tasks under `dir`, an absolute path, without
/// changing anything.
///
/// A task is under `dir` when its `kizz.md` is in `dir` or under it, compared by
/// path components. The step records of those tasks are the step records they own:
/// a record whose owners are all under `dir` is removed, a record that also has
/// owners outside `dir` only loses the owners under it, and a record with no owner
/// is left alone. Neither a step position nor a record's working directory decides
/// which step records are removed. The destination records of the mirrors at `dir`
/// and under it are removed too, and the plan reads each mirror's recorded files
/// to tell what `--remove-mirrors` would delete; source records and the fetched
/// content are kept.
///
/// # Errors
///
/// A [`StoreError`] when the cache cannot be read.
pub fn plan_reset(
    store: &Store,
    dir: &Path,
) -> Result<ResetPlan, StoreError> {
    let under = |id: &TaskId| id.file.starts_with(dir);
    let txn = store.read()?;
    let mut removal = Removal {
        positions: keys(txn.scan::<StepPosition>(&[])?)
            .into_iter()
            .filter(|key| under(&key.task))
            .collect(),
        tasks: keys(txn.scan::<TaskRecord>(&[])?)
            .into_iter()
            .filter(under)
            .collect(),
        orders: keys(txn.scan::<LearnedOrder>(&[])?)
            .into_iter()
            .filter(under)
            .collect(),
        writers: keys(txn.scan::<LastWriter>(&path_prefix(dir))?),
        ..Removal::default()
    };
    let mut destinations = txn.scan::<DestinationRecord>(&path_prefix(dir))?;
    let at_dir = PathKey(dir.to_path_buf());
    if let Some(record) = txn.get::<DestinationRecord>(&at_dir)? {
        destinations.push((at_dir, record));
    }
    destinations.sort_by(|(a, _), (b, _)| a.0.cmp(&b.0));
    let mirrors = destinations
        .iter()
        .map(|(key, record)| MirrorFiles::of(&key.0, record))
        .collect();
    removal.destinations = keys(destinations);
    for (key, record) in txn.scan::<StepRecord>(&[])? {
        let (inside, outside): (BTreeSet<TaskId>, BTreeSet<TaskId>) =
            record.owners.into_iter().partition(under);
        if inside.is_empty() {
            continue;
        }
        if outside.is_empty() {
            removal.steps.push(key);
            removal.owners.extend(inside);
        } else {
            removal.disowned.push((key, inside));
        }
    }
    Ok(ResetPlan {
        dir: dir.to_path_buf(),
        removal,
        mirrors,
    })
}

/// The mirrors of every destination record in the cache, which
/// `kizz cache reset --all` removes with the rest of the cache, with the files of
/// each that `--remove-mirrors` would delete, in the order of their directories.
///
/// # Errors
///
/// A [`StoreError`] when the cache cannot be read.
pub fn all_mirrors(store: &Store) -> Result<Vec<MirrorFiles>, StoreError> {
    let txn = store.read()?;
    Ok(txn
        .scan::<DestinationRecord>(&[])?
        .iter()
        .map(|(key, record)| MirrorFiles::of(&key.0, record))
        .collect())
}

/// A mirror whose destination record a reset removes, and what
/// `kizz cache reset --remove-mirrors` deletes of it: the recorded files that are
/// still there, those with their recorded content and those changed since they
/// were fetched apart, and the directories that the fetch created and that end up
/// empty once those files are gone. A file in the mirror that the record does not
/// list, and the directories that hold one, are not its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorFiles {
    /// The mirror's directory.
    dir: PathBuf,
    /// The canonical URL of the mirrored source.
    source: String,
    /// The recorded files that still have the recorded content, absolute, sorted.
    unchanged: Vec<PathBuf>,
    /// The recorded files that changed since they were fetched, absolute, sorted.
    changed: Vec<PathBuf>,
    /// The created directories that end up empty, absolute, deepest first.
    emptied: Vec<PathBuf>,
    /// Each recorded file or created directory that breaks the rules of a mirror
    /// path, described as the mirror names it, with why; none of the mirror's paths
    /// is listed or deleted while there is any.
    rejected: Vec<String>,
}

/// What [`MirrorFiles::remove`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemovedMirrorFiles {
    /// The files.
    pub files: usize,
    /// The directories.
    pub dirs: usize,
}

/// A file or directory of a mirror that [`MirrorFiles::remove`] could not delete.
#[derive(Debug, thiserror::Error)]
#[error("cannot delete `{}`: {source}", path.display())]
pub struct MirrorRemovalError {
    /// The path that could not be deleted.
    pub path: PathBuf,
    /// What deleted before the failure.
    pub removed: RemovedMirrorFiles,
    /// The error.
    #[source]
    pub source: io::Error,
}

impl MirrorFiles {
    /// What `--remove-mirrors` would delete of the mirror in `dir` that `record`
    /// describes, read from the files there now.
    ///
    /// Every recorded file and created directory, other than `dir` itself, is
    /// checked by the rules that mirroring applies to the paths in the fetch store;
    /// when any is rejected, the mirror lists and deletes nothing and
    /// [`Self::rejected`] names them. A recorded path that is missing, that is a
    /// directory now, or that lies below anything between `dir` and it that is not
    /// a real directory, such as a symbolic link, is not deleted. A recorded file
    /// whose BLAKE3 hash still matches the record is unchanged; any other, a
    /// symbolic link or a file that cannot be read included, changed since it was
    /// fetched. A created directory ends up empty when everything in it is a
    /// recorded file to delete or a created directory that ends up empty.
    fn of(
        dir: &Path,
        record: &DestinationRecord,
    ) -> Self {
        let mut rejected = Vec::new();
        let mut check = |what: &str, path: &Path| {
            if let Some(problem) = path_problem(path) {
                rejected.push(format!(
                    "{what} {:?} ({problem})",
                    path.display().to_string()
                ));
            }
        };
        for path in record.files.keys() {
            check("the recorded file", path.as_path());
        }
        for path in &record.created_dirs {
            if !path.as_path().as_os_str().is_empty() {
                check("the recorded created directory", path.as_path());
            }
        }
        if !rejected.is_empty() {
            return Self {
                dir: dir.to_path_buf(),
                source: record.source.clone(),
                unchanged: Vec::new(),
                changed: Vec::new(),
                emptied: Vec::new(),
                rejected,
            };
        }
        let mut unchanged = Vec::new();
        let mut changed = Vec::new();
        for (relative, hashes) in &record.files {
            if !below_real_dirs(dir, relative.as_path()) {
                continue;
            }
            let path = dir.join(relative.as_path());
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let same =
                meta.is_file() && blake3_of_file(&path).is_ok_and(|hash| hash == hashes.blake3.0);
            if same {
                unchanged.push(path);
            } else {
                changed.push(path);
            }
        }
        unchanged.sort();
        changed.sort();
        let deleted: HashSet<&Path> = unchanged
            .iter()
            .chain(&changed)
            .map(PathBuf::as_path)
            .collect();
        let mut created: Vec<PathBuf> = record
            .created_dirs
            .iter()
            .filter(|relative| below_real_dirs(dir, relative.as_path()))
            .map(|relative| dir.join(relative.as_path()))
            .collect();
        created.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| a.cmp(b))
        });
        let mut emptied: Vec<PathBuf> = Vec::new();
        for path in created {
            let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
            if is_dir && ends_up_empty(&path, &deleted, &emptied) {
                emptied.push(path);
            }
        }
        Self {
            dir: dir.to_path_buf(),
            source: record.source.clone(),
            unchanged,
            changed,
            emptied,
            rejected: Vec::new(),
        }
    }

    /// Each recorded path of the mirror that breaks the rules of a mirror path,
    /// with why; `--remove-mirrors` refuses a mirror that has any.
    #[must_use]
    pub fn rejected(&self) -> &[String] {
        &self.rejected
    }

    /// The mirror's directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The canonical URL of the mirrored source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The recorded files that still have the content the fetch wrote, sorted.
    #[must_use]
    pub fn unchanged(&self) -> &[PathBuf] {
        &self.unchanged
    }

    /// The recorded files that changed since they were fetched, sorted; they are
    /// recorded files, so `--remove-mirrors` deletes them too.
    #[must_use]
    pub fn changed(&self) -> &[PathBuf] {
        &self.changed
    }

    /// The directories that the fetch created and that end up empty, deepest
    /// first.
    #[must_use]
    pub fn emptied(&self) -> &[PathBuf] {
        &self.emptied
    }

    /// Whether removing the mirror's record would leave any of its files or
    /// directories behind, untracked; a mirror with a rejected path may, since
    /// kizz does not look at its files.
    #[must_use]
    pub fn leaves_files(&self) -> bool {
        !self.unchanged.is_empty()
            || !self.changed.is_empty()
            || !self.emptied.is_empty()
            || !self.rejected.is_empty()
    }

    /// Deletes the recorded files, then the created directories that are empty,
    /// deepest first. A path that is gone already is skipped, and so is a directory
    /// that is no longer empty, which is left in place, and a path below anything
    /// between the mirror's directory and it that is no longer a real directory,
    /// which kizz never deletes through. A mirror with a rejected path deletes
    /// nothing.
    ///
    /// # Errors
    ///
    /// A [`MirrorRemovalError`] at the first path that cannot be deleted; what was
    /// deleted before it stays deleted.
    pub fn remove(&self) -> Result<RemovedMirrorFiles, MirrorRemovalError> {
        let mut removed = RemovedMirrorFiles::default();
        if !self.rejected.is_empty() {
            return Ok(removed);
        }
        let reachable = |path: &Path| {
            path.strip_prefix(&self.dir)
                .is_ok_and(|relative| below_real_dirs(&self.dir, relative))
        };
        for path in self.unchanged.iter().chain(&self.changed) {
            if !reachable(path) {
                continue;
            }
            match fs::remove_file(path) {
                Ok(()) => removed.files = removed.files.saturating_add(1),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(source) => {
                    return Err(MirrorRemovalError {
                        path: path.clone(),
                        removed,
                        source,
                    });
                },
            }
        }
        for path in &self.emptied {
            let is_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
            if !is_dir || !reachable(path) {
                continue;
            }
            match fs::remove_dir(path) {
                Ok(()) => removed.dirs = removed.dirs.saturating_add(1),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {},
                Err(source) => {
                    return Err(MirrorRemovalError {
                        path: path.clone(),
                        removed,
                        source,
                    });
                },
            }
        }
        Ok(removed)
    }
}

/// Whether every directory between `dir` and `dir.join(relative)`, `dir` itself
/// excluded and the last component excluded, is a real directory and not a
/// symbolic link or anything else, so that the path can be reached without
/// following a link, as the mirror's own walk reaches it.
fn below_real_dirs(
    dir: &Path,
    relative: &Path,
) -> bool {
    let Some(parent) = relative.parent() else {
        return true;
    };
    let mut current = dir.to_path_buf();
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        current.push(name);
        if !fs::symlink_metadata(&current).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
    }
    true
}

/// Whether the directory `path` holds nothing but files of `deleted` and
/// directories of `emptied`; a directory that cannot be read does not.
fn ends_up_empty(
    path: &Path,
    deleted: &HashSet<&Path>,
    emptied: &[PathBuf],
) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let child = entry.path();
        if !deleted.contains(child.as_path()) && !emptied.contains(&child) {
            return false;
        }
    }
    true
}

/// The keys of the entries of a scan.
fn keys<K, R>(entries: Vec<(K, R)>) -> Vec<K> {
    entries.into_iter().map(|(key, _)| key).collect()
}

/// The paths a step record depends on that existed when kizz recorded them: its
/// working directory and every observed path whose recorded state is not absent.
/// Untracked `/proc` and `/sys` accesses are not dependencies.
fn dependencies(record: &StepRecord) -> impl Iterator<Item = &Path> {
    std::iter::once(record.spec.cwd.as_path()).chain(
        record
            .observations
            .iter()
            .filter(|observation| {
                !matches!(observation.state, PathState::Absent | PathState::Untracked)
                    && !is_restorable_output(record, &observation.path)
            })
            .map(|observation| observation.path.as_path()),
    )
}

/// Whether `path` is a restorable pure output of `record`.
fn is_restorable_output(
    record: &StepRecord,
    path: &Path,
) -> bool {
    record
        .outputs
        .as_deref()
        .is_some_and(|outputs| outputs.iter().any(|output| output.path.as_path() == path))
}

/// Every output blob hash referenced by `record`.
fn output_hashes(record: &StepRecord) -> impl Iterator<Item = ContentHash> + '_ {
    record.outputs.iter().flatten().filter_map(|output| {
        match output.kind {
            OutputKind::File { hash, .. } => Some(hash),
            OutputKind::Symlink { .. } | OutputKind::Directory { .. } => None,
        }
    })
}

/// Whether nothing exists at `path` any longer; a symbolic link counts as existing
/// even when its target is gone. A path that cannot be checked for another reason,
/// such as a missing permission, may still exist, so it is not gone.
fn is_gone(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(error) => {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        },
    }
}

/// The keys of the entries to remove, by family, and the owners to take out of the
/// step records that are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Removal {
    /// Step records.
    steps: Vec<StepKey>,
    /// The tasks that owned the removed step records and are taken out with them,
    /// for a path reset; [`clean`] removes step records for their dependencies, not
    /// for their owners, so it leaves this empty.
    owners: BTreeSet<TaskId>,
    /// Step records that are kept, each with the owners to take out of it.
    disowned: Vec<(StepKey, BTreeSet<TaskId>)>,
    /// Step positions.
    positions: Vec<PositionKey>,
    /// Task records.
    tasks: Vec<TaskId>,
    /// Learned-order entries.
    orders: Vec<TaskId>,
    /// Last-writer entries.
    writers: Vec<PathKey>,
    /// Destination records of the fetch store, by their directories.
    destinations: Vec<PathKey>,
}

impl Removal {
    /// How many entries there are of each family, how many kept step records lose
    /// owners, and the distinct tasks of the task records, step positions, learned
    /// order, and owners taken out.
    fn counts(&self) -> EntryCounts {
        let tasks: BTreeSet<&TaskId> = self
            .tasks
            .iter()
            .chain(&self.orders)
            .chain(self.positions.iter().map(|key| &key.task))
            .chain(&self.owners)
            .chain(self.disowned.iter().flat_map(|(_, owners)| owners))
            .collect();
        EntryCounts {
            tasks: tasks.len(),
            steps: self.steps.len(),
            shared_steps: self.disowned.len(),
            positions: self.positions.len(),
            task_records: self.tasks.len(),
            orders: self.orders.len(),
            writers: self.writers.len(),
            sources: 0,
            destinations: self.destinations.len(),
        }
    }

    /// Deletes every entry, each with its delete marker, and takes the owners out of
    /// the kept step records, in `txn`.
    fn delete(
        &self,
        txn: &mut Txn<'_>,
    ) -> Result<(), StoreError> {
        for key in &self.steps {
            txn.delete_marked::<StepRecord>(key)?;
        }
        for (key, owners) in &self.disowned {
            if let Some(mut record) = txn.get::<StepRecord>(key)? {
                record.owners.retain(|owner| !owners.contains(owner));
                txn.put(key, &record)?;
            }
        }
        for key in &self.positions {
            txn.delete_marked::<StepPosition>(key)?;
        }
        for id in &self.tasks {
            txn.delete_marked::<TaskRecord>(id)?;
        }
        for id in &self.orders {
            txn.delete_marked::<LearnedOrder>(id)?;
        }
        for key in &self.writers {
            txn.delete_marked::<LastWriter>(key)?;
        }
        for key in &self.destinations {
            txn.delete_marked::<DestinationRecord>(key)?;
        }
        Ok(())
    }
}

/// Unit tests for the check for gone paths.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::path::Path;

    use super::is_gone;

    /// An existing path is not gone; a missing one, and one under a regular file,
    /// are.
    #[test]
    fn gone_paths_are_missing_or_under_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(!is_gone(dir.path()));
        assert!(!is_gone(&file));
        assert!(is_gone(&dir.path().join("missing")));
        assert!(is_gone(&file.join("below")));
        assert!(!is_gone(Path::new("/")));
    }
}
