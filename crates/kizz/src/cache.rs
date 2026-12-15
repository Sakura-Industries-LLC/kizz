// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `kizz cache` commands: `kizz cache clean`, which removes the entries about
//! files that no longer exist without asking, `kizz cache reset`, which wipes the
//! entries for the tasks under a path, or the whole cache with `--all`, after showing
//! what it will remove and asking for confirmation, and `kizz cache optimize`, which
//! merges the clones that crashed runs left and compacts the database.
//!
//! `clean` and `reset` take `clones.lock` exclusively and then the cache lock, so
//! neither runs while a build or a run is live, and a waiting command says what it
//! is waiting for, as a waiting build does. Each first deletes the orphaned clones
//! unread. `clean` and a path reset remove the markers they wrote, since no clone is
//! live, and end with a full compaction; `reset --all` also removes the clones.
//! `optimize` takes the cache lock alone, with the same notice when it waits, and
//! runs while builds and runs are live: it merges and deletes the orphaned clones as
//! a build's recovery does, removes the markers only when no clone exists, and
//! compacts the whole database. The commands change cache entries only, never
//! project files, with one exception: a reset with `--remove-mirrors` deletes the
//! recorded files of the mirrors whose destination records it removes, before it
//! removes any record.
//!
//! A reset asks on standard error and reads the answer from standard input, so it
//! needs both to be a terminal; without one it refuses to run unless `--yes` is
//! given, which also skips the question. A reset that would leave the files of a
//! mirror without a record needs a choice: `--remove-mirrors` or `--keep-mirrors`,
//! or on a terminal without either, a question that says it leaves them untracked.
//!
//! Every line goes through the `ui` helpers, which drop a write that fails, such
//! as one to a closed pipe, where the `print!` macros would panic ("Kizz never
//! panics"); the command goes on and exits with the status that its work gives.

use std::{
    env,
    io::{self, BufRead as _, IsTerminal as _},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use kizz_core::{MirrorFiles, WorkerPool, all_mirrors, clean as clean_cache, plan_reset};
use kizz_store::{
    CacheIdentity, CacheLock, ClonesLock, CompactionReport, DATABASE_DIR, EntryCounts, FETCH_DIR,
    LockDetails, LockOptions, SCHEMA_VERSION, Store, StoreError, cache_dir_from_env, clones_dir,
    discard_orphans, identity_differences_text, recover,
};

use crate::{
    cli::USAGE_ERROR,
    session::{no_clone_in, recovery_notices},
    ui,
};

/// The error of a reset that has no terminal to ask on and no `--yes`.
const NO_TERMINAL: &str = "refusing to reset the cache without a terminal to ask for \
                           confirmation; pass --yes to reset without asking";

/// The question of a reset.
const QUESTION: &str = "Remove these entries? [y/N]";

/// The question of a reset on a terminal that would leave the files of mirrors
/// without a record and has no mirror option.
const QUESTION_KEEPING: &str =
    "Remove these entries and leave the mirrored files in place, untracked? [y/N]";

/// The error of a reset with both mirror options.
const BOTH_MIRROR_OPTIONS: &str =
    "`--remove-mirrors` and `--keep-mirrors` contradict each other; pass one of them";

/// The error of `--remove-mirrors` on a cache that kizz cannot read as its own.
const NOT_OWN_CACHE: &str = "refusing `--remove-mirrors`: kizz cannot read this cache as its \
                             own, so its paths describe another machine or another kizz; \
                             wipe it without a mirror option";

/// What a reset does with the files of the mirrors whose records it removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MirrorChoice {
    /// Neither option: ask on a terminal, refuse otherwise.
    Ask,
    /// `--remove-mirrors`: delete their recorded files.
    Remove,
    /// `--keep-mirrors`: leave them in place, untracked.
    Keep,
}

impl MirrorChoice {
    /// The choice of the two options; `None` when both are given.
    pub(crate) const fn of(
        remove: bool,
        keep: bool,
    ) -> Option<Self> {
        match (remove, keep) {
            (true, true) => None,
            (true, false) => Some(Self::Remove),
            (false, true) => Some(Self::Keep),
            (false, false) => Some(Self::Ask),
        }
    }
}

/// The error of `kizz cache reset --all` with a path.
const ALL_WITH_PATH: &str = "`kizz cache reset --all` wipes the whole cache and takes no path";

