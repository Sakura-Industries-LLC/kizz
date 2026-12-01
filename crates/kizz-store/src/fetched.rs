// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The records of the fetch store: what kizz knows about each fetched source, and
//! about each mirror it keeps in a project.
//!
//! * A [`SourceRecord`], keyed by the canonical URL of its source as a [`SourceKey`],
//!   holds the source's validator, its resolved revision for display, the wall-clock time
//!   of its last successful check, and its content: for a file, its BLAKE3 hash, SHA-256
//!   hash, size and executable bit; for a tree, its entries. There is one record per URL,
//!   with the latest content only: writing a record replaces the one before it.
//! * A [`DestinationRecord`], keyed by the absolute directory of a mirror that is not
//!   vendored, as a [`PathKey`], holds the source URL, the files the fetch wrote with
//!   their hashes, and the directories it created. Because the key is the directory's
//!   path, the records of the mirrors in a directory and below it are the prefix scan of
//!   [`path_prefix`](crate::path_prefix).
//!
//! The content itself is in files under `<cache>/fetch/`, which
//! [`content`](crate::content) writes and reads.
//!
//! Every type here is encoded by the store's rules: definite lengths, fields in a
//! fixed order, and sets and maps sorted by key. A validator is encoded by the
//! stable names of its kinds, so a stored validator reads back as the same
//! [`Validator`]. Paths are byte strings, so paths that are not UTF-8 survive
//! unchanged.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

use kizz_fetch::Validator;
use minicbor::{Decode, Decoder, Encode, Encoder, bytes::ByteArray, decode, encode};

use crate::{
    records::{Family, PathKey, Record, RecordKey},
    step::ContentHash,
};

/// The key of a source record: the canonical URL of the source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceKey(pub String);

impl RecordKey for SourceKey {
    fn encode_key(
        &self,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(self.0.as_bytes());
    }

    fn decode_key(bytes: &[u8]) -> Option<Self> {
        std::str::from_utf8(bytes)
            .ok()
            .map(|url| Self(url.to_owned()))
    }
}

/// A SHA-256 hash of a file's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Hash(pub [u8; 32]);

impl std::fmt::Display for Sha256Hash {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl<C> Encode<C> for Sha256Hash {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(&self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for Sha256Hash {
    fn decode(
        d: &mut Decoder<'b>,
        ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        ByteArray::<32>::decode(d, ctx).map(|bytes| Self(bytes.into()))
    }
}

/// The hashes of stored content: the BLAKE3 hash, which names its content file, and
/// the SHA-256 hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub struct ContentHashes {
    /// The BLAKE3 hash, which names the content file.
    #[n(0)]
    pub blake3: ContentHash,
    /// The SHA-256 hash.
    #[n(1)]
    pub sha256: Sha256Hash,
}

/// A path relative to the root of a fetched tree or of a mirror's destination.
///
/// The empty path is the root itself.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelativePath(pub PathBuf);

impl RelativePath {
    /// The path `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl<C> Encode<C> for RelativePath {
    fn encode<W: encode::Write>(
        &self,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.bytes(self.0.as_os_str().as_bytes())?.ok()
    }
}

impl<'b, C> Decode<'b, C> for RelativePath {
    fn decode(
        d: &mut Decoder<'b>,
        _ctx: &mut C,
    ) -> Result<Self, decode::Error> {
        Ok(Self(PathBuf::from(OsStr::from_bytes(d.bytes()?))))
    }
}

/// The content of a file source: its hashes, its size and its executable bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct FileContent {
    /// The hashes of the content; its BLAKE3 hash names the content file.
    #[n(0)]
    pub hashes: ContentHashes,
    /// The size in bytes.
    #[n(1)]
    pub size: u64,
    /// Whether upstream marks the file executable; always `false` for the schemes
    /// that have no executable bit.
    #[n(2)]
    pub executable: bool,
}

/// The kind of an entry of a tree source, as its fetcher listed it.
///
/// Only a file has content that kizz stores and mirrors; a symbolic link or a
/// submodule is kept in the entry list so that a mirror can name it when it would
/// have to write it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum TreeEntryKind {
    /// A regular file.
    #[n(0)]
    File,
    /// A symbolic link.
    #[n(1)]
    SymbolicLink,
    /// A git submodule.
    #[n(2)]
    Submodule,
}

