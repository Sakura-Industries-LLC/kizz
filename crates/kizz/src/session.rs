// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The start and the end that `kizz build` and `kizz run` share: each builds
//! against a private clone of the canonical database and merges it back when it
//! ends ("Cache clones").
//!
//! [`start`]:
//!
//! 1. Take `clones.lock` shared, then `kizz.lock`, printing the waiting notice while
//!    another process holds it.
//! 2. Open the canonical store, which creates it and checks its schema version and
//!    identity; recover every clone that no process holds (merge, then delete), with a
//!    notice for each clone that was dropped or left; close the store. Opening and
//!    closing it before every clone also lets `SurrealKV` remove table files that its
//!    manifest does not list, which a hard-link clone must never share.
//! 3. Clone the database, release `kizz.lock`, and open the clone as a journaling store,
//!    with the shared `fetch/` and `outputs/` of the cache.
//!
//! [`Session::end`], on a normal exit and after a handled Ctrl-C: close the clone's
//! store; take `kizz.lock`; open the canonical store; finish the clone (merge,
//! sync, delete); run the compaction check, pruning the markers when no clone is
//! left; close; release `kizz.lock`, then `clones.lock`. A merge that fails prints
//! `this run's results were not merged into the cache yet: <reason>`, or the notice
//! of a dropped clone, and leaves the exit status as the build's own. An error
//! before the clone exists is the usage error that it always was.
//!
//! A process that ends without reaching [`Session::end`] (`SIGTERM`, `SIGKILL`, a
//! stack overflow) leaves its clone, which the kernel unlocks, as an orphan that the
//! next build or run recovers.
//!
//! In builds with `debug_assertions` only, which tests use, the variable
//! [`FAIL_MERGE`] makes the merge of the own clone stop before its first journal
//! entry, as a temporary failure would.

