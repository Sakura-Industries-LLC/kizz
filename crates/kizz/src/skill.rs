// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! `kizz skill`: the agent skill for kizz.
//!
//! The skill's source, `crates/kizz/skill/SKILL.md`, is embedded in the binary and
//! holds the placeholder [`VERSION_PLACEHOLDER`] once; `kizz skill` prints it with
//! the placeholder replaced by the version of the running kizz.

use std::process::ExitCode;

use crate::ui;

/// The source of the full skill, as the repository holds it.
pub(crate) const SOURCE: &str = include_str!("../skill/SKILL.md");

/// The placeholder of [`SOURCE`] that [`rendered`] replaces with the version.
pub(crate) const VERSION_PLACEHOLDER: &str = "{{kizz_version}}";

/// The full skill with its placeholder replaced by `version`.
fn render(
    source: &str,
    version: &str,
) -> String {
    source.replace(VERSION_PLACEHOLDER, version)
}

/// The full skill that `kizz skill` prints: [`SOURCE`] with its placeholder
/// replaced by the version of this kizz.
pub(crate) fn rendered() -> String {
    render(SOURCE, env!("CARGO_PKG_VERSION"))
}

/// Run `kizz skill`: print the full skill to standard output and return 0.
pub(crate) fn run() -> ExitCode {
    ui::print_text(&rendered());
    ExitCode::SUCCESS
}

/// Unit tests of the rendering of the skill.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert"
)]
mod tests {
    use super::{SOURCE, VERSION_PLACEHOLDER, render, rendered};

    /// The placeholder is replaced by the version, and nothing else changes.
    #[test]
    fn the_placeholder_is_replaced_by_the_version() {
        assert_eq!(
            render("a\nkizz `{{kizz_version}}`;\nb\n", "1.2.3"),
            "a\nkizz `1.2.3`;\nb\n"
        );
        assert_eq!(render("no placeholder\n", "1.2.3"), "no placeholder\n");
    }

    /// The embedded source holds the placeholder exactly once, and the rendered
    /// skill holds the crate version in its place and no placeholder.
    #[test]
    fn the_embedded_skill_holds_the_placeholder_once() {
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(SOURCE.matches(VERSION_PLACEHOLDER).count(), 1);
        let skill = rendered();
        assert!(!skill.contains("{{"), "{skill}");
        assert!(skill.contains(&format!("kizz `{version}`")), "{skill}");
        assert_eq!(skill, SOURCE.replacen(VERSION_PLACEHOLDER, version, 1));
    }
}
