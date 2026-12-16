// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Tag names, tag expressions, and task selection.
//!
//! A tag expression is one or more build tags separated by whitespace, such as
//! `fix ci`. Tag matching is ASCII case-insensitive. It selects every task carrying
//! any of its tags, and a task that matches several of them is selected once.

use std::{fmt, str::FromStr};

use thiserror::Error;

use crate::tasks::Task;

/// The rule every tag name follows, as error messages state it.
pub const TARGET_NAME_RULE: &str = "tag names use only letters, digits, `_` and `-`";

/// Whether `name` is a valid tag or task name: one or more ASCII letters, digits,
/// `_` and `-`.
#[must_use]
pub fn is_valid_target(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The canonical (ASCII lowercase) form of a tag or task name.
#[must_use]
pub fn canonical_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Whether two tag or task names match, ignoring ASCII case.
#[must_use]
pub fn names_equal(
    left: &str,
    right: &str,
) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Why a tag expression is malformed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TargetExprError {
    /// No tag was given.
    #[error("invalid tag expression `{expression}`: at least one tag is required")]
    MissingTarget {
        /// The whole expression.
        expression: String,
    },
    /// A tag in the expression is not a valid tag name.
    #[error(
        "invalid tag expression `{expression}`: invalid tag name `{target}`: {}",
        TARGET_NAME_RULE
    )]
    InvalidTarget {
        /// The whole expression.
        expression: String,
        /// The invalid tag.
        target: String,
    },
}

/// A parsed tag expression: one or more distinct canonical (lowercase) tag names,
/// in the order written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetExpr {
    /// The distinct canonical tags, in the order written.
    targets: Vec<String>,
}

impl TargetExpr {
    /// Parse a list of tag words (such as positional arguments from `kizz build fix ci`).
    ///
    /// # Errors
    ///
    /// Returns [`TargetExprError::MissingTarget`] when `tags` is empty, or
    /// [`TargetExprError::InvalidTarget`] when any tag is invalid.
    pub fn from_tags<S: AsRef<str>>(tags: &[S]) -> Result<Self, TargetExprError> {
        let expression = tags.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(" ");
        if tags.is_empty() {
            return Err(TargetExprError::MissingTarget { expression });
        }
        let mut parsed: Vec<String> = Vec::new();
        for raw in tags {
            let tag = raw.as_ref();
            if !is_valid_target(tag) {
                return Err(TargetExprError::InvalidTarget {
                    expression,
                    target: tag.to_owned(),
                });
            }
            let canonical = canonical_name(tag);
            if !parsed.contains(&canonical) {
                parsed.push(canonical);
            }
        }
        Ok(Self { targets: parsed })
    }

    /// The distinct canonical tags of the expression, in the order written.
    #[must_use]
    pub fn targets(&self) -> &[String] {
        &self.targets
    }

    /// The tasks the expression selects, in the order of `tasks`, each once, with the
    /// requested canonical tags that selected it.
    #[must_use]
    pub fn select<'tasks>(
        &self,
        tasks: &'tasks [Task],
    ) -> Vec<Selected<'tasks>> {
        tasks
            .iter()
            .filter_map(|task| {
                let selected: Vec<String> = self
                    .targets
                    .iter()
                    .filter(|target| task.targets.iter().any(|t| names_equal(t, target)))
                    .cloned()
                    .collect();
                (!selected.is_empty()).then_some(Selected { task, selected })
            })
            .collect()
    }
}

impl FromStr for TargetExpr {
    type Err = TargetExprError;

    fn from_str(expression: &str) -> Result<Self, Self::Err> {
        let words: Vec<&str> = expression.split_whitespace().collect();
        if words.is_empty() {
            return Err(TargetExprError::MissingTarget {
                expression: expression.to_owned(),
            });
        }
        Self::from_tags(&words)
    }
}

impl fmt::Display for TargetExpr {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.targets.join(" "))
    }
}

/// A task that a tag expression selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected<'tasks> {
    /// The task.
    pub task: &'tasks Task,
    /// The requested canonical tags that selected the task, in the order of the
    /// expression.
    pub selected: Vec<String>,
}