use std::{
    error::Error,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use kizz_store::{
    CacheClone, CacheLock, ClonesLock, FinishFailure, FinishOutcome, Finished, LockDetails,
    LockOptions, MAX_MERGE_ATTEMPTS, Recovery, Store, clones_dir, create_clone, finish, recover,
};

#[cfg(debug_assertions)]
use crate::environment::FAIL_MERGE;
use crate::{build::worse, ui};

/// A build or a run against its clone: the locks it holds, the clone, and the
/// clone's open store.
#[derive(Debug)]
pub(crate) struct Session {
    /// The cache directory.
    cache: PathBuf,
    /// The details of this process, which the lock files and the clone's `holder`
    /// file hold.
    details: LockDetails,
    /// The shared hold of `clones.lock`, released last.
    clones_lock: ClonesLock,
    /// The run's own clone, whose directory lock it holds.
    clone: CacheClone,
    /// The clone's database, opened as a journaling store.
    store: Store,
}

/// Starts a build or a run on the cache in `cache`, as the module says, and
/// returns its session.
///
/// # Errors
///
/// The message of the error that stopped it: a lock that cannot be taken, a
/// canonical store that cannot be used, a recovery that cannot read the clones, or
/// a clone that cannot be made or opened. No clone of this process is left then.
pub(crate) fn start(cache: &Path) -> Result<Session, String> {
    let details = LockDetails::current();
    // The holder is reported once across both locks: a cache command that holds
    // `clones.lock` exclusively also holds `kizz.lock`, whose details name it.
    let mut reported: Option<LockDetails> = None;
    let mut report = |holder: &LockDetails| {
        if reported.as_ref() != Some(holder) {
            ui::print_waiting(&holder.to_string());
            reported = Some(holder.clone());
        }
    };
    let clones_lock = ClonesLock::shared_with(cache, LockOptions::default(), &mut report)
        .map_err(|error| error.to_string())?;
    let lock =
        CacheLock::acquire(cache, &details, &mut report).map_err(|error| error.to_string())?;
    let canonical = Store::open(cache).map_err(|error| error.to_string())?;
    let recovered = recover(cache, &canonical);
    let closed = canonical.close();
    let recovery = recovered.map_err(|error| error.to_string())?;
    for notice in recovery_notices(&recovery) {
        ui::print_cache_notice(&notice);
    }
    closed.map_err(|error| error.to_string())?;
    let clone = create_clone(cache, &details).map_err(|error| error.to_string())?;
    if let Err(error) = lock.release() {
        // The lock is released anyway; the file is taken over by the next process.
        ui::print_error(&error.to_string());
    }
    let store = match Store::open_clone(cache, &clone.database_dir()) {
        Ok(store) => store,
        Err(error) => {
            let message = error.to_string();
            if let Err(deleted) = clone.delete() {
                ui::print_error(&cause_text(&deleted));
            }
            return Err(message);
        },
    };
    Ok(Session {
        cache: cache.to_path_buf(),
        details,
        clones_lock,
        clone,
        store,
    })
}

impl Session {
    /// The clone's store, which the build or the run uses as it uses any store.
    pub(crate) const fn store(&self) -> &Store {
        &self.store
    }

    /// Ends the session as the module says, and returns the exit status: `status`,
    /// the build's or the run's own, made worse only when the clone's store cannot
    /// be closed or `kizz.lock` cannot be released. A merge that fails changes it
    /// not.
    pub(crate) fn end(
        self,
        status: u8,
    ) -> u8 {
        let Self {
            cache,
            details,
            clones_lock,
            clone,
            store,
        } = self;
        let mut status = status;
        if let Err(error) = store.close() {
            ui::print_error(&error.to_string());
            status = worse(status);
        }
        let lock = match CacheLock::acquire(&cache, &details, |holder| {
            ui::print_waiting(&holder.to_string());
        }) {
            Ok(lock) => lock,
            Err(error) => {
                ui::print_cache_notice(&not_merged(&cause_text(&error), &clone.dir));
                drop(clone);
                drop(clones_lock);
                return status;
            },
        };
        match Store::open(&cache) {
            Ok(canonical) => {
                let finished = finish_own(clone, &canonical);
                for notice in own_notices(&finished) {
                    ui::print_cache_notice(&notice);
                }
                let no_clone_exists = no_clone_in(&clones_dir(&cache));
                if let Err(error) = canonical.compact_if_due(no_clone_exists) {
                    ui::print_cache_notice(&format!(
                        "cannot compact the cache database: {}",
                        cause_text(&error)
                    ));
                }
                if let Err(error) = canonical.close() {
                    ui::print_cache_notice(&format!(
                        "cannot close the cache database after the merge: {}",
                        cause_text(&error)
                    ));
                }
            },
            Err(error) => {
                ui::print_cache_notice(&not_merged(&cause_text(&error), &clone.dir));
                drop(clone);
            },
        }
        if let Err(error) = lock.release() {
            ui::print_error(&error.to_string());
            status = worse(status);
        }
        drop(clones_lock);
        status
    }
}

/// Finishes the run's own clone into `canonical`; in builds with
/// `debug_assertions`, [`FAIL_MERGE`] makes its merge stop before its first entry.
fn finish_own(
    clone: CacheClone,
    canonical: &Store,
) -> Finished {
    #[cfg(debug_assertions)]
    {
        let fail = std::env::var_os(FAIL_MERGE).is_some();
        if fail {
            kizz_store::merge::testing::stop_after_entries(Some(0));
        }
        let finished = finish(clone, canonical);
        if fail {
            kizz_store::merge::testing::stop_after_entries(None);
        }
        finished
    }
    #[cfg(not(debug_assertions))]
    finish(clone, canonical)
}

/// Whether the directory of clones `clones` holds no entry at all; a directory that
/// is missing holds none, and one that cannot be read is taken to hold some, so the
/// markers stay.
pub(crate) fn no_clone_in(clones: &Path) -> bool {
    match fs::read_dir(clones) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// `error` with each of its causes, joined by `: `.
fn cause_text(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let _written = write!(text, ": {cause}");
        source = cause.source();
    }
    text
}

/// The notice of the run's own results that were not merged for `reason`, and stay
/// in the clone `dir`.
fn not_merged(
    reason: &str,
    dir: &Path,
) -> String {
    format!(
        "this run's results were not merged into the cache yet: {reason}; they stay in `{}`, which the next build or run merges",
        dir.display()
    )
}

/// The notices of a [`Recovery`]: one for each orphaned clone that was dropped,
/// left, or not deleted, and one for each unfinished clone that could not be
/// deleted. A clone merged and deleted gets none.
pub(crate) fn recovery_notices(recovery: &Recovery) -> Vec<String> {
    let mut notices: Vec<String> = recovery
        .clones
        .iter()
        .filter_map(|finished| notice(finished, false))
        .collect();
    notices.extend(recovery.building.failed.iter().map(|error| {
        format!(
            "cannot delete an unfinished clone of the cache: {}",
            cause_text(error)
        )
    }));
    notices
}

/// The notices of the run's own clone, as [`notice`] gives them.
fn own_notices(finished: &Finished) -> Vec<String> {
    notice(finished, true).into_iter().collect()
}

/// The notice of `finished`, the run's own clone when `own`, else an orphan that a
/// recovery found; `None` for a clone that was merged and deleted. A notice names
/// the clone's directory, and every notice of a failure names its cause.
fn notice(
    finished: &Finished,
    own: bool,
) -> Option<String> {
    let dir = finished.dir.display();
    let subject = if own {
        "this run's results".to_owned()
    } else {
        match &finished.holder {
            Some(holder) => format!("the results that an earlier run ({holder}) left in `{dir}`"),
            None => format!("the results that an earlier run left in `{dir}`"),
        }
    };
    let deletion = finished.delete_error.as_ref().map(|error| {
        format!(
            "; its clone `{dir}` could not be deleted: {}, and a later build or run tries again",
            cause_text(error)
        )
    });
    let text = match &finished.outcome {
        FinishOutcome::Merged(_) => {
            format!("{subject} were merged into the cache{}", deletion?)
        },
        FinishOutcome::Dropped(mismatch) => {
            format!(
                "{subject} were dropped, not merged into the cache: {mismatch}{}",
                deletion.unwrap_or_default()
            )
        },
        FinishOutcome::Left { attempts, reason } => {
            let attempt = match reason {
                FinishFailure::Count(_) => "the attempt could not be counted".to_owned(),
                _ => format!("attempt {attempts} of {MAX_MERGE_ATTEMPTS}"),
            };
            format!(
                "{subject} were not merged into the cache yet: {} ({attempt}); they stay in `{dir}`, which the \
                 next build or run merges",
                cause_text(reason)
            )
        },
        FinishOutcome::GaveUp { attempts, reason } => {
            let last = reason
                .as_ref()
                .map_or_default(|reason| format!("; the last failure: {}", cause_text(reason)));
            format!(
                "{subject} were dropped, not merged into the cache, after {attempts} failed attempts{last}{}",
                deletion.unwrap_or_default()
            )
        },
    };
    Some(text)
}

/// Unit tests of the notices.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use std::{
        io,
        path::{Path, PathBuf},
    };

    use kizz_store::{
        CloneError, FinishFailure, FinishOutcome, Finished, MergeReport, Mismatch, Recovery,
    };

    use super::{no_clone_in, notice, recovery_notices};

    /// The directory of the clones of the tests.
    fn dir() -> PathBuf {
        PathBuf::from("/cache/clones/0190")
    }

    /// A finish of [`dir`] with `outcome` and `delete_error`.
    fn finished(
        outcome: FinishOutcome,
        delete_error: Option<CloneError>,
    ) -> Finished {
        Finished {
            dir: dir(),
            holder: None,
            outcome,
            delete_error,
        }
    }

    /// An I/O error of `path` that says "denied".
    fn io_error(path: &str) -> CloneError {
        CloneError::Io {
            path: PathBuf::from(path),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        }
    }

    /// A merged and deleted clone gets no notice; one that could not be deleted
    /// names its directory and the cause.
    #[test]
    fn a_merged_clone_gets_a_notice_only_when_it_stays() {
        let merged = finished(FinishOutcome::Merged(MergeReport::default()), None);
        assert_eq!(notice(&merged, true), None);
        let stays = finished(
            FinishOutcome::Merged(MergeReport::default()),
            Some(io_error("/cache/clones/0190/db")),
        );
        let text = notice(&stays, true).unwrap_or_default();
        assert!(
            text.starts_with(
                "this run's results were merged into the cache; its clone `/cache/clones/0190`"
            ),
            "{text}"
        );
        assert!(
            text.ends_with(
                "an I/O operation on `/cache/clones/0190/db` in the cache's clones failed: denied, \
                 and a later build or run tries again"
            ),
            "{text}"
        );
    }

    /// A clone left for a later attempt says that the results were not merged yet,
    /// with the cause and where they stay; a count that cannot be written names the
    /// file and its cause.
    #[test]
    fn a_left_clone_names_the_cause_and_the_directory() {
        let left = finished(
            FinishOutcome::Left {
                attempts: 1,
                reason: FinishFailure::Count(io_error("/cache/clones/0190/merge-attempts")),
            },
            None,
        );
        let text = notice(&left, true).unwrap_or_default();
        assert_eq!(
            text,
            "this run's results were not merged into the cache yet: cannot count the merge attempt: an I/O \
             operation on `/cache/clones/0190/merge-attempts` in the cache's clones failed: denied (the \
             attempt could not be counted); they stay in `/cache/clones/0190`, which the next build or run \
             merges"
        );
        let stopped = finished(
            FinishOutcome::Left {
                attempts: 2,
                reason: FinishFailure::Stopped,
            },
            None,
        );
        let text = notice(&stopped, false).unwrap_or_default();
        assert!(
            text.starts_with(
                "the results that an earlier run left in `/cache/clones/0190` were not merged into the cache yet: "
            ),
            "{text}"
        );
        assert!(text.contains("(attempt 2 of 3)"), "{text}");
    }

    /// A dropped clone and one given up say so, with the reason.
    #[test]
    fn dropped_and_given_up_clones_say_why() {
        let dropped = finished(FinishOutcome::Dropped(Mismatch::Generation), None);
        assert_eq!(
            notice(&dropped, true).as_deref(),
            Some(
                "this run's results were dropped, not merged into the cache: the cache was wiped since the clone \
                 was taken"
            )
        );
        let gave_up = finished(
            FinishOutcome::GaveUp {
                attempts: 3,
                reason: None,
            },
            Some(io_error("/cache/clones/0190")),
        );
        let text = notice(&gave_up, false).unwrap_or_default();
        assert!(
            text.contains("after 3 failed attempts; its clone"),
            "{text}"
        );
        assert!(text.contains(": denied"), "{text}");
    }

    /// A recovery prints one notice for each clone that needs one and for each
    /// unfinished clone that could not be deleted.
    #[test]
    fn a_recovery_has_a_notice_per_problem() {
        let mut recovery = Recovery {
            clones: vec![
                finished(FinishOutcome::Merged(MergeReport::default()), None),
                finished(FinishOutcome::Dropped(Mismatch::Identity), None),
            ],
            ..Recovery::default()
        };
        recovery
            .building
            .failed
            .push(io_error("/cache/clones/0191.tmp"));
        let notices = recovery_notices(&recovery);
        assert_eq!(notices.len(), 2, "{notices:?}");
    }

    /// A missing directory of clones holds none; a file in it counts.
    #[test]
    fn the_directory_of_clones_is_empty_when_missing_or_empty() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let clones = temp.path().join("clones");
        assert!(no_clone_in(&clones));
        std::fs::create_dir(&clones)?;
        assert!(no_clone_in(&clones));
        std::fs::write(clones.join("x"), "")?;
        assert!(!no_clone_in(&clones));
        assert!(!no_clone_in(Path::new("/dev/null")));
        Ok(())
    }
}
