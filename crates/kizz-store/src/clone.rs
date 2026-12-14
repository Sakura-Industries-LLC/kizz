// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Clones of the cache database: `<cache>/clones/<uuid>/`, a sibling of `db/` and
//! never inside it, which a build or a run uses as its private database.
//!
//! [`create_clone`] copies `<cache>/db` while the canonical database is closed and
//! the caller holds the cache lock, so nobody writes it and a file-by-file copy is
//! consistent. The clone is built as `<cache>/clones/<uuid>.tmp/`, which holds `db/`,
//! the copy, and `holder`, the run's [`LockDetails`] for waiting notices, and is
//! renamed to `<cache>/clones/<uuid>/` when the copy is complete. A creation that
//! stops part way leaves only the `.tmp` directory, which recovery deletes unread;
//! a creation that fails with an error removes it itself. `<uuid>` is a `UUIDv7`
//! [`Stamp`] in its usual text form.
//!
//! The method, [`CloneMethod`]:
//!
//! * Reflink each file (`FICLONE`) where the file system supports it.
//! * Otherwise, once a reflink is refused, hard-link the table files, `sstables/*.sst`,
//!   which are immutable once written, and copy every other file: the log (`wal/`), the
//!   manifest and the value log, which are appended or replaced in place and are never
//!   hard-linked, and `SurrealKV`'s `LOCK` file, which only holds a process ID.
//! * A file whose hard link is refused is copied.
//!
//! The default starts with reflink; tests name a method to start with, and every
//! method falls back as above. The clone reports the method in force at the end,
//! how many files each way took, and how long the creation took.
//!
//! Locks:
//!
//! * A clone holds an exclusive `flock` on its directory, `<cache>/clones/<uuid>/`, from
//!   its creation until the [`CacheClone`] is dropped or deleted. The lock is taken on
//!   the `.tmp` directory before the rename and follows it, so a clone is never seen
//!   unlocked while its creator lives. The kernel releases the lock when the holder exits
//!   for any reason, so a clone that a crashed run left behind can be locked by anyone.
//! * [`orphans`] lists, under the cache lock, the clones whose directory lock it can take
//!   at once, each returned with that lock held, and the `.tmp` directories. A live clone
//!   is never returned.
//! * [`live_clone_holders`] names the holders of the live clones, for the waiting notices
//!   of [`ClonesLock`](crate::lock::ClonesLock).
//!
//! The lock order is the caller's duty and is the one that [`crate::lock`] documents:
//! `clones.lock` before `kizz.lock`, never the other way round. [`create_clone`] and
//! [`orphans`] run under `kizz.lock`.
//!
//! A clone ends in [`finish`](crate::merge::finish), which takes it as a
//! [`HeldClone`] and counts its merge attempts in its `merge-attempts` file;
//! [`discard_orphans`] deletes every orphan and `.tmp` directory unread, for
//! `kizz cache clean` and `kizz cache reset`.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    lock::LockDetails,
    stamp::{Stamp, StampError},
    store::DATABASE_DIR,
};

/// The name of the directory of clones in the cache directory.
pub const CLONES_DIR: &str = "clones";

/// The name of the file in a clone's directory that holds the run's [`LockDetails`].
pub const HOLDER_FILE: &str = "holder";

/// The name of the file in a clone's directory that counts the attempts to merge it,
/// in decimal; a clone without it has had none.
pub const MERGE_ATTEMPTS_FILE: &str = "merge-attempts";

/// The suffix of a clone's directory while it is being built.
pub const BUILDING_SUFFIX: &str = ".tmp";

/// The directory of table files in a database directory, whose `.sst` files may be
/// hard-linked.
const TABLES_DIR: &str = "sstables";

/// The extension of a table file.
const TABLE_EXTENSION: &str = "sst";