/// What a path reset does to the step records that tasks outside the path also own.
const RESET_KEEPS: &str = "shared with tasks outside it, kept without the tasks under it";

/// What `kizz cache clean` does to the step records it keeps that lose owners.
const CLEAN_KEEPS: &str = "kept without the tasks whose kizz.md no longer exists";

/// Remove the cache entries about files and dependencies that no longer exist,
/// and take the tasks whose `kizz.md` no longer exists out of the owners of the
/// step records it keeps, without asking; then remove the fetch store's content
/// files that no source record references and its leftover temporary files; return
/// the exit status.
///
/// A cache that cannot be located, locked, opened, or cleaned exits with
/// [`USAGE_ERROR`], and so does a clean whose worker pool, which checks the recorded
/// paths, cannot start.
pub(crate) fn clean() -> ExitCode {
    finish(locked(|cache| {
        let pool = WorkerPool::new().map_err(|error| error.to_string())?;
        let store = Store::open(cache).map_err(|error| error.to_string())?;
        let cleaned = clean_cache(&store, &pool).map_err(|error| cannot("clean", &error))?;
        prune_and_compact(&store)?;
        store.close().map_err(|error| error.to_string())?;
        ui::print_line(&format!(
            "checked {}; {} no longer {}",
            ui::count(cleaned.checked, "recorded path"),
            cleaned.gone,
            if cleaned.gone == 1 { "exists" } else { "exist" }
        ));
        if cleaned.removed.is_empty() && cleaned.content_files == 0 && cleaned.temporary_files == 0
        {
            ui::print_line(
                "nothing to remove: no cache entry is about a file that no longer exists",
            );
        } else {
            ui::print_line(&format!(
                "removed {}{}{}",
                entries(&cleaned.removed),
                kept(&cleaned.removed, CLEAN_KEEPS),
                fetch_files(cleaned.content_files, cleaned.temporary_files)
            ));
        }
        Ok(())
    }))
}

/// Wipe the cache entries for the tasks under `path`, relative to the current
/// directory, or under the current directory without it, or the whole cache when
/// `all` is set, after showing what will be removed and asking, unless `yes` is set;
/// do with the files of the mirrors whose records it removes as `mirrors` says;
/// return the exit status.
///
/// A path given with `all`, both mirror options, a missing terminal without `yes`,
/// mirrors that would be left without a choice where none can be asked for,
/// `--remove-mirrors` on a cache that kizz cannot read as its own, a mirror file
/// that cannot be deleted, and a cache that cannot be located, locked, opened, or
/// changed exit with [`USAGE_ERROR`]. A declined confirmation changes nothing and
/// exits with status 0.
pub(crate) fn reset(
    path: Option<&Path>,
    all: bool,
    yes: bool,
    mirrors: Option<MirrorChoice>,
) -> ExitCode {
    if all && path.is_some() {
        return failure(ALL_WITH_PATH);
    }
    let Some(mirrors) = mirrors else {
        return failure(BOTH_MIRROR_OPTIONS);
    };
    let target = match env::current_dir() {
        Ok(cwd) => path.map_or_else(|| cwd.clone(), |path| cwd.join(path)),
        Err(error) => return failure(&format!("cannot read the current directory: {error}")),
    };
    // A path that no longer exists may still have entries, under its lexical form.
    let target = target.canonicalize().unwrap_or(target);
    finish(locked(|cache| {
        if all {
            reset_all(cache, yes, mirrors)
        } else {
            reset_under(cache, &target, yes, mirrors)
        }
    }))
}

/// Optimize the cache: under the cache lock alone, merge and delete the clones that
/// crashed runs left, with the notices of a build's recovery; then, when no clone
/// exists, remove the delete and reset markers; then compact the whole database and
/// print one line with the table counts, the sizes before and after, and the time;
/// return the exit status.
///
/// It does not take `clones.lock`, so it neither waits for a live build or run nor
/// stops one from starting: compacting the canonical database is safe while clones
/// are live, because they hold their own links to its files. A cache without a
/// database, or whose database holds no entry, has nothing to optimize, which exits
/// with status 0. A cache that cannot be located, locked or opened, one that kizz
/// refuses because of its schema version or identity included, and one whose
/// clones cannot be read or whose database cannot be compacted exit with
/// [`USAGE_ERROR`].
pub(crate) fn optimize() -> ExitCode {
    finish(optimize_cache())
}