/// One entry of a tree source.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct TreeEntry {
    /// The upstream ID of the entry, such as a git blob ID or an S3 `ETag`.
    #[n(0)]
    pub upstream_id: String,
    /// The size in bytes, known from the upstream listing or once the content is
    /// stored, and `None` otherwise.
    #[n(1)]
    pub size: Option<u64>,
    /// Whether upstream marks the entry executable.
    #[n(2)]
    pub executable: bool,
    /// The hashes of the entry's content when it is stored, and `None` when its
    /// content has not been fetched; only a file's content is ever stored.
    #[n(3)]
    pub stored: Option<ContentHashes>,
    /// File, symbolic link or submodule.
    #[n(4)]
    pub kind: TreeEntryKind,
}

/// The kind of a source: one file, or a tree of files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    /// One file.
    File,
    /// A tree of files.
    Tree,
}

/// The content of a source, by its kind.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum SourceContent {
    /// The content of one file.
    #[n(0)]
    File {
        /// The file.
        #[n(0)]
        file: FileContent,
    },
    /// The entries of a tree, by their paths relative to the tree's root, sorted.
    #[n(1)]
    Tree {
        /// The entries.
        #[n(0)]
        entries: BTreeMap<RelativePath, TreeEntry>,
    },
}

impl SourceContent {
    /// The kind of the source.
    #[must_use]
    pub const fn kind(&self) -> SourceKind {
        match self {
            Self::File { .. } => SourceKind::File,
            Self::Tree { .. } => SourceKind::Tree,
        }
    }

    /// The BLAKE3 hash of every content file that this content references: the
    /// file's, or the stored entries' of a tree.
    pub fn content_hashes(&self) -> impl Iterator<Item = &ContentHash> {
        let (file, entries) = match self {
            Self::File { file } => (Some(&file.hashes.blake3), None),
            Self::Tree { entries } => (None, Some(entries)),
        };
        file.into_iter().chain(
            entries
                .into_iter()
                .flat_map(|entries| entries.values())
                .filter_map(|entry| entry.stored.as_ref().map(|hashes| &hashes.blake3)),
        )
    }
}

/// What the fetch store knows about one source, by its canonical URL.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct SourceRecord {
    /// The validator that the last successful check returned, which the next check
    /// hands back to the fetcher.
    #[cbor(n(0), with = "validator_parts")]
    pub validator: Validator,
    /// The resolved revision, such as a commit ID or an `ETag`, for display only;
    /// `None` when upstream names none.
    #[n(1)]
    pub revision: Option<String>,
    /// The wall-clock time of the last successful check, in nanoseconds since the
    /// Unix epoch.
    #[n(2)]
    pub checked_at_nanos: u64,
    /// The content: the file's or the tree's.
    #[n(3)]
    pub content: SourceContent,
}

impl SourceRecord {
    /// The kind of the source.
    #[must_use]
    pub const fn kind(&self) -> SourceKind {
        self.content.kind()
    }
}

impl Record for SourceRecord {
    type Key = SourceKey;

    const FAMILY: Family = Family::Source;
}

/// What the fetch store knows about one mirror that is not vendored, by the absolute
/// path of its destination directory.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct DestinationRecord {
    /// The canonical URL of the mirrored source.
    #[n(0)]
    pub source: String,
    /// The files that the fetch wrote, by their paths relative to the destination,
    /// with the hashes of the content it wrote.
    #[n(1)]
    pub files: BTreeMap<RelativePath, ContentHashes>,
    /// The directories that the fetch created, relative to the destination; the
    /// empty path is the destination itself.
    #[n(2)]
    pub created_dirs: BTreeSet<RelativePath>,
}

impl Record for DestinationRecord {
    type Key = PathKey;

    const FAMILY: Family = Family::Destination;
}

/// Encodes and decodes a [`Validator`] as a definite-length CBOR array of its parts,
/// sorted by kind, each an array of the kind's stable name and the value.
mod validator_parts {
    use kizz_fetch::{Validator, ValidatorKind};
    use minicbor::{Decoder, Encoder, decode::Error as DecodeError, encode::Error as EncodeError};