/// How a clone's files are made from the canonical database's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloneMethod {
    /// Each file is a reflink (`FICLONE`) of its source; falls back to
    /// [`CloneMethod::HardLink`] once the file system refuses a reflink.
    Reflink,
    /// Each table file, `sstables/*.sst`, is a hard link of its source, and every
    /// other file is a copy; a file whose hard link is refused is copied.
    HardLink,
    /// Every file is a copy.
    Copy,
}

impl CloneMethod {
    /// The method that [`create_clone`] starts with: reflink.
    pub const DEFAULT: Self = Self::Reflink;
}

/// How many files of a clone each way made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloneCounts {
    /// Files made by a reflink.
    pub reflinked: usize,
    /// Files made by a hard link.
    pub linked: usize,
    /// Files made by a copy.
    pub copied: usize,
}

/// A clone that [`create_clone`] made.
#[derive(Debug)]
pub struct CacheClone {
    /// The clone's stamp, whose text form names its directory.
    pub id: Stamp,
    /// The clone's directory, `<cache>/clones/<uuid>`.
    pub dir: PathBuf,
    /// The method in force when the copy ended: the method asked for, or the one it
    /// fell back to.
    pub method: CloneMethod,
    /// How many files each way made.
    pub counts: CloneCounts,
    /// How long the creation took, from the stamp to the rename.
    pub elapsed: Duration,
    /// The open directory that holds the clone's lock.
    lock: File,
}

impl CacheClone {
    /// The clone's database directory, `<cache>/clones/<uuid>/db`, which
    /// [`Store::open_at`](crate::Store::open_at) opens.
    #[must_use]
    pub fn database_dir(&self) -> PathBuf {
        self.dir.join(DATABASE_DIR)
    }

    /// Deletes the clone's directory while its lock is still held, then releases the
    /// lock.
    ///
    /// # Errors
    ///
    /// [`CloneError::Io`] when the directory cannot be deleted; the lock is released
    /// anyway.
    pub fn delete(self) -> Result<(), CloneError> {
        delete_locked(&self.dir, self.lock)
    }

    /// Releases the clone's lock and leaves its directory, as dropping it does.
    pub fn release(self) {
        drop(self);
    }
}

/// A clone that no process holds, which [`orphans`] found and locked.
#[derive(Debug)]
pub struct OrphanClone {
    /// The clone's stamp, read from its directory's name; `None` when the name is
    /// not a stamp.
    pub id: Option<Stamp>,
    /// The clone's directory, `<cache>/clones/<uuid>`.
    pub dir: PathBuf,
    /// The open directory that holds the clone's lock.
    lock: File,
}

impl OrphanClone {
    /// The clone's database directory, `<cache>/clones/<uuid>/db`.
    #[must_use]
    pub fn database_dir(&self) -> PathBuf {
        self.dir.join(DATABASE_DIR)
    }

    /// The details of the run that made the clone, if its `holder` file holds them.
    #[must_use]
    pub fn holder(&self) -> Option<LockDetails> {
        LockDetails::read(&self.dir.join(HOLDER_FILE))
    }

    /// Deletes the clone's directory while its lock is still held, then releases the
    /// lock.
    ///
    /// # Errors
    ///
    /// [`CloneError::Io`] when the directory cannot be deleted; the lock is released
    /// anyway.
    pub fn delete(self) -> Result<(), CloneError> {
        delete_locked(&self.dir, self.lock)
    }
}

/// What [`orphans`] found under `<cache>/clones/`.
#[derive(Debug, Default)]
pub struct Orphans {
    /// The clones that no process holds, each with its lock held, in name order,
    /// which is the order of their stamps.
    pub clones: Vec<OrphanClone>,
    /// The `.tmp` directories of creations that stopped part way, in name order;
    /// recovery deletes them unread.
    pub building: Vec<PathBuf>,
}

/// A clone whose lock this process holds: its own [`CacheClone`] or an
/// [`OrphanClone`] that [`orphans`] found, as
/// [`finish`](crate::merge::finish) takes it.
#[derive(Debug)]
pub struct HeldClone {
    /// The clone's stamp, when its directory's name is one.
    pub id: Option<Stamp>,
    /// The clone's directory, `<cache>/clones/<uuid>`.
    pub dir: PathBuf,
    /// The open directory that holds the clone's lock.
    lock: File,
}

