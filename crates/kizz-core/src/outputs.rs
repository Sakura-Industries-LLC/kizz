// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Capturing and restoring pure step outputs from the output cache.
//!
//! A pure output is a path that a step wrote (`AccessBits::WRITE`) without also
//! reading, executing, listing, or touching extended attributes on it, excluding
//! kernel virtual paths and devices. When a later cache check finds that only
//! pure outputs differ on disk (deleted, modified, or permissions changed) while
//! every input and machine-state requirement is unchanged, kizz restores those
//! outputs from `<cache>/outputs/` instead of re-running the command.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::Path,
};

use kizz_store::{
    AccessBits, Difference, Observation, OutputFiles, OutputKind, PathState, RestorableOutput,
};
use kizz_trace::{AccessKind, AccessKinds};

use crate::{
    observe::{self, is_device_state, is_kernel_path},
    states::FileStates,
};

/// Access bits that disqualify a written path from being a pure output.
///
/// A path with any of these bits was read, executed, listed, or had extended
/// attributes observed, so overwriting it from cache could clobber user-edited
/// inputs or fail to restore extended attributes.
const NON_PURE_OUTPUT_BITS: u8 =
    AccessBits::READ | AccessBits::EXEC | AccessBits::LIST | AccessBits::XATTR;

/// Whether `observation` represents a pure output eligible for capture.
#[must_use]
pub fn is_pure_output(observation: &Observation) -> bool {
    observation.access.contains(AccessBits::WRITE)
        && (observation.access.0 & NON_PURE_OUTPUT_BITS) == 0
        && !is_kernel_path(&observation.path)
        && !is_device_state(&observation.state)
}

/// Capture every pure output in `observations` into `store_outputs`.
///
/// Regular files are copied into `<cache>/outputs/content/`; symlinks and
/// directories record their target or mode directly. Paths that cannot be read
/// (for instance, a file that disappeared after observation) are skipped so
/// that caching the step still succeeds.
#[must_use]
pub fn capture_outputs(
    observations: &[Observation],
    store_outputs: &OutputFiles<'_>,
) -> Vec<RestorableOutput> {
    let mut captured = Vec::new();
    for observation in observations {
        if !is_pure_output(observation) {
            continue;
        }
        let kind = match &observation.state {
            PathState::File { meta, .. } => {
                match store_outputs.store_file(&observation.path) {
                    Ok((hash, size)) => {
                        OutputKind::File {
                            hash,
                            mode: meta.mode,
                            size,
                        }
                    },
                    Err(_) => continue,
                }
            },
            PathState::Symlink { target, .. } => {
                OutputKind::Symlink {
                    target: target.clone(),
                }
            },
            PathState::Directory { mode, .. } => OutputKind::Directory { mode: *mode },
            PathState::Absent
            | PathState::Special { .. }
            | PathState::Inaccessible { .. }
            | PathState::Untracked => {
                continue;
            },
        };
        captured.push(RestorableOutput {
            path: observation.path.clone(),
            kind,
        });
    }
    captured
}

/// Decide whether every difference in `differences` can be resolved by restoring
/// entries from `outputs`, returning the entries to restore.
///
/// Returns `None` when `differences` or `outputs` is empty, when any difference
/// is on a path not present in `outputs`, or when a required file blob is missing
/// from `store_outputs`.
#[must_use]
pub fn plan_restore(
    differences: &[Difference],
    outputs: &[RestorableOutput],
    store_outputs: &OutputFiles<'_>,
) -> Option<Vec<RestorableOutput>> {
    if differences.is_empty() || outputs.is_empty() {
        return None;
    }
    let by_path: BTreeMap<&Path, &RestorableOutput> = outputs
        .iter()
        .map(|output| (output.path.as_path(), output))
        .collect();
    let mut selected: BTreeMap<&Path, &RestorableOutput> = BTreeMap::new();
    for diff in differences {
        let output = *by_path.get(diff.path.as_path())?;
        if let OutputKind::File { hash, .. } = &output.kind
            && !store_outputs.has(hash)
        {
            return None;
        }
        selected.insert(output.path.as_path(), output);
    }
    Some(selected.into_values().cloned().collect())
}

/// Restore `to_restore` onto disk and forget their cached file states.
///
/// Directories are created shallowest-first, then regular files are atomically
/// renamed into place, and finally symlinks are created.
///
/// # Errors
///
/// Returns an [`io::Error`] if any directory, file, or symlink cannot be restored.
pub fn restore_outputs(
    to_restore: &[RestorableOutput],
    store_outputs: &OutputFiles<'_>,
    states: &FileStates,
) -> io::Result<()> {
    let mut dirs: Vec<(&Path, u32)> = Vec::new();
    let mut files: Vec<(&Path, &kizz_store::ContentHash, u32)> = Vec::new();
    let mut links: Vec<(&Path, &Path)> = Vec::new();

    for output in to_restore {
        match &output.kind {
            OutputKind::Directory { mode } => dirs.push((output.path.as_path(), *mode)),
            OutputKind::File { hash, mode, .. } => {
                files.push((output.path.as_path(), hash, *mode));
            },
            OutputKind::Symlink { target } => {
                links.push((output.path.as_path(), target.as_path()));
            },
        }
    }

    dirs.sort_by_key(|(path, _)| path.components().count());
    for (path, mode) in dirs {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))?;
    }

    for (path, hash, mode) in files {
        store_outputs
            .restore_file(hash, path, mode)
            .map_err(|err| io::Error::other(err.to_string()))?;
    }

    for (path, target) in links {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::symlink_metadata(path).is_ok() {
            fs::remove_file(path)?;
        }
        symlink(target, path)?;
    }

    for output in to_restore {
        states.forget_path(&output.path);
    }
    Ok(())
}

/// Re-observe the restored paths in `observations` so their recorded metadata
/// matches what is now on disk.
pub fn refresh_restored_observations(
    observations: &mut [Observation],
    restored: &[RestorableOutput],
    states: &FileStates,
) {
    let restored_paths: BTreeSet<&Path> = restored
        .iter()
        .map(|output| output.path.as_path())
        .collect();
    for observation in observations {
        if restored_paths.contains(observation.path.as_path()) {
            observation.state = observe::path_state(
                &observation.path,
                access_kinds(observation.access),
                false,
                states,
            );
        }
    }
}

/// Convert stored [`AccessBits`] back to [`AccessKinds`].
fn access_kinds(bits: AccessBits) -> AccessKinds {
    let mut kinds = AccessKinds::default();
    if bits.contains(AccessBits::READ) {
        kinds.insert(AccessKind::Read);
    }
    if bits.contains(AccessBits::PROBE) {
        kinds.insert(AccessKind::Probe);
    }
    if bits.contains(AccessBits::LIST) {
        kinds.insert(AccessKind::List);
    }
    if bits.contains(AccessBits::WRITE) {
        kinds.insert(AccessKind::Write);
    }
    if bits.contains(AccessBits::EXEC) {
        kinds.insert(AccessKind::Exec);
    }
    if bits.contains(AccessBits::XATTR) {
        kinds.insert(AccessKind::Xattr);
    }
    kinds
}
