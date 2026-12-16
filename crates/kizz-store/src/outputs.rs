// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Content-addressed output blobs under `<cache>/outputs/`:
//!
//! * `<cache>/outputs/content/<first 2 hex digits>/<other 62 hex digits>`: regular file
//!   outputs, named by their BLAKE3 content hash.
//! * `<cache>/outputs/tmp/`: temporary files streamed while hashing, then atomically
//!   renamed into `content/`.
//!
//! [`OutputFiles`] comes only from an open [`Store`] through [`Store::output_files`],
//! whatever directory its database is in; live runs may share the blobs at once,
//! since every write goes to a temporary file that is then renamed into place.
//! `kizz cache clean` and `kizz cache reset` prune unreferenced
//! blobs with [`OutputFiles::remove_unreferenced`] and [`OutputFiles::remove_temporary`];
//! [`Store::wipe`] removes the whole `outputs` directory.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    marker::PhantomData,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    content::{COPY_BUFFER_SIZE, ContentError},
    step::ContentHash,
    store::Store,
};

/// The directory of cached step outputs inside the cache directory.
pub const OUTPUTS_DIR: &str = "outputs";

/// The content directory inside `outputs/`.
const CONTENT_DIR: &str = "content";

/// The temporary staging directory inside `outputs/`.
const TEMPORARY_DIR: &str = "tmp";

/// Maximum attempts to pick a unique temporary filename.
const TEMPORARY_NAME_TRIES: u32 = 1_000;