    /// Encodes `validator` as an array of `[name, value]` arrays.
    pub fn encode<C, W: minicbor::encode::Write>(
        validator: &Validator,
        e: &mut Encoder<W>,
        _ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        let parts = validator.parts();
        e.array(u64::try_from(parts.len()).unwrap_or(u64::MAX))?;
        for (kind, value) in parts {
            e.array(2)?.str(kind.name())?.str(value)?;
        }
        Ok(())
    }

    /// Decodes a validator from an array of `[name, value]` arrays; an unknown kind
    /// name, or a kind given twice, is an error.
    pub fn decode<C>(
        d: &mut Decoder<'_>,
        _ctx: &mut C,
    ) -> Result<Validator, DecodeError> {
        let Some(len) = d.array()? else {
            return Err(DecodeError::message("a validator has a definite length"));
        };
        let mut parts: Vec<(ValidatorKind, String)> = Vec::new();
        for _ in 0..len {
            if d.array()? != Some(2) {
                return Err(DecodeError::message(
                    "a validator part is an array of two items",
                ));
            }
            let Some(kind) = ValidatorKind::from_name(d.str()?) else {
                return Err(DecodeError::message("a validator part has an unknown kind"));
            };
            if parts.iter().any(|(known, _)| *known == kind) {
                return Err(DecodeError::message("a validator has a kind twice"));
            }
            parts.push((kind, d.str()?.to_owned()));
        }
        Ok(Validator::new(parts))
    }
}

