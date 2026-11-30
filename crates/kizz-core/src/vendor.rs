// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The `.kizz.vendor` file of a vendored mirror, which `fetch(..., vendor=True)`
//! keeps in the mirror's root as its record, in place of the destination record of
//! the fetch store.
//!
//! The file has one line per file of the mirror: the 64 lowercase hexadecimal digits
//! of the file's SHA-256 hash, two spaces, and the file's path relative to the root,
//! the lines sorted by path in byte order, and the file ends with a newline. So
//! `sha256sum --check .kizz.vendor` verifies the tree. It holds no URL, no revision
//! and no time, so it changes only when the vendored content changes. No path needs
//! the escapes of `sha256sum`, because the entry path rules reject newlines and
//! backslashes.
//!
//! Reading is strict: a hash that is not 64 lowercase hexadecimal digits, a
//! separator other than two spaces, a path that the entry path rules reject, a path
//! given twice, lines out of order or a last line without a newline make the file
//! malformed, and the error names the line.

use std::{collections::BTreeMap, fs, io, path::Path};

use kizz_store::Sha256Hash;

use crate::mirror::path_problem;

/// The name of the file, in the root of a vendored mirror.
pub const VENDOR_FILE: &str = ".kizz.vendor";

/// The files of a vendored mirror, by their paths relative to its root, in byte
/// order, with the SHA-256 hashes of their content.
pub type VendorList = BTreeMap<String, Sha256Hash>;

/// Why a `.kizz.vendor` file is malformed: the line, counted from 1, and what is
/// wrong with it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {problem}")]
pub struct VendorError {
    /// The line, counted from 1.
    pub line: usize,
    /// What is wrong with it.
    pub problem: String,
}

/// The text of the `.kizz.vendor` file that lists `files`.
#[must_use]
pub fn render(files: &VendorList) -> String {
    let mut text = String::new();
    for (path, hash) in files {
        text.push_str(&hash.to_string());
        text.push_str("  ");
        text.push_str(path);
        text.push('\n');
    }
    text
}

/// The value of the lowercase hexadecimal digit `digit`.
const fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit.wrapping_sub(b'0')),
        b'a'..=b'f' => Some(digit.wrapping_sub(b'a').wrapping_add(10)),
        _ => None,
    }
}

/// The hash that `digits` writes, when it is 64 lowercase hexadecimal digits.
fn hash_of(digits: &str) -> Option<Sha256Hash> {
    if digits.len() != 64 {
        return None;
    }
    let mut hash = [0_u8; 32];
    let (pairs, _) = digits.as_bytes().as_chunks::<2>();
    for (byte, [high, low]) in hash.iter_mut().zip(pairs) {
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(Sha256Hash(hash))
}

/// The files that the `.kizz.vendor` file `bytes` lists.
///
/// # Errors
///
/// A [`VendorError`] that names the first malformed line.
pub fn parse(bytes: &[u8]) -> Result<VendorList, VendorError> {
    let mut files = VendorList::new();
    if bytes.is_empty() {
        return Ok(files);
    }
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return Err(VendorError {
            line: bytes.split(|byte| *byte == b'\n').count(),
            problem: "it does not end with a newline".to_owned(),
        });
    };
    let mut previous: Option<&str> = None;
    for (index, line) in body.split(|byte| *byte == b'\n').enumerate() {
        let fail = |problem: String| {
            VendorError {
                line: index.saturating_add(1),
                problem,
            }
        };
        let line =
            std::str::from_utf8(line).map_err(|_| fail("it is not valid UTF-8".to_owned()))?;
        let digits = line.split(' ').next().unwrap_or_default();
        let hash = hash_of(digits).ok_or_else(|| {
            fail(format!(
                "{digits:?} is not a hash of 64 lowercase hexadecimal digits"
            ))
        })?;
        let path = line
            .get(64..)
            .and_then(|rest| rest.strip_prefix("  "))
            .ok_or_else(|| {
                fail("the hash and the path are not separated by two spaces".to_owned())
            })?;
        if let Some(problem) = path_problem(Path::new(path)) {
            return Err(fail(format!("the path {path:?} is rejected: {problem}")));
        }
        if path == VENDOR_FILE {
            return Err(fail(format!("it lists `{VENDOR_FILE}` itself")));
        }
        if let Some(before) = previous {
            if path == before {
                return Err(fail(format!("the path {path:?} is given twice")));
            }
            if path < before {
                return Err(fail(format!(
                    "the path {path:?} comes after {before:?}, but the lines are sorted by \
                     path in byte order"
                )));
            }
        }
        previous = Some(path);
        files.insert(path.to_owned(), hash);
    }
    Ok(files)
}