/// Process-local counter for temporary file names.
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Build a [`ContentError::Io`] for `action` on `path`.
fn failed(
    action: &'static str,
    path: &Path,
) -> impl FnOnce(io::Error) -> ContentError {
    move |source| {
        ContentError::Io {
            action,
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Content-addressed output store for an open [`Store`].
#[derive(Debug, Clone)]
pub struct OutputFiles<'s> {
    /// `<cache>/outputs`
    root: PathBuf,
    /// Borrow of the open store, whatever directory its database is in.
    store: PhantomData<&'s Store>,
}

impl Store {
    /// Access the content-addressed output files of this store's cache directory,
    /// whatever directory its database is in.
    #[must_use]
    pub fn output_files(&self) -> OutputFiles<'_> {
        OutputFiles {
            root: self.cache_dir().join(OUTPUTS_DIR),
            store: PhantomData,
        }
    }
}

impl OutputFiles<'_> {
    /// Path to `<cache>/outputs/content/<xx>/<62hex>` for `hash`.
    #[must_use]
    pub fn content_path(
        &self,
        hash: &ContentHash,
    ) -> PathBuf {
        let hex = hash.to_string();
        let (prefix, rest) = hex.split_at_checked(2).unwrap_or(("00", hex.as_str()));
        self.root.join(CONTENT_DIR).join(prefix).join(rest)
    }

    /// Whether the output blob for `hash` exists in the CAS.
    #[must_use]
    pub fn has(
        &self,
        hash: &ContentHash,
    ) -> bool {
        self.content_path(hash).is_file()
    }

    /// Stream `source` into the output CAS, returning its BLAKE3 hash and byte size.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Io`] if `source` cannot be read or the blob cannot be
    /// staged and moved into place.
    pub fn store_file(
        &self,
        source: &Path,
    ) -> Result<(ContentHash, u64), ContentError> {
        let mut reader = File::open(source).map_err(failed("read output file", source))?;
        let tmp_dir = self.root.join(TEMPORARY_DIR);
        fs::create_dir_all(&tmp_dir).map_err(failed("create output temp directory", &tmp_dir))?;
        let (tmp_path, mut writer) = create_temp_file(&tmp_dir)?;

        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0_u8; COPY_BUFFER_SIZE];
        let mut size = 0_u64;
        let copy_result = (|| -> Result<(), ContentError> {
            loop {
                let read = reader
                    .read(&mut buf)
                    .map_err(failed("read output file", source))?;
                if read == 0 {
                    break;
                }
                let Some(chunk) = buf.get(..read) else {
                    break;
                };
                hasher.update(chunk);
                writer
                    .write_all(chunk)
                    .map_err(failed("write output blob", &tmp_path))?;
                size = size.saturating_add(u64::try_from(read).unwrap_or(0));
            }
            writer
                .flush()
                .map_err(failed("flush output blob", &tmp_path))?;
            Ok(())
        })();

        drop(writer);
        if let Err(err) = copy_result {
            drop(fs::remove_file(&tmp_path));
            return Err(err);
        }

        let hash = ContentHash(*hasher.finalize().as_bytes());
        let dest = self.content_path(&hash);
        if dest.is_file() {
            drop(fs::remove_file(&tmp_path));
            return Ok((hash, size));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(failed("create output shard directory", parent))?;
        }
        if let Err(err) = fs::rename(&tmp_path, &dest) {
            drop(fs::remove_file(&tmp_path));
            return Err(failed("commit output blob", &dest)(err));
        }
        Ok((hash, size))
    }

    /// Restore the cached blob `hash` to `dest` with permission bits `mode`, writing via
    /// a temporary file in `dest`'s parent directory and atomically renaming into place.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Io`] if the blob is missing or `dest` cannot be written.
    pub fn restore_file(
        &self,
        hash: &ContentHash,
        dest: &Path,
        mode: u32,
    ) -> Result<(), ContentError> {
        let blob = self.content_path(hash);
        let mut reader = File::open(&blob).map_err(failed("open cached output blob", &blob))?;
        let parent = dest.parent().unwrap_or_else(|| Path::new("/"));
        fs::create_dir_all(parent).map_err(failed("create output parent directory", parent))?;

        let (tmp_path, mut writer) = create_temp_file(parent)?;
        let copy_result = (|| -> Result<(), ContentError> {
            let mut buf = vec![0_u8; COPY_BUFFER_SIZE];
            loop {
                let read = reader
                    .read(&mut buf)
                    .map_err(failed("read cached output blob", &blob))?;
                if read == 0 {
                    break;
                }
                let Some(chunk) = buf.get(..read) else {
                    break;
                };
                writer
                    .write_all(chunk)
                    .map_err(failed("write restored output", &tmp_path))?;
            }
            writer
                .flush()
                .map_err(failed("flush restored output", &tmp_path))?;
            Ok(())
        })();
        drop(writer);
        if let Err(err) = copy_result {
            drop(fs::remove_file(&tmp_path));
            return Err(err);
        }

        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode & 0o7777))
        {
            drop(fs::remove_file(&tmp_path));
            return Err(failed("set permissions on restored output", &tmp_path)(err));
        }
        if let Err(err) = fs::rename(&tmp_path, dest) {
            drop(fs::remove_file(&tmp_path));
            return Err(failed("replace restored output", dest)(err));
        }
        Ok(())
    }

    /// Remove any leftover files in `<cache>/outputs/tmp/`.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Io`] when the directory cannot be read or a file cannot
    /// be removed.
    pub fn remove_temporary(&self) -> Result<u64, ContentError> {
        let tmp_dir = self.root.join(TEMPORARY_DIR);
        let entries = match fs::read_dir(&tmp_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(failed("read output temp directory", &tmp_dir)(err)),
        };
        let mut removed = 0_u64;
        for entry in entries {
            let entry = entry.map_err(failed("read output temp entry", &tmp_dir))?;
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path).map_err(failed("remove temp directory", &path))?;
            } else {
                fs::remove_file(&path).map_err(failed("remove temp file", &path))?;
            }
            removed = removed.saturating_add(1);
        }
        Ok(removed)
    }

    /// Remove every blob in `<cache>/outputs/content/` whose hash is not in `referenced`.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Io`] when a shard directory cannot be read or a blob
    /// cannot be removed.
    pub fn remove_unreferenced(
        &self,
        referenced: &BTreeSet<ContentHash>,
    ) -> Result<u64, ContentError> {
        let content_dir = self.root.join(CONTENT_DIR);
        let shards = match fs::read_dir(&content_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(failed("read output content directory", &content_dir)(err)),
        };
        let mut removed = 0_u64;
        for shard in shards {
            let shard = shard.map_err(failed("read output shard entry", &content_dir))?;
            let shard_path = shard.path();
            if !shard_path.is_dir() {
                continue;
            }
            let Some(prefix) = shard.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let entries = fs::read_dir(&shard_path)
                .map_err(failed("read output shard directory", &shard_path))?;
            let mut kept_any = false;
            for entry in entries {
                let entry = entry.map_err(failed("read output blob entry", &shard_path))?;
                let path = entry.path();
                let keep = entry
                    .file_name()
                    .to_str()
                    .and_then(|rest| parse_hex_hash(&format!("{prefix}{rest}")))
                    .is_some_and(|hash| referenced.contains(&hash));
                if keep {
                    kept_any = true;
                } else {
                    fs::remove_file(&path).map_err(failed("remove unreferenced output", &path))?;
                    removed = removed.saturating_add(1);
                }
            }
            if !kept_any {
                drop(fs::remove_dir(&shard_path));
            }
        }
        Ok(removed)
    }
}

