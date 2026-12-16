// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The fetch store in temporary cache directories: source records, one per canonical
//! URL; destination records, selected by directory; the content files, written
//! through a temporary file and read back; and the wipe, which removes the fetch
//! store's directory with the database.

#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]

use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Write as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use kizz_fetch::{Validator, ValidatorKind};
use kizz_store::{
    COPY_BUFFER_SIZE, ContentHash, ContentHashes, DestinationRecord, EntryCounts, FETCH_DIR,
    FileContent, PathKey, RelativePath, Sha256Hash, SourceContent, SourceKey, SourceRecord, Store,
    StoredContent, path_prefix,
};
use sha2::{Digest as _, Sha256};

/// The hashes and size that `bytes` must be stored with.
fn expected(bytes: &[u8]) -> StoredContent {
    StoredContent {
        hashes: ContentHashes {
            blake3: ContentHash(*blake3::hash(bytes).as_bytes()),
            sha256: Sha256Hash(Sha256::digest(bytes).into()),
        },
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
    }
}

/// A file source record with the validator `etag` and the content `content`.
fn file_source(
    etag: &str,
    content: StoredContent,
) -> SourceRecord {
    SourceRecord {
        validator: Validator::new([(ValidatorKind::ETag, etag.to_owned())]),
        revision: Some(etag.to_owned()),
        checked_at_nanos: 1,
        content: SourceContent::File {
            file: FileContent {
                hashes: content.hashes,
                size: content.size,
                executable: false,
            },
        },
    }
}

/// A destination record of `source` with one file.
fn destination(source: &str) -> DestinationRecord {
    DestinationRecord {
        source: source.to_owned(),
        files: [(RelativePath::new("a.txt"), expected(b"a").hashes)].into(),
        created_dirs: BTreeSet::new(),
    }
}

/// The names of the entries of `dir`, sorted; none when it does not exist.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                names.push(entry?.file_name().to_string_lossy().into_owned());
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {},
        Err(error) => return Err(error),
    }
    names.sort();
    Ok(names)
}

/// Writing a source record for a URL replaces the one before it: there is one
/// record per canonical URL, with the latest content only, and the inventory counts
/// one.
#[test]
fn a_source_record_is_one_entry_per_url() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let url = SourceKey("https://example.com/tool.sh".to_owned());
    let other = SourceKey("https://example.com/tool.sh/".to_owned());
    let first = file_source("\"1\"", expected(b"one"));
    let second = file_source("\"2\"", expected(b"two"));
    let mut txn = store.write().unwrap();
    txn.put(&url, &first).unwrap();
    txn.put(&other, &first).unwrap();
    txn.commit().unwrap();
    let mut txn = store.write().unwrap();
    txn.put(&url, &second).unwrap();
    txn.commit().unwrap();

    let txn = store.read().unwrap();
    assert_eq!(txn.get::<SourceRecord>(&url).unwrap(), Some(second.clone()));
    assert_eq!(txn.scan::<SourceRecord>(&[]).unwrap(), vec![
        (url.clone(), second),
        (other, first)
    ]);
    drop(txn);
    store.close().unwrap();
    assert_eq!(Store::inventory(dir.path()).unwrap().entries, EntryCounts {
        sources: 2,
        ..EntryCounts::default()
    });
}

/// A prefix scan with `path_prefix(dir)` returns the destination records of the
/// mirrors in `dir` and below it, and none beside it, such as `/w/a/bc` for
/// `/w/a/b`, or above it.
#[test]
fn a_prefix_scan_selects_the_destination_records_under_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut txn = store.write().unwrap();
    for path in [
        "/w/a",
        "/w/a/b/vendor",
        "/w/a/b/deep/er/docs",
        "/w/a/bc",
        "/w/a/bc/vendor",
        "/w/a/b-c",
    ] {
        txn.put(&PathKey(PathBuf::from(path)), &destination(path))
            .unwrap();
    }
    txn.commit().unwrap();

    let txn = store.read().unwrap();
    let under: Vec<PathBuf> = txn
        .scan::<DestinationRecord>(&path_prefix(Path::new("/w/a/b")))
        .unwrap()
        .into_iter()
        .map(|(key, record)| {
            assert_eq!(record, destination(&key.0.to_string_lossy()));
            key.0
        })
        .collect();
    assert_eq!(under, [
        PathBuf::from("/w/a/b/deep/er/docs"),
        PathBuf::from("/w/a/b/vendor")
    ]);
    assert_eq!(txn.scan::<DestinationRecord>(&[]).unwrap().len(), 6);
    drop(txn);
    store.close().unwrap();
}

