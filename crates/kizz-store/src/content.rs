// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The content files of the fetch store, under `<cache>/fetch/`:
//!
//! * `<cache>/fetch/content/<first 2 hexadecimal digits>/<other 62 hexadecimal digits>`:
//!   each content file, named by the BLAKE3 hash of its content.
//! * `<cache>/fetch/tmp/`: content being written. A [`ContentWriter`] streams the content
//!   into a temporary file there while it computes its BLAKE3 hash, SHA-256 hash and
//!   size, then renames the file into place, so a content file only ever appears
//!   complete. The directory is on the same file system, so the rename is atomic. An
//!   existing content file with the same hash is kept.
//! * `<cache>/fetch/git/`: the bare repositories of the git fetcher.
//!
//! [`FetchFiles`] comes only from an open [`Store`], through [`Store::fetch_files`],
//! and borrows it, so the content files are used only while the store is open,
//! whatever directory its database is in. Live runs may share them at once: every
//! write goes to a temporary file that is then renamed into place.
//!
//! `kizz cache clean` removes the content files that no source record references
//! and the temporary files that a write left behind, through
//! [`FetchFiles::remove_unreferenced`] and [`FetchFiles::remove_temporary`];
//! [`Store::wipe`] removes the whole `fetch` directory.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use sha2::{Digest as _, Sha256};

use crate::{
    fetched::{ContentHashes, Sha256Hash},
    step::ContentHash,
    store::Store,
};

/// The name of the fetch store's directory in the cache directory.
pub const FETCH_DIR: &str = "fetch";

/// The name of the directory of the content files in the fetch directory.
const CONTENT_DIR: &str = "content";

/// The name of the directory of the temporary files in the fetch directory.
const TEMPORARY_DIR: &str = "tmp";

/// The name of the directory of the git fetcher's bare repositories in the fetch
/// directory.
const GIT_DIR: &str = "git";

/// The size of the buffer that [`FetchFiles::write`] reads into, and that a
/// [`ContentWriter`] gathers writes in: content is streamed through buffers of this
/// size, and never held in memory as a whole.
pub const COPY_BUFFER_SIZE: usize = 65_536;

/// How many names a [`ContentWriter`] tries for its temporary file before it gives
/// up, when files of those names are already there.
const TEMPORARY_NAME_TRIES: u32 = 1_000;

/// The number in the name of the next temporary file of this process.
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Why an operation on the content files failed.
#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    /// A file system operation failed.
    #[error("cannot {action} `{}`", path.display())]
    Io {
        /// What kizz was doing, such as "write the content file".
        action: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// The cause.
        #[source]
        source: io::Error,
    },
}

/// The error of `action` on `path`.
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

/// What a [`ContentWriter`] stored: the hashes of the content, whose BLAKE3 hash
/// names its content file, and its size in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredContent {
    /// The hashes of the content.
    pub hashes: ContentHashes,
    /// The size of the content in bytes.
    pub size: u64,
}

/// The content files of the fetch store of an open [`Store`]'s cache.
#[derive(Debug, Clone)]
pub struct FetchFiles<'s> {
    /// The fetch directory, `<cache>/fetch`.
    root: PathBuf,
    /// The store, open while the files are used.
    store: PhantomData<&'s Store>,
}

impl Store {
    /// The content files of the fetch store in this store's cache directory, whatever
    /// directory its database is in, which are used while the store is open.
    #[must_use]
    pub fn fetch_files(&self) -> FetchFiles<'_> {
        FetchFiles {
            root: self.cache_dir().join(FETCH_DIR),
            store: PhantomData,
        }
    }
}

impl<'s> FetchFiles<'s> {
    /// The fetch directory, `<cache>/fetch`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory of the git fetcher's bare repositories, `<cache>/fetch/git`;
    /// it is not created here.
    #[must_use]
    pub fn git_dir(&self) -> PathBuf {
        self.root.join(GIT_DIR)
    }