/// The work of [`optimize`].
fn optimize_cache() -> Result<(), String> {
    let cache: PathBuf = cache_dir_from_env().map_err(|error| error.to_string())?;
    let lock = CacheLock::acquire(&cache, &LockDetails::current(), |holder| {
        ui::print_waiting(&holder.to_string());
    })
    .map_err(|error| error.to_string())?;
    let result = optimize_locked(&cache);
    let released = lock.release().map_err(|error| error.to_string());
    result.and(released)
}

/// The work of [`optimize`] on `cache`, whose cache lock the caller holds.
fn optimize_locked(cache: &Path) -> Result<(), String> {
    let nothing = || {
        ui::print_line(&format!(
            "the cache at `{}` is empty; nothing to optimize",
            cache.display()
        ));
    };
    if !cache.join(DATABASE_DIR).is_dir() {
        nothing();
        return Ok(());
    }
    let store = Store::open(cache).map_err(|error| error.to_string())?;
    let recovered = recover(cache, &store);
    let recovery = match recovered {
        Ok(recovery) => recovery,
        Err(error) => {
            let _closed = store.close();
            return Err(error.to_string());
        },
    };
    for notice in recovery_notices(&recovery) {
        ui::print_cache_notice(&notice);
    }
    store.close().map_err(|error| error.to_string())?;
    if Store::inventory(cache)
        .map_err(|error| cannot("read", &error))?
        .entries
        .is_empty()
    {
        nothing();
        return Ok(());
    }
    let store = Store::open(cache).map_err(|error| error.to_string())?;
    let compacted = compact_canonical(cache, &store);
    let closed = store.close().map_err(|error| error.to_string());
    let report = compacted?;
    closed?;
    ui::print_line(&optimized_text(&report));
    Ok(())
}

/// Removes every marker of `store` when `<cache>/clones/` holds no clone, then
/// compacts the whole database.
fn compact_canonical(
    cache: &Path,
    store: &Store,
) -> Result<CompactionReport, String> {
    if no_clone_in(&clones_dir(cache)) {
        store
            .prune_markers()
            .map_err(|error| cannot("change", &error))?;
    }
    store.compact().map_err(|error| cannot("compact", &error))
}

/// The line of `kizz cache optimize`, such as
/// `cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s`.
fn optimized_text(report: &CompactionReport) -> String {
    format!(
        "cache optimized: {} → {}, {} → {}, {}",
        ui::count(report.before.total, "table"),
        report.after.total,
        size_text(report.before.disk_bytes),
        size_text(report.after.disk_bytes),
        seconds_text(report.elapsed)
    )
}