/// Unit tests for tag names, expressions, and selection.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::path::PathBuf;

    use kizz_store::TaskId;

    use super::{TargetExpr, TargetExprError, is_valid_target};
    use crate::tasks::{Task, TaskOptions};

    /// A task in `kizz.md` at `index`, tagged with `targets`.
    fn task(
        index: u32,
        targets: &[&str],
    ) -> Task {
        Task {
            id: TaskId {
                file: PathBuf::from("/work/kizz.md"),
                index,
            },
            relative_file: PathBuf::from("kizz.md"),
            line: 1,
            name: format!("task-{index}"),
            heading: None,
            doc: None,
            targets: targets.iter().map(|&target| target.to_owned()).collect(),
            options: TaskOptions::default(),
            source: String::new(),
        }
    }

    /// Tag names use letters, digits, `_` and `-`, and nothing else.
    #[test]
    fn target_names_use_letters_digits_and_two_marks() {
        for name in [
            "ci",
            "check",
            "CI",
            "v1",
            "lint_all",
            "pre-commit",
            "0",
            "a_b-cD9",
        ] {
            assert!(is_valid_target(name), "{name}");
        }
        for name in [
            "", "ci!", "a b", "a+b", "a/b", "a.b", "é", "a:b", "*", "a\tb",
        ] {
            assert!(!is_valid_target(name), "{name:?}");
        }
    }

    /// Space-separated tags parse, normalize to lowercase, keep order, and drop
    /// duplicates.
    #[test]
    fn expressions_parse_tags_and_deduplicate_case_insensitively() {
        let one: TargetExpr = "CI".parse().unwrap();
        assert_eq!(one.targets(), ["ci"]);
        let multi: TargetExpr = "fix CI lint".parse().unwrap();
        assert_eq!(multi.targets(), ["fix", "ci", "lint"]);
        assert_eq!(multi.to_string(), "fix ci lint");
        let repeated: TargetExpr = "ci check CI".parse().unwrap();
        assert_eq!(repeated.targets(), ["ci", "check"]);
        let from_slice = TargetExpr::from_tags(&["Fix", "ci", "fix"]).unwrap();
        assert_eq!(from_slice.targets(), ["fix", "ci"]);
    }

    /// Malformed expressions are errors that name the expression.
    #[test]
    fn malformed_expressions_are_errors() {
        for expression in ["", "   "] {
            assert_eq!(
                expression.parse::<TargetExpr>(),
                Err(TargetExprError::MissingTarget {
                    expression: expression.to_owned()
                }),
                "{expression:?}"
            );
        }
        assert_eq!(
            TargetExpr::from_tags::<&str>(&[]),
            Err(TargetExprError::MissingTarget {
                expression: String::new()
            })
        );
        for (expression, target) in [("ci!", "ci!"), ("ci+check", "ci+check"), ("ci a.b", "a.b")] {
            let error = expression.parse::<TargetExpr>().unwrap_err();
            assert_eq!(error, TargetExprError::InvalidTarget {
                expression: expression.to_owned(),
                target: target.to_owned()
            });
            assert!(error.to_string().contains(target), "{error}");
        }
    }

    /// Selection matches case-insensitively and selects each matching task once.
    #[test]
    fn selection_is_case_insensitive_and_unique() {
        let tasks = [
            task(0, &["CI", "Check"]),
            task(1, &["lint"]),
            task(2, &["check"]),
            task(3, &["docs", "ci"]),
        ];

        let expr: TargetExpr = "check CI".parse().unwrap();
        let selected = expr.select(&tasks);
        let indexes: Vec<u32> = selected.iter().map(|s| s.task.id.index).collect();
        assert_eq!(indexes, [0, 2, 3]);
        assert_eq!(selected[0].selected, ["check", "ci"]);
        assert_eq!(selected[1].selected, ["check"]);
        assert_eq!(selected[2].selected, ["ci"]);

        let one: TargetExpr = "LINT".parse().unwrap();
        let indexes: Vec<u32> = one.select(&tasks).iter().map(|s| s.task.id.index).collect();
        assert_eq!(indexes, [1]);

        let none: TargetExpr = "release".parse().unwrap();
        assert_eq!(none.select(&tasks), Vec::new());
    }
}