impl From<CacheClone> for HeldClone {
    fn from(clone: CacheClone) -> Self {
        Self {
            id: Some(clone.id),
            dir: clone.dir,
            lock: clone.lock,
        }
    }
}

impl From<OrphanClone> for HeldClone {
    fn from(clone: OrphanClone) -> Self {
        Self {
            id: clone.id,
            dir: clone.dir,
            lock: clone.lock,
        }
    }
}

impl HeldClone {
    /// The clone's database directory, `<cache>/clones/<uuid>/db`.
    #[must_use]
    pub fn database_dir(&self) -> PathBuf {
        self.dir.join(DATABASE_DIR)
    }

    /// The details of the run that made the clone, if its `holder` file holds them.
    #[must_use]
    pub fn holder(&self) -> Option<LockDetails> {
        LockDetails::read(&self.dir.join(HOLDER_FILE))
    }

    /// How many attempts to merge the clone were counted in its `merge-attempts`
    /// file. A clone without the file has had none; a file that cannot be read or
    /// holds no number counts as none too, and the next count overwrites it.
    #[must_use]
    pub fn merge_attempts(&self) -> u32 {
        fs::read_to_string(self.dir.join(MERGE_ATTEMPTS_FILE))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Writes `attempts` into the clone's `merge-attempts` file and syncs it to disk.
    ///
    /// # Errors
    ///
    /// [`CloneError::Io`] when the file cannot be written or synced.
    pub fn record_merge_attempts(
        &self,
        attempts: u32,
    ) -> Result<(), CloneError> {
        let path = self.dir.join(MERGE_ATTEMPTS_FILE);
        let written = File::create(&path).and_then(|mut file| {
            file.write_all(attempts.to_string().as_bytes())?;
            file.sync_all()
        });
        written.map_err(|source| CloneError::Io { path, source })
    }

    /// Deletes the clone's directory while its lock is still held, then releases the
    /// lock.
    ///
    /// # Errors
    ///
    /// [`CloneError::Io`] when the directory cannot be deleted; the lock is released
    /// anyway.
    pub fn delete(self) -> Result<(), CloneError> {
        delete_locked(&self.dir, self.lock)
    }
}

/// What [`discard_orphans`] deleted, and what it could not.
#[derive(Debug, Default)]
pub struct Discarded {
    /// The directories deleted: orphaned clones and `.tmp` directories.
    pub removed: Vec<PathBuf>,
    /// The directories that could not be deleted, each with its error.
    pub failed: Vec<CloneError>,
}

/// Deletes, unread, every clone under `<cache>/clones/` that no process holds and
/// every `.tmp` directory, as `kizz cache clean` and `kizz cache reset` do. A live
/// clone is never touched.
///
/// The caller holds the cache lock, `kizz.lock`, as for [`orphans`].
///
/// # Errors
///
/// As for [`orphans`]; a directory that cannot be deleted is reported in
/// [`Discarded::failed`] instead, and the others are still deleted.
pub fn discard_orphans(cache_dir: &Path) -> Result<Discarded, CloneError> {
    let found = orphans(cache_dir)?;
    let mut discarded = discard_building(found.building);
    for clone in found.clones {
        let dir = clone.dir.clone();
        match clone.delete() {
            Ok(()) => discarded.removed.push(dir),
            Err(error) => discarded.failed.push(error),
        }
    }
    Ok(discarded)
}

/// Deletes the `.tmp` directories `building` unread; one that is already gone
/// counts as deleted.
pub(crate) fn discard_building(building: Vec<PathBuf>) -> Discarded {
    let mut discarded = Discarded::default();
    for dir in building {
        match fs::remove_dir_all(&dir) {
            Err(source) if source.kind() != io::ErrorKind::NotFound => {
                discarded.failed.push(CloneError::Io { path: dir, source });
            },
            _ => discarded.removed.push(dir),
        }
    }
    discarded
}

/// Deletes `dir` while `lock` still holds its lock, then releases the lock.
fn delete_locked(
    dir: &Path,
    lock: File,
) -> Result<(), CloneError> {
    let removed = match fs::remove_dir_all(dir) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => {
            Err(CloneError::Io {
                path: dir.to_path_buf(),
                source,
            })
        },
        _ => Ok(()),
    };
    drop(lock);
    removed
}