/// `bytes` in decimal units with one decimal, such as `16.1 MB`; below 1000, in
/// bytes, such as `512 B`.
fn size_text(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut divisor: u128 = 1000;
    let mut unit = "kB";
    for next in ["MB", "GB", "TB", "PB", "EB"] {
        if u128::from(bytes) < divisor.saturating_mul(1000) {
            break;
        }
        divisor = divisor.saturating_mul(1000);
        unit = next;
    }
    // Tenths, rounded half up, in integers that cannot overflow in u128.
    let tenths = u128::from(bytes)
        .saturating_mul(10)
        .saturating_add(divisor / 2)
        .checked_div(divisor)
        .unwrap_or_default();
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

/// `elapsed` in seconds with two decimals, such as `0.21s`.
fn seconds_text(elapsed: Duration) -> String {
    let hundredths = elapsed.as_millis().saturating_add(5) / 10;
    format!("{}.{:02}s", hundredths / 100, hundredths % 100)
}

/// Wipe the whole cache in `cache`, whatever its schema version and identity, after
/// asking unless `yes` is set; a cache of another version or identity, or of this
/// version without an identity, says so before the question. The mirrors of a
/// cache that kizz reads as its own follow `mirrors`; another cache needs no mirror
/// option and refuses `--remove-mirrors`, since its paths describe another machine.
fn reset_all(
    cache: &Path,
    yes: bool,
    mirrors: MirrorChoice,
) -> Result<(), String> {
    let inventory = Store::inventory(cache).map_err(|error| cannot("read", &error))?;
    let other_version = inventory
        .schema_version
        .filter(|version| *version != SCHEMA_VERSION);
    let differences = inventory
        .identity
        .as_ref()
        .map_or_default(|stored| stored.differences(&CacheIdentity::current()));
    let missing_identity =
        inventory.schema_version == Some(SCHEMA_VERSION) && inventory.identity.is_none();
    let own = inventory.schema_version == Some(SCHEMA_VERSION)
        && inventory.identity.is_some()
        && differences.is_empty();
    if !own && inventory.schema_version.is_some() && mirrors == MirrorChoice::Remove {
        return Err(NOT_OWN_CACHE.to_owned());
    }
    if inventory.entries.is_empty()
        && other_version.is_none()
        && differences.is_empty()
        && !missing_identity
        && !inventory.fetch_dir
    {
        ui::print_line(&format!(
            "the cache at `{}` is empty; nothing to remove",
            cache.display()
        ));
        return Ok(());
    }
    let left = if own && inventory.entries.destinations != 0 {
        let store = Store::open(cache).map_err(|error| error.to_string())?;
        let all = all_mirrors(&store).map_err(|error| cannot("read", &error))?;
        store.close().map_err(|error| error.to_string())?;
        left_behind(all)
    } else {
        Vec::new()
    };
    ui::print_line(&format!(
        "kizz cache reset --all wipes the whole cache at `{}`: {}",
        cache.display(),
        tasks_and_entries(&inventory.entries)
    ));
    if let Some(version) = other_version {
        ui::print_line(&format!(
            "the cache has schema version {version}, and this kizz uses schema version \
             {SCHEMA_VERSION}"
        ));
    }
    if !differences.is_empty() {
        ui::print_line(&format!(
            "the cache belongs to another machine or user: {}",
            identity_differences_text(&differences)
        ));
    }
    if missing_identity {
        ui::print_line(
            "the cache has no cache identity, so kizz cannot tell which machine and user it \
             belongs to",
        );
    }
    if inventory.fetch_dir {
        ui::print_line(&format!(
            "the reset also removes the fetched content in `{}`",
            cache.join(FETCH_DIR).display()
        ));
    }
    if !confirm_with_mirrors(yes, mirrors, &left)? {
        ui::print_line("reset declined; nothing was removed");
        return Ok(());
    }
    remove_mirror_files(mirrors, &left)?;
    Store::wipe(cache).map_err(|error| cannot("wipe", &error))?;
    ui::print_line(&format!(
        "wiped the whole cache: removed {}{}",
        entries(&inventory.entries),
        if inventory.fetch_dir {
            ", and the fetched content"
        } else {
            ""
        }
    ));
    Ok(())
}

/// Wipe the entries in `cache` for the tasks under `dir`, and take those tasks out
/// of the owners of the step records that tasks outside it also own, after asking
/// unless `yes` is set; remove the destination records of the mirrors at `dir` and
/// under it, whose files follow `mirrors`. A reset whose only change is to owners
/// describes it and asks like any other.
fn reset_under(
    cache: &Path,
    dir: &Path,
    yes: bool,
    mirrors: MirrorChoice,
) -> Result<(), String> {
    let store = Store::open(cache).map_err(|error| error.to_string())?;
    let plan = plan_reset(&store, dir).map_err(|error| cannot("read", &error))?;
    let counts = plan.counts();
    if counts.is_empty() {
        // A clone may hold entries under the directory that the canonical database
        // lacks, so even an empty reset writes the reset marker of its directory.
        plan.apply(&store)
            .map_err(|error| cannot("change", &error))?;
        prune_and_compact(&store)?;
        ui::print_line(&format!(
            "the cache has no entries for tasks under `{}`; nothing to remove",
            plan.dir().display()
        ));
        return store.close().map_err(|error| error.to_string());
    }
    ui::print_line(&format!(
        "kizz cache reset wipes every entry for the tasks under `{}`: {}{}",
        plan.dir().display(),
        tasks_and_entries(&counts),
        kept(&counts, RESET_KEEPS)
    ));
    let left = left_behind(plan.mirrors().to_vec());
    if !confirm_with_mirrors(yes, mirrors, &left)? {
        ui::print_line("reset declined; nothing was removed");
        return store.close().map_err(|error| error.to_string());
    }
    remove_mirror_files(mirrors, &left)?;
    plan.apply(&store)
        .map_err(|error| cannot("change", &error))?;
    prune_and_compact(&store)?;
    store.close().map_err(|error| error.to_string())?;
    ui::print_line(&format!(
        "removed {}{}",
        entries(&counts),
        kept(&counts, RESET_KEEPS)
    ));
    Ok(())
}

/// Removes the delete and reset markers that `kizz cache clean` or a path reset
/// just wrote, since no clone exists to carry an older value back, and then
/// compacts the whole database, which sets `meta/last-compacted`.
fn prune_and_compact(store: &Store) -> Result<(), String> {
    store
        .prune_markers()
        .map_err(|error| cannot("change", &error))?;
    store.compact().map_err(|error| cannot("compact", &error))?;
    Ok(())
}

/// The mirrors of `mirrors` that would leave files or directories behind.
fn left_behind(mirrors: Vec<MirrorFiles>) -> Vec<MirrorFiles> {
    mirrors
        .into_iter()
        .filter(MirrorFiles::leaves_files)
        .collect()
}

/// Lists the mirrors of `left`, says what the reset does with their files as
/// `mirrors` says, and returns whether the reset may go ahead, as [`confirm`]
/// does. With no mirror left, it only confirms. Without a mirror option, a reset
/// that cannot ask, because of `yes` or for want of a terminal, is refused with a
/// message that names both options; on a terminal it asks whether to remove the
/// entries and leave the mirrored files untracked.
///
/// # Errors
///
/// The refusal, and the errors of [`confirm`].
fn confirm_with_mirrors(
    yes: bool,
    mirrors: MirrorChoice,
    left: &[MirrorFiles],
) -> Result<bool, String> {
    if left.is_empty() {
        return confirm(yes, QUESTION);
    }
    if mirrors == MirrorChoice::Remove {
        let refused: Vec<String> = left
            .iter()
            .filter(|mirror| !mirror.rejected().is_empty())
            .map(|mirror| {
                format!(
                    "the mirror `{}` from `{}`: {}",
                    mirror.dir().display(),
                    mirror.source(),
                    mirror.rejected().join(", ")
                )
            })
            .collect();
        if !refused.is_empty() {
            return Err(format!(
                "--remove-mirrors stopped before any change, because the fetch store names \
                 paths that are rejected: {}; a path in a mirror is relative, with no `.` or \
                 `..` component, no empty segment, and no NUL, newline or backslash",
                refused.join("; ")
            ));
        }
    }
    ui::print_line(&format!(
        "the reset removes the {} of {} whose files are in the project:",
        if left.len() == 1 {
            "destination record"
        } else {
            "destination records"
        },
        ui::count(left.len(), "mirror")
    ));
    for mirror in left {
        describe_mirror(mirror);
    }
    match mirrors {
        MirrorChoice::Remove => {
            ui::print_line(
                "--remove-mirrors deletes their recorded files, changed ones included, and the \
                 directories that the fetch created and that end up empty; files that no fetch \
                 wrote stay",
            );
            confirm(yes, QUESTION)
        },
        MirrorChoice::Keep => {
            ui::print_line("--keep-mirrors leaves their files in place, untracked");
            confirm(yes, QUESTION)
        },
        MirrorChoice::Ask => {
            if yes || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                return Err(mirror_choice_needed(left.len()));
            }
            confirm(yes, QUESTION_KEEPING)
        },
    }
}