/// The content writer returns the BLAKE3 hash, SHA-256 hash and size of the bytes,
/// stores them in the file named by the BLAKE3 hash, which reads back, and leaves no
/// temporary file; the same content written twice is one file, and the file that
/// was there is kept.
#[test]
fn the_content_writer_stores_content_under_its_hash_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let files = store.fetch_files();
    assert_eq!(files.root(), dir.path().join(FETCH_DIR));
    assert_eq!(files.git_dir(), dir.path().join("fetch/git"));
    let bytes = b"#!/bin/sh\necho fetched\n";

    let stored = files.write(&mut &bytes[..]).unwrap();
    assert_eq!(stored, expected(bytes));
    let hex = stored.hashes.blake3.to_string();
    let path = files.content_path(&stored.hashes.blake3);
    assert_eq!(
        path,
        dir.path()
            .join("fetch/content")
            .join(hex.get(..2).unwrap())
            .join(hex.get(2..).unwrap())
    );
    assert!(files.contains(&stored.hashes.blake3));
    let mut read = Vec::new();
    files
        .open(&stored.hashes.blake3)
        .unwrap()
        .read_to_end(&mut read)
        .unwrap();
    assert_eq!(read, bytes);
    assert_eq!(names(&files.temporary_dir()).unwrap(), Vec::<String>::new());
    let inode = fs::metadata(&path).unwrap().ino();

    let again = files.write(&mut &bytes[..]).unwrap();
    assert_eq!(again, stored);
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert_eq!(files.stored().unwrap(), vec![(stored.hashes.blake3, path)]);
    assert_eq!(names(&files.temporary_dir()).unwrap(), Vec::<String>::new());

    // Empty content is content too.
    assert_eq!(files.write(&mut io::empty()).unwrap(), expected(b""));
    assert_eq!(files.stored().unwrap().len(), 2);
    assert!(
        files
            .open(&ContentHash([0; 32]))
            .unwrap_err()
            .to_string()
            .starts_with("cannot open the content file `")
    );
    store.close().unwrap();
}

/// A reader that gives `len` bytes of a pattern, in reads of whatever size it is
/// asked for, without holding them, and fails after `fail_after` bytes when that is
/// set; it records the largest read it was asked for and how many reads it served.
struct Pattern {
    /// The bytes left to give.
    left: usize,
    /// The bytes given so far.
    given: usize,
    /// After how many bytes it fails, if it does.
    fail_after: Option<usize>,
    /// The largest buffer it was asked to fill.
    largest: usize,
    /// How many reads gave bytes.
    reads: usize,
}

impl Pattern {
    /// A reader of `len` bytes.
    fn new(len: usize) -> Self {
        Self {
            left: len,
            given: 0,
            fail_after: None,
            largest: 0,
            reads: 0,
        }
    }

    /// The byte at `offset`.
    fn byte(offset: usize) -> u8 {
        u8::try_from(offset.checked_rem(251).unwrap_or(0)).unwrap_or(0)
    }
}

impl Read for Pattern {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        self.largest = self.largest.max(buf.len());
        if self.fail_after.is_some_and(|after| self.given >= after) {
            return Err(io::Error::other("the connection dropped"));
        }
        let len = buf.len().min(self.left);
        for (offset, byte) in buf.iter_mut().take(len).enumerate() {
            *byte = Self::byte(self.given.saturating_add(offset));
        }
        self.left = self.left.saturating_sub(len);
        self.given = self.given.saturating_add(len);
        if len > 0 {
            self.reads = self.reads.saturating_add(1);
        }
        Ok(len)
    }
}

/// A file larger than the copy buffer is streamed through it, in reads no larger
/// than the buffer, and stored with the hashes and size of all its bytes.
#[test]
fn a_file_larger_than_the_copy_buffer_is_streamed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let files = store.fetch_files();
    let len = COPY_BUFFER_SIZE
        .checked_mul(3)
        .and_then(|len| len.checked_add(17))
        .unwrap();
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    let mut whole = Pattern::new(len);
    let mut chunk = vec![0_u8; 1000];
    loop {
        let read = whole.read(&mut chunk).unwrap();
        if read == 0 {
            break;
        }
        blake3.update(&chunk[..read]);
        sha256.update(&chunk[..read]);
    }
    let hashes = ContentHashes {
        blake3: ContentHash(*blake3::Hasher::finalize(&blake3).as_bytes()),
        sha256: Sha256Hash(sha256.finalize().into()),
    };

    let mut reader = Pattern::new(len);
    let stored = files.write(&mut reader).unwrap();
    assert_eq!(stored, StoredContent {
        hashes,
        size: u64::try_from(len).unwrap(),
    });
    assert_eq!(reader.largest, COPY_BUFFER_SIZE);
    assert_eq!(reader.reads, 4);
    assert_eq!(
        fs::metadata(files.content_path(&hashes.blake3))
            .unwrap()
            .len(),
        u64::try_from(len).unwrap()
    );

    // The writer streams too: what it is given in parts is stored whole.
    let mut writer = files.writer().unwrap();
    let mut parts = Pattern::new(len);
    let mut part = vec![0_u8; COPY_BUFFER_SIZE.checked_div(3).unwrap()];
    loop {
        let read = parts.read(&mut part).unwrap();
        if read == 0 {
            break;
        }
        writer.write_all(&part[..read]).unwrap();
    }
    assert_eq!(writer.size(), u64::try_from(len).unwrap());
    assert_eq!(writer.finish().unwrap(), stored);
    assert_eq!(files.stored().unwrap().len(), 1);
    store.close().unwrap();
}