    /// The directory of the temporary files, `<cache>/fetch/tmp`.
    #[must_use]
    pub fn temporary_dir(&self) -> PathBuf {
        self.root.join(TEMPORARY_DIR)
    }

    /// The directory of the content files, `<cache>/fetch/content`.
    #[must_use]
    pub fn content_dir(&self) -> PathBuf {
        self.root.join(CONTENT_DIR)
    }

    /// The path of the content file of `hash`, whether or not it exists:
    /// `<cache>/fetch/content/<first 2 hexadecimal digits>/<other 62 hexadecimal
    /// digits>`.
    #[must_use]
    pub fn content_path(
        &self,
        hash: &ContentHash,
    ) -> PathBuf {
        let hex = hash.to_string();
        let (first, other) = hex.split_at_checked(2).unwrap_or((hex.as_str(), ""));
        self.content_dir().join(first).join(other)
    }

    /// Whether the content file of `hash` exists.
    #[must_use]
    pub fn contains(
        &self,
        hash: &ContentHash,
    ) -> bool {
        self.content_path(hash).is_file()
    }

    /// Opens the content file of `hash` for reading, so its content can be streamed.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when the file does not exist or cannot be opened.
    pub fn open(
        &self,
        hash: &ContentHash,
    ) -> Result<File, ContentError> {
        let path = self.content_path(hash);
        File::open(&path).map_err(failed("open the content file", &path))
    }

    /// A writer that streams content into a new temporary file; its
    /// [`ContentWriter::finish`] renames the file into place. A writer dropped
    /// without finishing removes its temporary file.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when the temporary directory or file cannot be created.
    pub fn writer(&self) -> Result<ContentWriter<'s>, ContentError> {
        let dir = self.temporary_dir();
        fs::create_dir_all(&dir).map_err(failed("create the directory", &dir))?;
        let mut last = None;
        for _ in 0..TEMPORARY_NAME_TRIES {
            let number = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{}.{number}", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(ContentWriter {
                        files: self.clone(),
                        temporary: path,
                        file: Some(BufWriter::with_capacity(COPY_BUFFER_SIZE, file)),
                        failed: false,
                        blake3: blake3::Hasher::new(),
                        sha256: Sha256::new(),
                        size: 0,
                    });
                },
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last = Some((path, error));
                },
                Err(error) => return Err(failed("create the temporary file", &path)(error)),
            }
        }
        let (path, error) =
            last.unwrap_or_else(|| (dir, io::Error::other("no temporary file name was tried")));
        Err(failed("create the temporary file", &path)(error))
    }

    /// Streams everything that `reader` gives into a new content file, through a
    /// buffer of [`COPY_BUFFER_SIZE`] bytes, and returns its hashes and size. When
    /// reading or writing fails, no content file is written and the temporary file
    /// is removed.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when `reader` fails, or the content cannot be written.
    pub fn write(
        &self,
        reader: &mut dyn Read,
    ) -> Result<StoredContent, ContentError> {
        let mut writer = self.writer()?;
        let mut buffer = vec![0_u8; COPY_BUFFER_SIZE];
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(failed("read the content to store in", &writer.temporary)(
                        error,
                    ));
                },
            };
            let chunk = buffer.get(..read).unwrap_or(&buffer);
            writer
                .write_all(chunk)
                .map_err(failed("write the temporary file", &writer.temporary))?;
        }
        writer.finish()
    }

    /// The hash and path of every content file, in no particular order. Files whose
    /// names are not those of content files are not listed.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when a directory cannot be read.
    pub fn stored(&self) -> Result<Vec<(ContentHash, PathBuf)>, ContentError> {
        let mut stored = Vec::new();
        for (first, dir) in entries(&self.content_dir())? {
            if first.len() != 2 || !dir.is_dir() {
                continue;
            }
            for (other, path) in entries(&dir)? {
                if let Some(hash) = parse_hash(&format!("{first}{other}"))
                    && path.is_file()
                {
                    stored.push((hash, path));
                }
            }
        }
        Ok(stored)
    }

    /// Removes every content file whose hash `referenced` does not accept, and the
    /// directories of first digits that end up empty; returns how many files it
    /// removed.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when a directory cannot be read or a file cannot be
    /// removed; the files removed before stay removed.
    pub fn remove_unreferenced(
        &self,
        referenced: impl Fn(&ContentHash) -> bool,
    ) -> Result<usize, ContentError> {
        let mut removed: usize = 0;
        for (hash, path) in self.stored()? {
            if referenced(&hash) {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(failed("remove the content file", &path)(error)),
            }
            if let Some(dir) = path.parent() {
                // Only an empty directory is removed; a failure leaves it in place.
                let _kept: io::Result<()> = fs::remove_dir(dir);
            }
        }
        Ok(removed)
    }

    /// Removes everything in the temporary directory, which only a write that did
    /// not finish leaves behind; returns how many entries it removed.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when the directory cannot be read or an entry cannot be
    /// removed; the entries removed before stay removed.
    pub fn remove_temporary(&self) -> Result<usize, ContentError> {
        let mut removed: usize = 0;
        for (_, path) in entries(&self.temporary_dir())? {
            let result = if path.is_dir() && !path.is_symlink() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            match result {
                Ok(()) => removed = removed.saturating_add(1),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(failed("remove the temporary file", &path)(error)),
            }
        }
        Ok(removed)
    }
}