/// The error of a reset that would leave the files of `count` mirrors without a
/// record and cannot ask what to do with them.
fn mirror_choice_needed(count: usize) -> String {
    format!(
        "the reset would leave the files of {} without a record; pass --remove-mirrors to \
         delete them or --keep-mirrors to leave them in place, untracked",
        ui::count(count, "mirror")
    )
}

/// Prints the lines that describe `mirror`: its directory, its source, how many of
/// its recorded files are unchanged and changed and how many created directories
/// end up empty, then each file changed since it was fetched.
fn describe_mirror(mirror: &MirrorFiles) {
    ui::print_line(&format!(
        "  `{}` from `{}`: {} as fetched, {} changed since fetched, {} that the fetch created",
        mirror.dir().display(),
        mirror.source(),
        ui::count(mirror.unchanged().len(), "recorded file"),
        mirror.changed().len(),
        ui::count_as(mirror.emptied().len(), "directory", "directories")
    ));
    for path in mirror.changed() {
        ui::print_line(&format!("    changed since fetched: `{}`", path.display()));
    }
    for problem in mirror.rejected() {
        ui::print_line(&format!("    rejected, never deleted: {problem}"));
    }
}

/// With `--remove-mirrors` and mirrors in `left`, deletes their files, before any
/// record is removed, and says how many it deleted; otherwise does nothing and
/// says nothing.
///
/// # Errors
///
/// A message that names the path that could not be deleted, what was deleted before
/// it, and that no cache entry was removed, so the records still list what remains.
fn remove_mirror_files(
    mirrors: MirrorChoice,
    left: &[MirrorFiles],
) -> Result<(), String> {
    if mirrors != MirrorChoice::Remove || left.is_empty() {
        return Ok(());
    }
    let (mut files, mut dirs) = (0_usize, 0_usize);
    for mirror in left {
        match mirror.remove() {
            Ok(removed) => {
                files = files.saturating_add(removed.files);
                dirs = dirs.saturating_add(removed.dirs);
            },
            Err(error) => {
                return Err(format!(
                    "{error}; deleted {} and {} before it; no cache entry was removed, so the \
                     mirrors' destination records still list the files that remain",
                    ui::count(files.saturating_add(error.removed.files), "mirrored file"),
                    ui::count_as(
                        dirs.saturating_add(error.removed.dirs),
                        "directory",
                        "directories"
                    )
                ));
            },
        }
    }
    ui::print_line(&format!(
        "deleted {} and {} of {}",
        ui::count(files, "mirrored file"),
        ui::count_as(dirs, "directory", "directories"),
        ui::count(left.len(), "mirror")
    ));
    Ok(())
}