/// Why a clone could not be made.
#[derive(Debug, thiserror::Error)]
pub enum CloneError {
    /// The cache has no database directory to clone; the caller opens and closes the
    /// canonical store first.
    #[error("the cache has no database at `{}` to clone", path.display())]
    MissingDatabase {
        /// The canonical database directory.
        path: PathBuf,
    },
    /// No stamp could be taken for the clone's name.
    #[error("cannot name a new clone of the cache database")]
    Stamp(#[from] StampError),
    /// A file or directory of the clones could not be made, read, written or deleted.
    #[error("an I/O operation on `{}` in the cache's clones failed", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
    /// The database directory holds a file that is neither a regular file, a
    /// directory, nor a symbolic link.
    #[error("cannot clone `{}`: it is not a regular file, directory or symbolic link", path.display())]
    Unsupported {
        /// The file.
        path: PathBuf,
    },
    /// The holder's details could not be encoded.
    #[error("cannot encode the clone holder's details: {message}")]
    Encode {
        /// What went wrong.
        message: String,
    },
    /// The creation stopped on purpose part way, as if the process had ended there,
    /// and left its `.tmp` directory; only tests stop a creation.
    #[error("the clone creation stopped part way and left `{}`", path.display())]
    Interrupted {
        /// The `.tmp` directory left behind.
        path: PathBuf,
    },
    /// The new clone's directory could not be locked, because another process holds
    /// a lock on it.
    #[error("cannot lock the new clone `{}`: another process holds it", path.display())]
    Busy {
        /// The clone's directory.
        path: PathBuf,
    },
}

/// The directory of clones of the cache in `cache_dir`, `<cache>/clones`.
#[must_use]
pub fn clones_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CLONES_DIR)
}

/// Clones the canonical database of the cache in `cache_dir` into a new
/// `<cache>/clones/<uuid>/`, starting with the default method, and writes `details`
/// into its `holder` file.
///
/// The caller holds the cache lock and has closed the canonical store, so nobody
/// writes `<cache>/db` during the copy.
///
/// # Errors
///
/// [`CloneError::MissingDatabase`] when `<cache>/db` does not exist, and another
/// [`CloneError`] when the clone cannot be named or a file cannot be made.
pub fn create_clone(
    cache_dir: &Path,
    details: &LockDetails,
) -> Result<CacheClone, CloneError> {
    create_clone_with(cache_dir, details, CloneMethod::DEFAULT)
}

/// [`create_clone`], starting with `method` instead of the default; the method falls
/// back as the module says.
///
/// # Errors
///
/// As for [`create_clone`].
pub fn create_clone_with(
    cache_dir: &Path,
    details: &LockDetails,
    method: CloneMethod,
) -> Result<CacheClone, CloneError> {
    let started = Instant::now();
    let source = cache_dir.join(DATABASE_DIR);
    if !source.is_dir() {
        return Err(CloneError::MissingDatabase { path: source });
    }
    let id = Stamp::now()?;
    let clones = clones_dir(cache_dir);
    fs::create_dir_all(&clones).map_err(|source| {
        CloneError::Io {
            path: clones.clone(),
            source,
        }
    })?;
    let name = id.to_string();
    let building = clones.join(format!("{name}{BUILDING_SUFFIX}"));
    let dir = clones.join(&name);
    let mut copier = Copier {
        method,
        counts: CloneCounts::default(),
        stop_after: hooks::stop_after(),
    };
    match build(&mut copier, &source, &building, details) {
        Ok(()) => {},
        Err(error @ CloneError::Interrupted { .. }) => return Err(error),
        Err(error) => {
            // Best effort: a directory left behind is deleted by recovery anyway.
            fs::remove_dir_all(&building).ok();
            return Err(error);
        },
    }
    // The lock follows the directory through the rename.
    let lock = match lock_new(&building) {
        Ok(lock) => lock,
        Err(error) => {
            fs::remove_dir_all(&building).ok();
            return Err(error);
        },
    };
    if let Err(source) = fs::rename(&building, &dir) {
        fs::remove_dir_all(&building).ok();
        return Err(CloneError::Io { path: dir, source });
    }
    Ok(CacheClone {
        id,
        dir,
        method: copier.method,
        counts: copier.counts,
        elapsed: started.elapsed(),
        lock,
    })
}