/// A write that fails midway, because the reader fails or because the writer is
/// dropped before it finishes, leaves no content file, neither for the bytes written
/// so far nor for the whole content, and no temporary file.
#[test]
fn a_failed_write_leaves_no_content_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let files = store.fetch_files();
    let len = COPY_BUFFER_SIZE.checked_mul(2).unwrap();
    let mut whole = vec![0_u8; len];
    Pattern::new(len).read_exact(&mut whole).unwrap();
    let mut failing = Pattern::new(len);
    failing.fail_after = Some(COPY_BUFFER_SIZE);

    let error = files.write(&mut failing).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("cannot read the content to store in `"),
        "{error}"
    );
    assert_eq!(failing.given, COPY_BUFFER_SIZE);
    assert_eq!(files.stored().unwrap(), Vec::new());
    assert!(!files.contains(&expected(&whole).hashes.blake3));
    assert!(!files.contains(&expected(&whole[..COPY_BUFFER_SIZE]).hashes.blake3));
    assert_eq!(names(&files.temporary_dir()).unwrap(), Vec::<String>::new());

    let mut writer = files.writer().unwrap();
    writer.write_all(&whole[..COPY_BUFFER_SIZE]).unwrap();
    writer.flush().unwrap();
    let temporary = writer.temporary().to_path_buf();
    assert!(temporary.starts_with(files.temporary_dir()));
    assert_eq!(
        fs::metadata(&temporary).unwrap().len(),
        u64::try_from(COPY_BUFFER_SIZE).unwrap()
    );
    drop(writer);
    assert!(!temporary.exists());
    assert_eq!(files.stored().unwrap(), Vec::new());
    assert_eq!(names(&files.temporary_dir()).unwrap(), Vec::<String>::new());
    store.close().unwrap();
}

/// The fetch store's cleaning removes the content files that its caller does not
/// keep, and everything in the temporary directory, and nothing else.
#[test]
fn unreferenced_content_and_temporary_files_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let files = store.fetch_files();
    let kept = files.write(&mut &b"kept"[..]).unwrap();
    let dropped = files.write(&mut &b"dropped"[..]).unwrap();
    let left = files.writer().unwrap();
    let temporary = left.temporary().to_path_buf();
    std::mem::forget(left);
    fs::create_dir_all(files.temporary_dir().join("partial")).unwrap();
    fs::create_dir_all(files.git_dir().join("remote.git")).unwrap();
    let stray = files.content_dir().join("README");
    fs::write(&stray, "not content").unwrap();

    let keep = BTreeSet::from([kept.hashes.blake3]);
    assert_eq!(
        files
            .remove_unreferenced(|hash| keep.contains(hash))
            .unwrap(),
        1
    );
    assert!(files.contains(&kept.hashes.blake3));
    assert!(!files.contains(&dropped.hashes.blake3));
    assert!(temporary.exists());
    assert_eq!(files.remove_temporary().unwrap(), 2);
    assert_eq!(names(&files.temporary_dir()).unwrap(), Vec::<String>::new());
    assert!(files.git_dir().join("remote.git").is_dir());
    assert!(stray.is_file());
    assert_eq!(files.remove_temporary().unwrap(), 0);
    store.close().unwrap();
}

/// A wipe removes the fetch store's directory with the database, and the inventory
/// says whether there is one, also in a cache without a database.
#[test]
fn a_wipe_removes_the_fetch_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let files = store.fetch_files();
    let stored = files.write(&mut &b"content"[..]).unwrap();
    let mut txn = store.write().unwrap();
    txn.put(
        &SourceKey("s3://bucket/key".to_owned()),
        &file_source("e", stored),
    )
    .unwrap();
    txn.put(
        &PathKey(PathBuf::from("/w/vendor")),
        &destination("s3://bucket/"),
    )
    .unwrap();
    txn.commit().unwrap();
    fs::create_dir_all(files.git_dir().join("remote.git")).unwrap();
    store.close().unwrap();

    let inventory = Store::inventory(dir.path()).unwrap();
    assert!(inventory.fetch_dir);
    assert_eq!(inventory.entries, EntryCounts {
        sources: 1,
        destinations: 1,
        ..EntryCounts::default()
    });
    Store::wipe(dir.path()).unwrap();
    assert!(!dir.path().join(FETCH_DIR).exists());
    assert!(!dir.path().join("fetch.wiped").exists());
    assert!(!Store::inventory(dir.path()).unwrap().fetch_dir);

    // A fetch directory without a database is counted, and wiped.
    fs::create_dir_all(dir.path().join("fetch/tmp")).unwrap();
    let inventory = Store::inventory(dir.path()).unwrap();
    assert!(inventory.fetch_dir);
    assert!(inventory.entries.is_empty());
    assert_eq!(inventory.schema_version, None);
    Store::wipe(dir.path()).unwrap();
    assert_eq!(names(dir.path()).unwrap(), Vec::<String>::new());
}