/// Whether the reset may go ahead: at once with `yes`; otherwise only when standard
/// input and standard error are a terminal and the answer to `question` is yes.
/// The question is written and flushed through [`ui::print_question`], which drops
/// a write that fails instead of panicking as the `print!` macros would.
///
/// # Errors
///
/// [`NO_TERMINAL`] without a terminal, and a message when the answer cannot be
/// read.
fn confirm(
    yes: bool,
    question: &str,
) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(NO_TERMINAL.to_owned());
    }
    ui::print_question(question);
    let mut answer = String::new();
    io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read the confirmation: {error}"))?;
    Ok(is_yes(&answer))
}

/// Whether `answer` is a yes: `y` or `yes` in any case, around white space.
fn is_yes(answer: &str) -> bool {
    let answer = answer.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

/// The number of tasks and then the entries of `counts`.
fn tasks_and_entries(counts: &EntryCounts) -> String {
    format!("{}; {}", ui::count(counts.tasks, "task"), entries(counts))
}

/// The entries of `counts`, family by family; the families of the fetch store only
/// when there are any of them, so a cache that never fetched anything reads as it
/// did before the fetch store.
fn entries(counts: &EntryCounts) -> String {
    let mut families = vec![
        ui::count(counts.steps, "step record"),
        ui::count(counts.positions, "step position"),
        ui::count(counts.task_records, "task record"),
        ui::count_as(
            counts.orders,
            "learned-order entry",
            "learned-order entries",
        ),
        ui::count_as(counts.writers, "last-writer entry", "last-writer entries"),
    ];
    if counts.sources != 0 {
        families.push(ui::count(counts.sources, "source record"));
    }
    if counts.destinations != 0 {
        families.push(ui::count(counts.destinations, "destination record"));
    }
    families.join(", ")
}

/// The content files and temporary files of the fetch store that `kizz cache clean`
/// removed, after a semicolon; nothing when there are none.
fn fetch_files(
    content_files: usize,
    temporary_files: usize,
) -> String {
    if content_files == 0 && temporary_files == 0 {
        String::new()
    } else {
        format!(
            "; {} that no source record references and {} from the fetch store",
            ui::count(content_files, "content file"),
            ui::count(temporary_files, "temporary file")
        )
    }
}

/// The step records of `counts` that are kept but lose owners, as `what` says what
/// happens to them, after a semicolon; nothing when there are none.
fn kept(
    counts: &EntryCounts,
    what: &str,
) -> String {
    if counts.shared_steps == 0 {
        String::new()
    } else {
        format!("; {} {what}", ui::count(counts.shared_steps, "step record"))
    }
}

/// Run `work` on the cache directory under `clones.lock`, taken exclusively, and the
/// cache lock, in that order, saying what it waits for while other processes hold
/// them (the live clones' holders, then the holder of the cache lock), and release
/// both afterwards. Before `work` reads the database, every orphaned clone is
/// deleted unread, with a line that says how many when there are any.
fn locked(work: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let cache: PathBuf = cache_dir_from_env().map_err(|error| error.to_string())?;
    let clones = ClonesLock::exclusive(&cache, LockOptions::default(), |holders| {
        for holder in holders {
            ui::print_waiting(&holder.to_string());
        }
    })
    .map_err(|error| error.to_string())?;
    let lock = CacheLock::acquire(&cache, &LockDetails::current(), |holder| {
        ui::print_waiting(&holder.to_string());
    })
    .map_err(|error| error.to_string())?;
    let result = discard(&cache).and_then(|()| work(&cache));
    let released = lock.release().map_err(|error| error.to_string());
    drop(clones);
    result.and(released)
}

/// Deletes, unread and without merging, every orphaned clone of `cache` and every
/// unfinished one, and says how many when any.
///
/// # Errors
///
/// A message when `<cache>/clones/` cannot be read or a clone cannot be deleted;
/// the command then reads and changes nothing, since a clone left behind could
/// bring back values that its markers no longer stop.
fn discard(cache: &Path) -> Result<(), String> {
    let discarded = discard_orphans(cache).map_err(|error| error.to_string())?;
    if !discarded.removed.is_empty() {
        ui::print_line(&format!(
            "deleted {} of the cache without merging",
            ui::count(discarded.removed.len(), "orphaned clone")
        ));
    }
    match discarded.failed.first() {
        Some(error) => {
            Err(format!(
                "cannot delete an orphaned clone of the cache: {error}"
            ))
        },
        None => Ok(()),
    }
}

/// The message for a cache that cannot be changed or read as `action` says.
fn cannot(
    action: &str,
    error: &StoreError,
) -> String {
    format!("cannot {action} the cache: {error}")
}

/// The exit status of `result`, printing its error.
fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => failure(&message),
    }
}