/// Takes the exclusive lock on the new clone directory `dir`.
fn lock_new(dir: &Path) -> Result<File, CloneError> {
    let io_error = |source: io::Error| {
        CloneError::Io {
            path: dir.to_path_buf(),
            source,
        }
    };
    let file = File::open(dir).map_err(io_error)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(CloneError::Busy {
                path: dir.to_path_buf(),
            })
        },
        Err(TryLockError::Error(source)) => Err(io_error(source)),
    }
}

/// What a probe of a clone directory's lock found.
enum Probe {
    /// The lock was taken; the file holds it.
    Locked(File),
    /// Another process holds the lock: the clone is live.
    Held,
    /// The directory is gone.
    Gone,
}

/// Tries to take the lock of the clone directory `dir` at once, exclusively or
/// shared.
fn probe(
    dir: &Path,
    exclusive: bool,
) -> io::Result<Probe> {
    let file = match File::open(dir) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Gone),
        Err(error) => return Err(error),
    };
    let taken = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match taken {
        Ok(()) => Ok(Probe::Locked(file)),
        Err(TryLockError::WouldBlock) => Ok(Probe::Held),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// The entries of `<cache>/clones/` that are directories, in name order, each with
/// whether it is a `.tmp` directory; none when the directory does not exist.
fn clone_entries(clones: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let entries = match fs::read_dir(clones) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let building = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(BUILDING_SUFFIX));
        found.push((entry.path(), building));
    }
    found.sort();
    Ok(found)
}

/// The clones under `<cache>/clones/` that no process holds, each returned with its
/// lock held, and the `.tmp` directories.
///
/// The caller holds the cache lock, `kizz.lock`, so no creation is under way and a
/// `.tmp` directory is left over from a creation that stopped. A clone whose lock
/// another process holds is live and never returned; neither is one whose lock is
/// briefly taken by [`live_clone_holders`] in a process that waits for `clones.lock`,
/// which the next recovery finds instead.
///
/// # Errors
///
/// [`CloneError::Io`] when `<cache>/clones/` cannot be read or a clone's directory
/// cannot be opened or locked for another reason than a live holder.
pub fn orphans(cache_dir: &Path) -> Result<Orphans, CloneError> {
    let clones = clones_dir(cache_dir);
    let entries = clone_entries(&clones).map_err(|source| {
        CloneError::Io {
            path: clones.clone(),
            source,
        }
    })?;
    let mut found = Orphans::default();
    for (dir, building) in entries {
        if building {
            found.building.push(dir);
            continue;
        }
        match probe(&dir, true) {
            Ok(Probe::Locked(lock)) => {
                let id = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.parse().ok());
                found.clones.push(OrphanClone { id, dir, lock });
            },
            Ok(Probe::Held | Probe::Gone) => {},
            Err(source) => return Err(CloneError::Io { path: dir, source }),
        }
    }
    Ok(found)
}

