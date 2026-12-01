// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Validators, revisions and the answer of a fetcher's cheap check.
//!
//! A validator is what a fetcher's cheap check compares: an `ETag`, a
//! Last-Modified time, a commit ID, a blob or tree ID, an S3 `ETag` or a digest of
//! an S3 listing. The caller never interprets it: it keeps the validator that a
//! check returned, stores it, and hands it back to the next check. A validator can
//! hold several parts, one of each kind, such as an `ETag` and a Last-Modified time
//! from one HTTP answer, or a commit ID and the blob ID at a path.
//!
//! A revision is what kizz shows for a source's version, such as a commit ID or
//! an `ETag`. It is for display only.

use std::fmt;

/// The kind of one part of a [`Validator`].
///
/// The order of the variants is the order of the parts in a validator, and the
/// names are stable, so that a store can encode a validator by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ValidatorKind {
    /// An HTTP entity tag, as the server sent it, quotes and weak marker included.
    ETag,
    /// An HTTP Last-Modified time, as the server sent it.
    LastModified,
    /// A git commit ID.
    Commit,
    /// A git blob or tree ID: the object at the source's path. For a source whose
    /// server sends no validator, a hash of the content, written `blake3:<hex>`.
    Object,
    /// The `ETag` of an S3 object.
    S3ETag,
    /// A digest of an S3 listing: the keys, `ETags` and sizes under a prefix.
    Listing,
}

impl ValidatorKind {
    /// Every kind, in the order of the parts in a validator.
    pub const ALL: [Self; 6] = [
        Self::ETag,
        Self::LastModified,
        Self::Commit,
        Self::Object,
        Self::S3ETag,
        Self::Listing,
    ];

    /// The kind's stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ETag => "etag",
            Self::LastModified => "last-modified",
            Self::Commit => "commit",
            Self::Object => "object",
            Self::S3ETag => "s3-etag",
            Self::Listing => "listing",
        }
    }

    /// The kind whose stable name is `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

impl fmt::Display for ValidatorKind {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a fetcher's cheap check compares, opaque to the caller.
///
/// It holds at most one part of each [`ValidatorKind`], sorted by kind, so two
/// validators with the same parts are equal and encode alike. A validator with no
/// part is what a source whose server sends no validator gets: it never matches,
/// so such a source is downloaded at every check and compared by hash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Validator {
    /// The parts, sorted by kind, one of each kind.
    parts: Vec<(ValidatorKind, String)>,
}

impl Validator {
    /// A validator of `parts`. When a kind is given twice, its first value is kept.
    pub fn new(parts: impl IntoIterator<Item = (ValidatorKind, String)>) -> Self {
        let mut sorted: Vec<(ValidatorKind, String)> = Vec::new();
        for (kind, value) in parts {
            if !sorted.iter().any(|(known, _)| *known == kind) {
                sorted.push((kind, value));
            }
        }
        sorted.sort_by_key(|(kind, _)| *kind);
        Self { parts: sorted }
    }

    /// A validator with no part, for a source whose server sends no validator.
    #[must_use]
    pub const fn none() -> Self {
        Self { parts: Vec::new() }
    }

    /// The parts, sorted by kind, for a store to encode.
    #[must_use]
    pub fn parts(&self) -> &[(ValidatorKind, String)] {
        &self.parts
    }

    /// The value of the part of `kind`, if the validator has one.
    #[must_use]
    pub fn get(
        &self,
        kind: ValidatorKind,
    ) -> Option<&str> {
        self.parts
            .iter()
            .find(|(known, _)| *known == kind)
            .map(|(_, value)| value.as_str())
    }

    /// Whether the validator has no part.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Whether this validator proves the same content as `other`: both have parts,
    /// and the parts are equal. A validator with no part matches nothing.
    #[must_use]
    pub fn matches(
        &self,
        other: &Self,
    ) -> bool {
        !self.is_empty() && self == other
    }
}

/// The version of a source that kizz shows, such as a commit ID or an `ETag`.
///
/// It is for display only: the [`Validator`] decides whether content changed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Revision(String);

impl Revision {
    /// The revision `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The revision's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Revision {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A source resolved by a check: the validator to keep, and the revision to show.
///
/// The content operations of a fetcher read the source at a resolved revision:
/// a git fetcher reads the commit that the validator names, so every file of one
/// check comes from one commit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Resolved {
    /// The validator to keep and hand to the next check.
    pub validator: Validator,
    /// The revision to show, such as a commit ID or an `ETag`; `None` when upstream
    /// names none.
    pub revision: Option<Revision>,
}

/// The answer of a fetcher's cheap check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The content is the one that the previous validator names.
    ///
    /// When the fetcher learned a newer validator for the same content, such as a
    /// moved commit whose blob or tree at the path is unchanged, it is given, so
    /// that the caller keeps it and the next check compares against it.
    Unchanged(Option<Resolved>),
    /// The content changed, or the caller had no validator: here is the new one.
    Changed(Resolved),
}

/// Unit tests for validators.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{Validator, ValidatorKind};

    /// Parts are sorted by kind, the first value of a repeated kind is kept, and
    /// two validators with the same parts given in another order are equal.
    #[test]
    fn parts_are_sorted_and_unique() {
        let first = Validator::new([
            (ValidatorKind::Object, "o1".to_owned()),
            (ValidatorKind::Commit, "c1".to_owned()),
            (ValidatorKind::Object, "o2".to_owned()),
        ]);
        let second = Validator::new([
            (ValidatorKind::Commit, "c1".to_owned()),
            (ValidatorKind::Object, "o1".to_owned()),
        ]);
        assert_eq!(first, second);
        assert_eq!(first.parts(), [
            (ValidatorKind::Commit, "c1".to_owned()),
            (ValidatorKind::Object, "o1".to_owned()),
        ]);
        assert_eq!(first.get(ValidatorKind::Object), Some("o1"));
        assert_eq!(first.get(ValidatorKind::ETag), None);
    }

    /// A validator with no part matches nothing, itself included, and one with
    /// parts matches an equal one only.
    #[test]
    fn an_empty_validator_never_matches() {
        assert!(!Validator::none().matches(&Validator::none()));
        let etag = Validator::new([(ValidatorKind::ETag, "\"a\"".to_owned())]);
        assert!(etag.matches(&etag.clone()));
        assert!(!etag.matches(&Validator::new([(ValidatorKind::ETag, "\"b\"".to_owned())])));
    }

    /// Every kind's name reads back to the kind.
    #[test]
    fn kind_names_read_back() {
        for kind in ValidatorKind::ALL {
            assert_eq!(ValidatorKind::from_name(kind.name()), Some(kind));
        }
        assert_eq!(ValidatorKind::from_name("sha1"), None);
    }
}