/// Print `message` as an error and return the usage-error status.
fn failure(message: &str) -> ExitCode {
    ui::print_error(message);
    ExitCode::from(USAGE_ERROR)
}

/// Unit tests for the answers and the descriptions of entries.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::time::Duration;

    use kizz_store::{CompactionReport, EntryCounts, TableCounts};

    use super::{
        CLEAN_KEEPS, MirrorChoice, RESET_KEEPS, entries, fetch_files, is_yes, kept,
        mirror_choice_needed, optimized_text, seconds_text, size_text, tasks_and_entries,
    };

    /// Sizes are whole bytes below 1000 and otherwise one decimal of the largest
    /// decimal unit that is at most the size, rounded half up; times are seconds with
    /// two decimals; the line of `kizz cache optimize` joins them.
    #[test]
    fn optimize_line_formats_sizes_and_times() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(999), "999 B");
        assert_eq!(size_text(1000), "1.0 kB");
        assert_eq!(size_text(1049), "1.0 kB");
        assert_eq!(size_text(1050), "1.1 kB");
        assert_eq!(size_text(16_100_000), "16.1 MB");
        assert_eq!(size_text(15_849_999), "15.8 MB");
        assert_eq!(size_text(2_000_000_000), "2.0 GB");
        assert_eq!(size_text(u64::MAX), "18.4 EB");
        assert_eq!(seconds_text(Duration::from_millis(0)), "0.00s");
        assert_eq!(seconds_text(Duration::from_millis(214)), "0.21s");
        assert_eq!(seconds_text(Duration::from_millis(215)), "0.22s");
        assert_eq!(seconds_text(Duration::from_millis(12_345)), "12.35s");
        let report = |before: usize| {
            CompactionReport {
                before: TableCounts {
                    level0: before,
                    total: before,
                    disk_bytes: 16_100_000,
                },
                after: TableCounts {
                    level0: 0,
                    total: 1,
                    disk_bytes: 15_800_000,
                },
                elapsed: Duration::from_millis(210),
            }
        };
        assert_eq!(
            optimized_text(&report(4)),
            "cache optimized: 4 tables → 1, 16.1 MB → 15.8 MB, 0.21s"
        );
        assert_eq!(
            optimized_text(&report(1)),
            "cache optimized: 1 table → 1, 16.1 MB → 15.8 MB, 0.21s"
        );
    }

    /// Each mirror option alone is its choice, neither asks, and both together are
    /// no choice; the refusal of a reset that cannot ask names both options.
    #[test]
    fn mirror_options_choose_once() {
        assert_eq!(MirrorChoice::of(true, false), Some(MirrorChoice::Remove));
        assert_eq!(MirrorChoice::of(false, true), Some(MirrorChoice::Keep));
        assert_eq!(MirrorChoice::of(false, false), Some(MirrorChoice::Ask));
        assert_eq!(MirrorChoice::of(true, true), None);
        let message = mirror_choice_needed(2);
        assert!(message.contains("2 mirrors"), "{message}");
        assert!(
            message.contains("--remove-mirrors") && message.contains("--keep-mirrors"),
            "{message}"
        );
    }

    /// `y` and `yes` in any case confirm; anything else, an empty answer included,
    /// declines.
    #[test]
    fn only_yes_confirms() {
        for answer in ["y\n", "Y", " yes \n", "YES", "Yes\r\n"] {
            assert!(is_yes(answer), "{answer:?}");
        }
        for answer in ["", "\n", "n", "no", "yes please", "y y", "ok"] {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }

    /// The description counts the tasks and every family, singular and plural, and
    /// the step records that are kept but lose owners only when there are any.
    #[test]
    fn descriptions_count_every_family() {
        let counts = EntryCounts {
            tasks: 2,
            steps: 3,
            shared_steps: 0,
            positions: 1,
            task_records: 2,
            orders: 1,
            writers: 0,
            sources: 0,
            destinations: 0,
        };
        assert_eq!(
            tasks_and_entries(&counts),
            "2 tasks; 3 step records, 1 step position, 2 task records, 1 learned-order entry, \
             0 last-writer entries"
        );
        assert_eq!(kept(&counts, RESET_KEEPS), "");
        assert_eq!(
            entries(&EntryCounts::default()),
            "0 step records, 0 step positions, 0 task records, 0 learned-order entries, 0 \
             last-writer entries"
        );
        let shared = EntryCounts {
            tasks: 1,
            shared_steps: 1,
            ..EntryCounts::default()
        };
        assert!(!shared.is_empty());
        assert_eq!(
            format!(
                "{}{}",
                tasks_and_entries(&shared),
                kept(&shared, RESET_KEEPS)
            ),
            "1 task; 0 step records, 0 step positions, 0 task records, 0 learned-order \
             entries, 0 last-writer entries; 1 step record shared with tasks outside it, kept \
             without the tasks under it"
        );
        assert_eq!(
            kept(
                &EntryCounts {
                    shared_steps: 2,
                    ..EntryCounts::default()
                },
                CLEAN_KEEPS
            ),
            "; 2 step records kept without the tasks whose kizz.md no longer exists"
        );
    }

    /// The families of the fetch store are counted only when there are any, singular
    /// and plural, and so are the fetch store's files that a clean removed.
    #[test]
    fn fetch_store_entries_and_files_are_counted_when_there_are_any() {
        let one = EntryCounts {
            sources: 1,
            destinations: 1,
            ..EntryCounts::default()
        };
        assert!(!one.is_empty());
        assert_eq!(
            entries(&one),
            "0 step records, 0 step positions, 0 task records, 0 learned-order entries, 0 \
             last-writer entries, 1 source record, 1 destination record"
        );
        assert_eq!(
            entries(&EntryCounts {
                destinations: 2,
                ..EntryCounts::default()
            }),
            "0 step records, 0 step positions, 0 task records, 0 learned-order entries, 0 \
             last-writer entries, 2 destination records"
        );
        assert_eq!(fetch_files(0, 0), "");
        assert_eq!(
            fetch_files(1, 0),
            "; 1 content file that no source record references and 0 temporary files from the \
             fetch store"
        );
        assert_eq!(
            fetch_files(2, 1),
            "; 2 content files that no source record references and 1 temporary file from the \
             fetch store"
        );
    }
}