/// The name and path of every entry of `dir` whose name is UTF-8; none when `dir`
/// does not exist.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, ContentError> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed("read the directory", dir)(error)),
    };
    let mut entries = Vec::new();
    for entry in listing {
        let entry = entry.map_err(failed("read the directory", dir))?;
        if let Ok(name) = entry.file_name().into_string() {
            entries.push((name, entry.path()));
        }
    }
    Ok(entries)
}

/// The hash whose 64 lowercase hexadecimal digits are `hex`, if they are.
fn parse_hash(hex: &str) -> Option<ContentHash> {
    if hex.len() != 64 {
        return None;
    }
    let mut digits = hex.bytes().map(hex_digit);
    let mut hash = [0_u8; 32];
    for byte in &mut hash {
        let high = digits.next()??;
        let low = digits.next()??;
        *byte = high.wrapping_shl(4) | low;
    }
    Some(ContentHash(hash))
}

/// The value of the lowercase hexadecimal digit `digit`, if it is one.
fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => digit.checked_sub(b'0'),
        b'a'..=b'f' => {
            digit
                .checked_sub(b'a')
                .and_then(|value| value.checked_add(10))
        },
        _ => None,
    }
}

/// A writer of one new content file: it streams what it is given into a
/// temporary file while it computes the BLAKE3 hash, the SHA-256 hash and the size,
/// and [`ContentWriter::finish`] renames the file into place under its hash.
///
/// A writer dropped without finishing, after a failed write for example, removes its
/// temporary file, so no partial content file is ever left.
pub struct ContentWriter<'s> {
    /// The fetch store's files.
    files: FetchFiles<'s>,
    /// The temporary file.
    temporary: PathBuf,
    /// The open temporary file, until the writer finishes.
    file: Option<BufWriter<File>>,
    /// Whether a write failed, after which the content is unknown and the writer
    /// cannot finish.
    failed: bool,
    /// The BLAKE3 hash of what was written.
    blake3: blake3::Hasher,
    /// The SHA-256 hash of what was written.
    sha256: Sha256,
    /// The number of bytes written.
    size: u64,
}