/// Create a new unique hidden temporary file inside `dir`.
fn create_temp_file(dir: &Path) -> Result<(PathBuf, File), ContentError> {
    let pid = std::process::id();
    for _ in 0..TEMPORARY_NAME_TRIES {
        let seq = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".kizz-out-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
            Err(err) => return Err(failed("create temporary output file", &candidate)(err)),
        }
    }
    Err(ContentError::Io {
        action: "create temporary output file",
        path: dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary output file names",
        ),
    })
}

/// Parse a 64-character lowercase hex string into a [`ContentHash`].
fn parse_hex_hash(hex: &str) -> Option<ContentHash> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = [0_u8; 32];
    for (slot, &[hi_byte, lo_byte]) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(hi_byte)?;
        let lo = hex_nibble(lo_byte)?;
        *slot = (hi << 4) | lo;
    }
    Some(ContentHash(out))
}

/// Convert one ASCII hex digit to its 4-bit value.
const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte.wrapping_sub(b'0')),
        b'a'..=b'f' => Some(byte.wrapping_sub(b'a').wrapping_add(10)),
        _ => None,
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::unwrap_used,
    reason = "test code: assertions and unwrap on unexpected failure"
)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn store_and_restore_preserves_bytes_and_mode() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let outputs = store.output_files();

        let src = dir.path().join("src.sh");
        fs::write(&src, b"#!/bin/sh\necho hi\n").unwrap();

        let (hash, size) = outputs.store_file(&src).unwrap();
        assert_eq!(size, 18);
        assert!(outputs.has(&hash));

        // Storing identical content deduplicates cleanly.
        let (hash2, size2) = outputs.store_file(&src).unwrap();
        assert_eq!(hash, hash2);
        assert_eq!(size, size2);

        let dest = dir.path().join("nested/out.sh");
        outputs.restore_file(&hash, &dest, 0o100_751).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"#!/bin/sh\necho hi\n");
        let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o751);
    }

    #[test]
    fn remove_unreferenced_and_temporary_cleans_blobs() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let outputs = store.output_files();

        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"beta").unwrap();

        let (ha, _) = outputs.store_file(&a).unwrap();
        let (hb, _) = outputs.store_file(&b).unwrap();

        let tmp = dir.path().join(OUTPUTS_DIR).join("tmp").join("leftover");
        fs::write(&tmp, b"junk").unwrap();
        assert_eq!(outputs.remove_temporary().unwrap(), 1);
        assert!(!tmp.exists());

        let keep = BTreeSet::from([ha]);
        assert_eq!(outputs.remove_unreferenced(&keep).unwrap(), 1);
        assert!(outputs.has(&ha));
        assert!(!outputs.has(&hb));
    }

    #[test]
    fn store_wipe_clears_output_blobs() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let src = dir.path().join("f");
        fs::write(&src, b"payload").unwrap();
        let (hash, _) = store.output_files().store_file(&src).unwrap();
        assert!(store.output_files().has(&hash));

        drop(store);
        Store::wipe(dir.path()).unwrap();
        let reopened = Store::open(dir.path()).unwrap();
        assert!(!reopened.output_files().has(&hash));
    }
}
