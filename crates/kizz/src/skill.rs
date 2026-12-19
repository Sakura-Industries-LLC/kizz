// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! `kizz skill`: the agent skill for kizz.
//!
//! The skill's source, `crates/kizz/skill/SKILL.md`, is embedded in the binary and
//! holds the placeholder [`VERSION_PLACEHOLDER`] once; `kizz skill` prints it with
//! the placeholder replaced by the version of the running kizz.
//!
//! `kizz skill --install <dir>` writes the stub, `crates/kizz/skill/stub.md`, to
//! `<dir>/kizz/SKILL.md` instead. The stub tells an agent to run `kizz skill`, so it
//! never goes stale. A file there that differs from the stub is overwritten only
//! with `--force`; a file that is already the stub is left untouched.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::{cli::USAGE_ERROR, ui};

/// The source of the full skill, as the repository holds it.
pub(crate) const SOURCE: &str = include_str!("../skill/SKILL.md");

/// The stub that `kizz skill --install` writes, byte for byte.
pub(crate) const STUB: &str = include_str!("../skill/stub.md");

/// The placeholder of [`SOURCE`] that [`rendered`] replaces with the version.
pub(crate) const VERSION_PLACEHOLDER: &str = "{{kizz_version}}";

/// The error of `--force` without `--install`.
const FORCE_NEEDS_INSTALL: &str =
    "--force overwrites the file that --install writes, so it needs --install";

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

/// Run `kizz skill`: without `install`, print the full skill to standard output and
/// return 0; with it, install the stub into that skills directory. `force` without
/// `install` is a usage error.
pub(crate) fn run(
    install: Option<&Path>,
    force: bool,
) -> ExitCode {
    let Some(dir) = install else {
        if force {
            ui::print_error(FORCE_NEEDS_INSTALL);
            return ExitCode::from(USAGE_ERROR);
        }
        ui::print_text(&rendered());
        return ExitCode::SUCCESS;
    };
    match install_stub(dir, force) {
        Ok(Installed::Wrote(path)) => {
            ui::print_line(&format!("wrote {}", path.display()));
            ExitCode::SUCCESS
        },
        Ok(Installed::Unchanged(path)) => {
            ui::print_line(&format!(
                "{} is already the kizz skill stub",
                path.display()
            ));
            ExitCode::SUCCESS
        },
        Err(message) => {
            ui::print_error(&message);
            ExitCode::from(USAGE_ERROR)
        },
    }
}

/// What [`install_stub`] did, with the path of the stub.
#[derive(Debug, PartialEq, Eq)]
enum Installed {
    /// The stub was written.
    Wrote(PathBuf),
    /// The file was already the stub, and nothing was written.
    Unchanged(PathBuf),
}

/// Install [`STUB`] as `dir/kizz/SKILL.md`, creating `dir` and `dir/kizz` when
/// missing. A missing file is created through a temporary file and a rename; a
/// file whose bytes are the stub's is left as it is; any other existing path, a
/// path that is not a regular file after following links included, is refused
/// unless `force` is set, and then written in place, following a link, as
/// [`crate::execute::replace`] does.
///
/// # Errors
///
/// A message that names the path: the refusal without `force`, which names
/// `--force` too, or the error of creating a directory, reading or writing.
fn install_stub(
    dir: &Path,
    force: bool,
) -> Result<Installed, String> {
    let parent = dir.join("kizz");
    fs::create_dir_all(&parent)
        .map_err(|error| format!("cannot create the directory {}: {error}", parent.display()))?;
    let path = parent.join("SKILL.md");
    if is_stub(&path)? {
        return Ok(Installed::Unchanged(path));
    }
    let exists = match fs::symlink_metadata(&path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    if exists && !force {
        return Err(format!(
            "{} exists and is not the kizz skill stub; pass --force to overwrite it",
            path.display()
        ));
    }
    crate::execute::replace(&path, STUB.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(Installed::Wrote(path))
}

/// Whether `path` is, after following links, a regular file whose bytes are
/// [`STUB`]. A missing path, or one that is not a regular file, is not, and is
/// never read.
///
/// # Errors
///
/// The error of reading the path's metadata or the file, with the path.
fn is_stub(path: &Path) -> Result<bool, String> {
    let cannot_read = |error: io::Error| format!("cannot read {}: {error}", path.display());
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            Ok(fs::read(path).map_err(cannot_read)? == STUB.as_bytes())
        },
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(cannot_read(error)),
    }
}

/// Unit tests of the rendering of the skill and the installation of the stub.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: the tests assert and fail on any error"
)]
mod tests {
    use std::{fs, os::unix::fs::MetadataExt};

    use super::{Installed, SOURCE, STUB, VERSION_PLACEHOLDER, install_stub, render, rendered};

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

    /// The stub starts with the same frontmatter and copyright comment as the full
    /// skill, and holds no placeholder, no version and no rule of kizz.
    #[test]
    fn the_stub_shares_the_skill_frontmatter_and_holds_no_version() {
        let split = |text: &'static str| text.split_once("-->\n").expect("no copyright comment");
        let (stub_head, stub_body) = split(STUB);
        assert_eq!(stub_head, split(SOURCE).0);
        assert!(stub_body.contains("`kizz skill`"), "{STUB}");
        assert!(!STUB.contains("{{"), "{STUB}");
        assert!(!STUB.contains(env!("CARGO_PKG_VERSION")), "{STUB}");
        assert!(!stub_body.contains("run("), "{STUB}");
    }

    /// The stub is installed once, with the parents created; a second run leaves
    /// the file untouched; a different file is refused without `force` and
    /// written in place with it.
    #[test]
    fn install_writes_refuses_and_forces() {
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().join("a/skills");
        let path = dir.join("kizz/SKILL.md");
        assert_eq!(
            install_stub(&dir, false),
            Ok(Installed::Wrote(path.clone()))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), STUB);
        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(
            install_stub(&dir, true),
            Ok(Installed::Unchanged(path.clone()))
        );
        fs::write(&path, "mine\n").unwrap();
        let refusal = install_stub(&dir, false).unwrap_err();
        assert!(refusal.contains(&path.display().to_string()), "{refusal}");
        assert!(refusal.contains("--force"), "{refusal}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
        assert_eq!(install_stub(&dir, true), Ok(Installed::Wrote(path.clone())));
        assert_eq!(fs::read_to_string(&path).unwrap(), STUB);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    }
}
