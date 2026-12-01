// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! The rules for the relative path of a tree entry.
//!
//! A tree that kizz mirrors comes from upstream, so its entry paths are checked
//! before anything is written: an entry path with a `..` component, an absolute
//! path, an empty segment, a NUL, a newline or a backslash is rejected.

/// What is wrong with a tree entry path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryPathProblem {
    /// The path holds a NUL character.
    #[error("it holds a NUL character")]
    Nul,
    /// The path holds a newline.
    #[error("it holds a newline")]
    Newline,
    /// The path holds a backslash.
    #[error("it holds a backslash")]
    Backslash,
    /// The path is absolute.
    #[error("it is absolute")]
    Absolute,
    /// The path is empty, or has an empty segment between two `/`s or at its end.
    #[error("it has an empty segment")]
    EmptySegment,
    /// The path has a `..` component.
    #[error("it has a `..` component")]
    ParentComponent,
}

/// A tree entry path that the entry path rules reject.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the tree entry path {path:?} is rejected because {problem}; an entry path is relative, \
     with no `..` component, no empty segment, and no NUL, newline or backslash"
)]
pub struct EntryPathError {
    /// The rejected path.
    pub path: String,
    /// What is wrong with it.
    pub problem: EntryPathProblem,
}

/// Check the relative path of a tree entry, such as `docs/guide/intro.md`.
///
/// # Errors
///
/// Returns [`EntryPathError`] when the path has a `..` component, is absolute,
/// has an empty segment (the empty path included), or holds a NUL, a newline or a
/// backslash.
pub fn validate_entry_path(path: &str) -> Result<(), EntryPathError> {
    entry_path_problem(path).map_or(Ok(()), |problem| {
        Err(EntryPathError {
            path: path.to_owned(),
            problem,
        })
    })
}

/// The first problem of the entry path `path`, if it has one.
fn entry_path_problem(path: &str) -> Option<EntryPathProblem> {
    if path.contains('\0') {
        Some(EntryPathProblem::Nul)
    } else if path.contains('\n') {
        Some(EntryPathProblem::Newline)
    } else if path.contains('\\') {
        Some(EntryPathProblem::Backslash)
    } else if path.starts_with('/') {
        Some(EntryPathProblem::Absolute)
    } else if path.split('/').any(str::is_empty) {
        Some(EntryPathProblem::EmptySegment)
    } else if path.split('/').any(|segment| segment == "..") {
        Some(EntryPathProblem::ParentComponent)
    } else {
        None
    }
}

/// Unit tests for the entry path rules.
#[cfg(test)]
#[allow(clippy::disallowed_macros, reason = "test code: the tests assert")]
mod tests {
    use super::{EntryPathProblem, validate_entry_path};

    /// Each of the six rejected forms is rejected with its problem.
    #[test]
    fn rejects_each_form() {
        let cases = [
            ("a/../b", EntryPathProblem::ParentComponent),
            ("..", EntryPathProblem::ParentComponent),
            ("/etc/passwd", EntryPathProblem::Absolute),
            ("a//b", EntryPathProblem::EmptySegment),
            ("a/", EntryPathProblem::EmptySegment),
            ("", EntryPathProblem::EmptySegment),
            ("a\0b", EntryPathProblem::Nul),
            ("a\nb", EntryPathProblem::Newline),
            ("a\\b", EntryPathProblem::Backslash),
        ];
        for (path, problem) in cases {
            let error = validate_entry_path(path).unwrap_err();
            assert_eq!(error.problem, problem, "{path:?}");
            assert_eq!(error.path, path);
        }
    }

    /// The message escapes the path and says what an entry path may be.
    #[test]
    fn message_names_path_and_rule() {
        let message = validate_entry_path("a\nb").unwrap_err().to_string();
        assert!(message.contains(r#""a\nb""#), "{message}");
        assert!(message.contains("holds a newline"), "{message}");
        assert!(message.contains("an entry path is relative"), "{message}");
    }

    /// Ordinary nested paths pass, dots inside a name included.
    #[test]
    fn accepts_ordinary_paths() {
        for path in [
            "README.md",
            "docs/guide/intro.md",
            "a/b/c/d/e.txt",
            ".hidden/..name",
            "x..y/file",
        ] {
            assert_eq!(validate_entry_path(path), Ok(()), "{path:?}");
        }
    }
}