/// The files that the `.kizz.vendor` file in the directory `dir` lists, or `None`
/// when it has none.
///
/// # Errors
///
/// A message when the file is not a regular file, cannot be read, or is malformed,
/// which names the line.
pub fn read(dir: &Path) -> Result<Option<VendorList>, String> {
    let path = dir.join(VENDOR_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {},
        Ok(_) => {
            return Err(format!(
                "{} is not a regular file; `{VENDOR_FILE}` is the record of a vendored mirror, \
                 which kizz writes",
                path.display()
            ));
        },
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        },
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    }
    let bytes =
        fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    parse(&bytes).map(Some).map_err(|error| {
        format!(
            "{} is malformed: {error}; it is the record of the vendored mirror, which kizz \
             writes: correct the line, or remove the file, and the next vendoring takes the \
             files that match upstream and stops on any other",
            path.display()
        )
    })
}

/// Unit tests of the format.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use kizz_store::Sha256Hash;

    use super::{VendorError, VendorList, parse, render};

    /// The 64 digits of the hash whose every byte is `byte`.
    fn digits(byte: u8) -> String {
        Sha256Hash([byte; 32]).to_string()
    }

    /// The line of `parse`'s error for `text`.
    fn line_of(text: &str) -> usize {
        parse(text.as_bytes()).map_or_else(|error| error.line, |_| 0)
    }

    /// Rendering sorts by path in byte order (`a-b` before `a/b`), writes lowercase
    /// digits, two spaces and a newline after every line, and reads back; a path
    /// with spaces round-trips; an empty list is an empty file.
    #[test]
    fn render_and_parse_round_trip() {
        let files = VendorList::from([
            ("a/b".to_owned(), Sha256Hash([0xAB; 32])),
            ("a-b".to_owned(), Sha256Hash([1; 32])),
            ("with space/x y.md".to_owned(), Sha256Hash([2; 32])),
        ]);
        let text = render(&files);
        assert_eq!(
            text,
            format!(
                "{}  a-b\n{}  a/b\n{}  with space/x y.md\n",
                digits(1),
                digits(0xAB),
                digits(2)
            )
        );
        assert_eq!(parse(text.as_bytes()), Ok(files));
        assert_eq!(render(&VendorList::new()), "");
        assert_eq!(parse(b""), Ok(VendorList::new()));
    }

    /// Each malformed form names its line.
    #[test]
    fn malformed_lines_are_named() {
        let good = format!("{}  a.md\n", digits(1));
        let upper = digits(0xAB).to_uppercase();
        let short = digits(2).get(1..).unwrap_or_default().to_owned();
        assert_eq!(line_of(&format!("{good}{short}  b.md\n")), 2);
        assert_eq!(line_of(&format!("{good}{upper}  b.md\n")), 2);
        assert_eq!(line_of(&format!("{good}{} b.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{} *b.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  ../b.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  /b.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  a//b.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  a.md\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{}  b.md\n{good}", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  .kizz.vendor\n", digits(2))), 2);
        assert_eq!(line_of(&format!("{good}{}  b.md", digits(2))), 2);
        assert_eq!(line_of("\n"), 1);
        let error = parse(format!("{good}{good}").as_bytes());
        assert_eq!(
            error,
            Err(VendorError {
                line: 2,
                problem: "the path \"a.md\" is given twice".to_owned(),
            })
        );
    }
}