/// The details of the runs that hold the live clones under `<cache>/clones/`, in the
/// order of the clones' names, for the notices of a process that waits for them.
///
/// A live clone is one whose directory lock another process holds; a clone whose
/// `holder` file cannot be read is left out. Each clone's lock is probed with a
/// shared lock that is released at once, and any error leaves that clone out, since
/// the result only informs a notice.
#[must_use]
pub fn live_clone_holders(cache_dir: &Path) -> Vec<LockDetails> {
    let Ok(entries) = clone_entries(&clones_dir(cache_dir)) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|(dir, building)| !building && matches!(probe(dir, false), Ok(Probe::Held)))
        .filter_map(|(dir, _)| LockDetails::read(&dir.join(HOLDER_FILE)))
        .collect()
}

/// Builds the clone in `building`: its directory, the copy of `source` as `db/`, and
/// the `holder` file.
fn build(
    copier: &mut Copier,
    source: &Path,
    building: &Path,
    details: &LockDetails,
) -> Result<(), CloneError> {
    fs::create_dir(building).map_err(|error| {
        CloneError::Io {
            path: building.to_path_buf(),
            source: error,
        }
    })?;
    let holder = minicbor::to_vec(details).map_err(|error| {
        CloneError::Encode {
            message: error.to_string(),
        }
    })?;
    let holder_path = building.join(HOLDER_FILE);
    fs::write(&holder_path, holder).map_err(|source| {
        CloneError::Io {
            path: holder_path,
            source,
        }
    })?;
    copier
        .copy_dir(source, &building.join(DATABASE_DIR), Level::Database)
        .map_err(|error| {
            match error {
                CloneError::Interrupted { .. } => {
                    CloneError::Interrupted {
                        path: building.to_path_buf(),
                    }
                },
                other => other,
            }
        })?;
    if copier.stop_after.is_some() {
        return Err(CloneError::Interrupted {
            path: building.to_path_buf(),
        });
    }
    Ok(())
}

/// The state of one clone's copy: the method in force and what it did so far.
struct Copier {
    /// The method in force; a refused reflink turns it into [`CloneMethod::HardLink`].
    method: CloneMethod,
    /// How many files each way made.
    counts: CloneCounts,
    /// How many more files a test lets the copy make before it stops, if any.
    stop_after: Option<usize>,
}

impl Copier {
    /// Copies the directory `source`, at `level` of the database, into the new
    /// directory `target`.
    fn copy_dir(
        &mut self,
        source: &Path,
        target: &Path,
        level: Level,
    ) -> Result<(), CloneError> {
        let io_error = |path: &Path| {
            let path = path.to_path_buf();
            move |source| CloneError::Io { path, source }
        };
        let mode = fs::metadata(source)
            .map_err(io_error(source))?
            .permissions()
            .mode();
        fs::create_dir(target).map_err(io_error(target))?;
        fs::set_permissions(target, fs::Permissions::from_mode(mode)).map_err(io_error(target))?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(source).map_err(io_error(source))? {
            let entry = entry.map_err(io_error(source))?;
            let kind = entry.file_type().map_err(io_error(&entry.path()))?;
            entries.push((entry.file_name(), kind));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, kind) in entries {
            let from = source.join(&name);
            let to = target.join(&name);
            if kind.is_dir() {
                let child = if level == Level::Database && name == TABLES_DIR {
                    Level::Tables
                } else {
                    Level::Other
                };
                self.copy_dir(&from, &to, child)?;
            } else if kind.is_file() {
                if self.stop_after == Some(0) {
                    // `build` names the `.tmp` directory in the error.
                    return Err(CloneError::Interrupted {
                        path: PathBuf::new(),
                    });
                }
                let table = level == Level::Tables
                    && Path::new(&name)
                        .extension()
                        .is_some_and(|extension| extension == TABLE_EXTENSION);
                self.copy_file(&from, &to, table)?;
                self.stop_after = self.stop_after.map(|left| left.saturating_sub(1));
            } else if kind.is_symlink() {
                let link = fs::read_link(&from).map_err(io_error(&from))?;
                symlink(link, &to).map_err(io_error(&to))?;
            } else {
                return Err(CloneError::Unsupported { path: from });
            }
        }
        Ok(())
    }

