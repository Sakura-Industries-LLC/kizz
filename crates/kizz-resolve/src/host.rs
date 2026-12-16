// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Validated host names.

use std::{fmt, str::FromStr};

/// The longest host name, in bytes, without the trailing dot.
const MAX_NAME: usize = 253;

/// The longest label of a host name, in bytes.
const MAX_LABEL: usize = 63;

/// A host name that a resolver can look up: dot-separated labels of ASCII letters,
/// digits and hyphens, at most 63 bytes each and 253 in all, none starting or ending
/// with a hyphen, and a last label that is not all digits, so no IPv4 address passes.
///
/// It is kept in lower case, without a trailing dot, so `Dogs.COM.` and `dogs.com`
/// are the same name. A wildcard such as `*.dogs.com` is not a host name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HostName(String);

/// Why a text is not a [`HostName`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HostNameError {
    /// The text is empty.
    #[error("the host name is empty")]
    Empty,
    /// The text is longer than 253 bytes.
    #[error("the host name `{0}` is longer than 253 characters")]
    TooLong(String),
    /// A label is empty, too long, or holds a character other than a letter, a
    /// digit or an inner hyphen.
    #[error("the host name `{name}` has an invalid label `{label}`")]
    InvalidLabel {
        /// The text as given.
        name: String,
        /// The offending label.
        label: String,
    },
    /// The last label is all digits: the text is an address, or a mistyped one.
    #[error("`{0}` is not a host name: its last label is a number")]
    Numeric(String),
}

impl HostName {
    /// Validate `text` as a host name.
    ///
    /// # Errors
    ///
    /// A [`HostNameError`] that quotes `text` when it is not a host name.
    pub fn new(text: &str) -> Result<Self, HostNameError> {
        let name = text.strip_suffix('.').unwrap_or(text);
        if name.is_empty() {
            return Err(HostNameError::Empty);
        }
        if name.len() > MAX_NAME {
            return Err(HostNameError::TooLong(text.to_owned()));
        }
        let mut last = "";
        for label in name.split('.') {
            if !valid_label(label) {
                return Err(HostNameError::InvalidLabel {
                    name: text.to_owned(),
                    label: label.to_owned(),
                });
            }
            last = label;
        }
        if last.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(HostNameError::Numeric(text.to_owned()));
        }
        Ok(Self(name.to_ascii_lowercase()))
    }

    /// The name, in lower case and without a trailing dot.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether `label` is a valid label of a host name.
fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

impl FromStr for HostName {
    type Err = HostNameError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

impl fmt::Display for HostName {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for HostName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