/// Unit tests for the encoding of the fetch-store records.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use kizz_fetch::ValidatorKind;

    use super::*;
    use crate::database_key;

    /// The hashes `n` and `n + 1`.
    fn hashes(n: u8) -> ContentHashes {
        ContentHashes {
            blake3: ContentHash([n; 32]),
            sha256: Sha256Hash([n.wrapping_add(1); 32]),
        }
    }

    /// Encodes `record` twice, checks that both encodings are equal and decode back
    /// to it, and returns them.
    fn encode_stably<R: Record + PartialEq + std::fmt::Debug>(record: &R) -> Vec<u8> {
        let first = minicbor::to_vec(record).unwrap();
        let second = minicbor::to_vec(record).unwrap();
        assert_eq!(first, second);
        assert_eq!(&minicbor::decode::<R>(&first).unwrap(), record);
        first
    }

    #[test]
    fn source_keys_round_trip_and_start_with_the_family_prefix() {
        let key = SourceKey("https://example.com/a/b.txt".to_owned());
        let mut bytes = Vec::new();
        key.encode_key(&mut bytes);
        assert_eq!(SourceKey::decode_key(&bytes), Some(key.clone()));
        assert_eq!(SourceKey::decode_key(b"\xFF"), None);
        assert_eq!(
            database_key::<SourceRecord>(&key),
            b"source/https://example.com/a/b.txt"
        );
        assert_eq!(
            database_key::<DestinationRecord>(&PathKey(PathBuf::from("/w/vendor"))),
            b"destination//w/vendor"
        );
    }

    /// A file source with every validator kind, one kind at a time and all together,
    /// and with none, round-trips, with and without a revision.
    #[test]
    fn a_file_source_round_trips_with_every_validator_kind() {
        let mut validators: Vec<Validator> = ValidatorKind::ALL
            .into_iter()
            .map(|kind| Validator::new([(kind, format!("value of {kind}"))]))
            .collect();
        validators.push(Validator::new(
            ValidatorKind::ALL
                .into_iter()
                .rev()
                .map(|kind| (kind, format!("{kind}!"))),
        ));
        validators.push(Validator::none());
        for validator in validators {
            for revision in [None, Some("0123abc".to_owned())] {
                let record = SourceRecord {
                    validator: validator.clone(),
                    revision,
                    checked_at_nanos: 1_700_000_000_000_000_000,
                    content: SourceContent::File {
                        file: FileContent {
                            hashes: hashes(3),
                            size: 12,
                            executable: true,
                        },
                    },
                };
                encode_stably(&record);
                assert_eq!(record.kind(), SourceKind::File);
                assert_eq!(record.content.content_hashes().collect::<Vec<_>>(), [
                    &ContentHash([3; 32])
                ]);
            }
        }
    }

    /// A tree source round-trips with entries whose content is stored and entries
    /// whose content is not, and its entries encode sorted by path whatever the
    /// insertion order.
    #[test]
    fn a_tree_source_round_trips_whether_its_entries_are_stored_or_not() {
        let entry = |n: u8, stored: bool| {
            TreeEntry {
                upstream_id: format!("blob-{n}"),
                size: (n != 3).then_some(u64::from(n)),
                executable: n.is_multiple_of(2),
                stored: stored.then(|| hashes(n)),
                kind: if stored {
                    TreeEntryKind::File
                } else {
                    TreeEntryKind::SymbolicLink
                },
            }
        };
        let pairs: Vec<(RelativePath, TreeEntry)> = ["docs/b.md", "a.md", "docs/a/z.svg"]
            .into_iter()
            .zip(1_u8..)
            .map(|(path, n)| (RelativePath::new(path), entry(n, n != 2)))
            .collect();
        let forward: BTreeMap<RelativePath, TreeEntry> = pairs.iter().cloned().collect();
        let backward: BTreeMap<RelativePath, TreeEntry> = pairs.into_iter().rev().collect();
        let record = |entries| {
            SourceRecord {
                validator: Validator::new([
                    (ValidatorKind::Object, "tree-1".to_owned()),
                    (ValidatorKind::Commit, "1234abcd".to_owned()),
                ]),
                revision: Some("1234abcd".to_owned()),
                checked_at_nanos: 5,
                content: SourceContent::Tree { entries },
            }
        };
        let tree = record(forward);
        assert_eq!(encode_stably(&tree), encode_stably(&record(backward)));
        assert_eq!(tree.kind(), SourceKind::Tree);
        let stored: BTreeSet<&ContentHash> = tree.content.content_hashes().collect();
        let expected: BTreeSet<&ContentHash> =
            [&ContentHash([1; 32]), &ContentHash([3; 32])].into();
        assert_eq!(stored, expected);

        let empty = record(BTreeMap::new());
        encode_stably(&empty);
        assert_eq!(empty.content.content_hashes().count(), 0);
        assert_ne!(
            minicbor::to_vec(&empty).unwrap(),
            minicbor::to_vec(&tree).unwrap()
        );
    }

    /// A destination record round-trips with files, hashes and created directories,
    /// and equal records encode to equal bytes whatever the insertion order.
    #[test]
    fn a_destination_record_round_trips() {
        let files = [("b.txt", 2), ("a/c.txt", 3), ("a.txt", 1)];
        let dirs = ["a", "", "a/deep"];
        let record = |reverse: bool| {
            let mut files: Vec<_> = files.to_vec();
            let mut dirs: Vec<_> = dirs.to_vec();
            if reverse {
                files.reverse();
                dirs.reverse();
            }
            DestinationRecord {
                source: "git+https://host/org/repo.git//docs/?ref=main".to_owned(),
                files: files
                    .into_iter()
                    .map(|(path, n)| (RelativePath::new(path), hashes(n)))
                    .collect(),
                created_dirs: dirs.into_iter().map(RelativePath::new).collect(),
            }
        };
        let forward = record(false);
        assert_eq!(encode_stably(&forward), encode_stably(&record(true)));
        assert_eq!(forward.files.len(), 3);
        assert_eq!(forward.created_dirs.len(), 3);
        encode_stably(&DestinationRecord {
            source: "s3://bucket/prefix/".to_owned(),
            files: BTreeMap::new(),
            created_dirs: BTreeSet::new(),
        });
    }

    /// A stored validator reads back by the names of its kinds; one with an unknown
    /// kind, or with a kind twice, is refused.
    #[test]
    fn a_malformed_validator_is_refused() {
        let decode_parts = |parts: &[(&str, &str)]| {
            let mut e = Encoder::new(Vec::new());
            e.array(u64::try_from(parts.len()).unwrap()).unwrap();
            for (name, value) in parts {
                e.array(2).unwrap().str(name).unwrap().str(value).unwrap();
            }
            let bytes = e.into_writer();
            validator_parts::decode(&mut Decoder::new(&bytes), &mut ())
        };
        assert_eq!(
            decode_parts(&[("s3-etag", "y"), ("etag", "x")]).unwrap(),
            Validator::new([
                (ValidatorKind::ETag, "x".to_owned()),
                (ValidatorKind::S3ETag, "y".to_owned()),
            ])
        );
        assert!(decode_parts(&[("crc", "x")]).is_err());
        assert!(decode_parts(&[("etag", "x"), ("etag", "y")]).is_err());
    }
}