    /// Makes the file `to` from the regular file `from` by the method in force;
    /// `table` is whether it is a table file that may be hard-linked.
    fn copy_file(
        &mut self,
        from: &Path,
        to: &Path,
        table: bool,
    ) -> Result<(), CloneError> {
        if self.method == CloneMethod::Reflink {
            match reflink(from, to) {
                Ok(()) => {
                    self.counts.reflinked = self.counts.reflinked.saturating_add(1);
                    return Ok(());
                },
                Err(Reflink::Refused) => self.method = CloneMethod::HardLink,
                Err(Reflink::Failed(path, source)) => return Err(CloneError::Io { path, source }),
            }
        }
        if self.method == CloneMethod::HardLink && table && fs::hard_link(from, to).is_ok() {
            self.counts.linked = self.counts.linked.saturating_add(1);
            return Ok(());
        }
        fs::copy(from, to).map_err(|source| {
            CloneError::Io {
                path: from.to_path_buf(),
                source,
            }
        })?;
        self.counts.copied = self.counts.copied.saturating_add(1);
        Ok(())
    }
}

/// Where a directory sits in the database directory that is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The database directory itself.
    Database,
    /// Its table directory, `sstables`, whose `.sst` files may be hard-linked.
    Tables,
    /// Any other directory.
    Other,
}

/// Why a reflink was not made.
enum Reflink {
    /// The file system does not reflink these files; nothing is left at the target.
    Refused,
    /// Another error, on the named path.
    Failed(PathBuf, io::Error),
}

/// Makes `to` a reflink of `from` with `FICLONE`, with the mode of `from`.
fn reflink(
    from: &Path,
    to: &Path,
) -> Result<(), Reflink> {
    let source = File::open(from).map_err(|error| Reflink::Failed(from.to_path_buf(), error))?;
    let mode = source
        .metadata()
        .map_err(|error| Reflink::Failed(from.to_path_buf(), error))?
        .permissions()
        .mode();
    let target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(to)
        .map_err(|error| Reflink::Failed(to.to_path_buf(), error))?;
    // SAFETY: both descriptors are open for the whole call, and `FICLONE` takes the
    // source descriptor as its argument and writes no memory of this process.
    let result = unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    drop(target);
    // The empty target is removed so that the fallback can make the file anew.
    if let Err(removal) = fs::remove_file(to) {
        return Err(Reflink::Failed(to.to_path_buf(), removal));
    }
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY) => {
            Err(Reflink::Refused)
        },
        _ => Err(Reflink::Failed(to.to_path_buf(), error)),
    }
}

/// The switch that lets tests stop a creation part way.
#[cfg(debug_assertions)]
mod hooks {
    use std::cell::Cell;

    thread_local! {
        /// How many files the next creations on this thread may make before they stop.
        pub(super) static STOP_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// How many files a creation on this thread may make before it stops, if a test
    /// set it.
    pub(super) fn stop_after() -> Option<usize> {
        STOP_AFTER.with(Cell::get)
    }
}

/// A release build cannot stop a creation on purpose.
#[cfg(not(debug_assertions))]
mod hooks {
    /// Never set in a release build.
    pub(super) const fn stop_after() -> Option<usize> {
        None
    }
}

/// In builds with `debug_assertions`, which tests use and release builds lack: stops
/// clone creations on the calling thread part way, as if the process had ended
/// there, so tests can check what an interrupted creation leaves.
#[cfg(debug_assertions)]
pub mod testing {
    /// Makes every later creation on the calling thread stop, with
    /// [`CloneError::Interrupted`](super::CloneError::Interrupted) and its `.tmp`
    /// directory left, after it made `files` files of the database copy, or once
    /// the copy is complete when it has fewer; `None` lets creations finish again.
    pub fn stop_after_files(files: Option<usize>) {
        super::hooks::STOP_AFTER.with(|cell| cell.set(files));
    }
}