impl std::fmt::Debug for ContentWriter<'_> {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("ContentWriter")
            .field("temporary", &self.temporary)
            .field("size", &self.size)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl ContentWriter<'_> {
    /// The temporary file that the content is written to.
    #[must_use]
    pub fn temporary(&self) -> &Path {
        &self.temporary
    }

    /// The number of bytes written so far.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Writes `buf` to the temporary file and adds it to the hashes and the size.
    fn write_chunk(
        &mut self,
        buf: &[u8],
    ) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("an earlier write of this content failed"));
        }
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("the content file is already finished"));
        };
        file.write_all(buf)?;
        self.blake3.update(buf);
        self.sha256.update(buf);
        let len = u64::try_from(buf.len()).map_err(io::Error::other)?;
        self.size = self
            .size
            .checked_add(len)
            .ok_or_else(|| io::Error::other("the content is larger than kizz can count"))?;
        Ok(())
    }

    /// Finishes the content: writes the rest of the buffer, hands the file to the
    /// disk, and renames it into place under its BLAKE3 hash, or removes it when a
    /// content file of that hash already exists, which is kept. Returns the hashes and
    /// the size.
    ///
    /// # Errors
    ///
    /// [`ContentError::Io`] when an earlier write failed, or the file cannot be
    /// written, renamed or removed; then no content file was written, and the
    /// temporary file is removed.
    pub fn finish(mut self) -> Result<StoredContent, ContentError> {
        let temporary = self.temporary.clone();
        let file = match self.file.take() {
            Some(file) if !self.failed => file,
            _ => {
                return Err(failed("write the temporary file", &temporary)(
                    io::Error::other("an earlier write of this content failed"),
                ));
            },
        };
        let file = file
            .into_inner()
            .map_err(|error| failed("write the temporary file", &temporary)(error.into_error()))?;
        file.sync_all()
            .map_err(failed("write the temporary file", &temporary))?;
        drop(file);
        let hashes = ContentHashes {
            // The inherent `finalize`, not the `Digest` trait's, which blake3
            // implements too and which `self.blake3` would otherwise resolve to.
            blake3: ContentHash(*blake3::Hasher::finalize(&self.blake3).as_bytes()),
            sha256: Sha256Hash(std::mem::take(&mut self.sha256).finalize().into()),
        };
        let path = self.files.content_path(&hashes.blake3);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                fs::remove_file(&temporary)
                    .map_err(failed("remove the temporary file", &temporary))?;
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir).map_err(failed("create the directory", dir))?;
                }
                fs::rename(&temporary, &path).map_err(failed("store the content file", &path))?;
            },
            Err(error) => return Err(failed("check the content file", &path)(error)),
        }
        // The temporary file is gone: renamed into place, or removed.
        self.temporary = PathBuf::new();
        Ok(StoredContent {
            hashes,
            size: self.size,
        })
    }
}

impl Write for ContentWriter<'_> {
    fn write(
        &mut self,
        buf: &[u8],
    ) -> io::Result<usize> {
        match self.write_chunk(buf) {
            Ok(()) => Ok(buf.len()),
            Err(error) => {
                self.failed = true;
                Err(error)
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl Drop for ContentWriter<'_> {
    fn drop(&mut self) {
        // Close the file first, then remove it; a writer that finished has no
        // temporary file left. Nothing can report a failure here; `kizz cache
        // clean` removes what is left.
        drop(self.file.take());
        if !self.temporary.as_os_str().is_empty() {
            let _left: io::Result<()> = fs::remove_file(&self.temporary);
        }
    }
}

/// Unit tests for the names of content files.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and repeat strings"
)]
mod tests {
    use super::{ContentHash, parse_hash};

    #[test]
    fn content_file_names_read_back_as_hashes() {
        let hash = ContentHash([0xA5; 32]);
        assert_eq!(parse_hash(&hash.to_string()), Some(hash));
        let all: Vec<u8> = (0_u8..32).collect();
        let hash = ContentHash(all.try_into().unwrap_or([0; 32]));
        assert_eq!(parse_hash(&hash.to_string()), Some(hash));
        assert_eq!(parse_hash(&"A5".repeat(32)), None);
        assert_eq!(parse_hash(&"a5".repeat(31)), None);
        assert_eq!(parse_hash(&format!("{}g0", "a5".repeat(31))), None);
    }
}
