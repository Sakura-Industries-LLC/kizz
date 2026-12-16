// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Dynamic shell completion helpers and `kizz completions <shell>`.
//!
//! Completion callbacks discover `kizz.md` files directly without acquiring the cache
//! lock or evaluating Starlark, so pressing Tab stays fast and never blocks on a build.

#![allow(
    clippy::ptr_arg,
    reason = "bpaf::Parser::complete expects fn(&String) for String parsers"
)]

use std::{collections::BTreeMap, env, fmt, path::Path, str::FromStr};

use kizz_core::{Project, WorkerPool, load};

/// Supported shells for `kizz completions <shell>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// GNU Bash.
    Bash,
    /// Zsh.
    Zsh,
    /// Fish.
    Fish,
    /// Elvish.
    Elvish,
}

impl Shell {
    /// Emit the dynamic completion script for `kizz` in this shell.
    #[must_use]
    pub(crate) const fn script(self) -> &'static str {
        match self {
            Self::Bash => {
                r#"_kizz_dynamic_completion()
{
    line="$1 --bpaf-complete-rev=8 ${COMP_WORDS[@]:1}"
    if [[ ${COMP_WORDS[-1]} == "" ]]; then
        line="${line} \"\""
    fi
    source <( eval ${line})
}
complete -o nosort -F _kizz_dynamic_completion kizz
"#
            },
            Self::Zsh => {
                r#"#compdef kizz
local line
line="${words[1]} --bpaf-complete-rev=7 ${words[@]:1}"
if [[ ${words[-1]} == "" ]]; then
    line="${line} \"\""
fi
source <(eval ${line})
"#
            },
            Self::Fish => {
                r#"function _kizz_dynamic_completion
    set -l current (commandline --tokenize --current-process)
    set -l tmpline --bpaf-complete-rev=9 $current[2..]
    if test (commandline --current-process) != (string trim (commandline --current-process))
        set tmpline $tmpline ""
    end
    eval $current[1] \"$tmpline\"
end

complete --no-files --command kizz --arguments '(_kizz_dynamic_completion)'
"#
            },
            Self::Elvish => {
                "set edit:completion:arg-completer[kizz] = { |@args| \u{76}ar args = $args[1..];\n\
                 \x20    \u{76}ar @lines = ( kizz --bpaf-complete-rev=1 $@args );\n\
                 \x20    use str;\n\
                 \x20    for line $lines {\n\
                 \x20        \u{76}ar @arg = (str:split \"\\t\" $line)\n\
                 \x20        try {\n\
                 \x20            edit:complex-candidate $arg[0] &display=( printf \"%-19s %s\" $arg[0] $arg[1] )\n\
                 \x20        } catch {\n\
                 \x20            edit:complex-candidate $line\n\
                 \x20        }\n\
                 \x20    }\n\
                 }\n"
            },
        }
    }
}

impl fmt::Display for Shell {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Elvish => "elvish",
        })
    }
}

impl FromStr for Shell {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "elvish" => Ok(Self::Elvish),
            other => {
                Err(format!(
                    "unsupported shell `{other}`: expected `bash`, `zsh`, `fish`, or `elvish`"
                ))
            },
        }
    }
}

/// Discover the project under `cwd` quietly for completion; returns `None` on any error.
fn load_for_completion() -> Option<Project> {
    let cwd = env::current_dir().ok()?;
    let pool = WorkerPool::new().ok()?;
    load(&cwd, &pool).ok()
}

/// Complete build tag names for `kizz build` and `kizz list`.
pub(crate) fn tags(input: &String) -> Vec<(String, Option<String>)> {
    let Some(project) = load_for_completion() else {
        return Vec::new();
    };
    let mut descriptions: BTreeMap<String, Option<String>> = BTreeMap::new();
    for task in &project.tasks {
        for tag in &task.targets {
            descriptions.entry(tag.clone()).or_insert(None);
        }
    }
    for doc in &project.tag_docs {
        descriptions.insert(doc.tag.clone(), doc.summary());
    }
    let prefix = input.to_ascii_lowercase();
    descriptions
        .into_iter()
        .filter(|(tag, _)| tag.starts_with(&prefix))
        .collect()
}

/// Complete runnable task names for `kizz run`.
pub(crate) fn runnable_tasks(input: &String) -> Vec<(String, Option<String>)> {
    let Some(project) = load_for_completion() else {
        return Vec::new();
    };
    let prefix = input.to_ascii_lowercase();
    let mut seen: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for task in &project.tasks {
        if !task.options.runnable {
            continue;
        }
        let lower = task.name.to_ascii_lowercase();
        if !lower.starts_with(&prefix) {
            continue;
        }
        seen.entry(lower)
            .or_insert_with(|| (task.name.clone(), task.summary()));
    }
    seen.into_values().collect()
}

/// Complete task selectors (`<name>` for root `kizz.md`, `<subdir>/<name>` for
/// subdirectories) for `kizz why`.
pub(crate) fn why_targets(input: &String) -> Vec<(String, Option<String>)> {
    let Some(project) = load_for_completion() else {
        return Vec::new();
    };
    let prefix = input.to_ascii_lowercase();
    let mut results = Vec::new();
    for task in &project.tasks {
        let selector = task.selector();
        if selector.to_ascii_lowercase().starts_with(&prefix) {
            results.push((selector, task.summary()));
        }
    }
    results
}

/// Complete `--color` values.
pub(crate) fn color_modes(input: &String) -> Vec<(String, Option<String>)> {
    [
        ("auto", "Style output when writing to a terminal"),
        ("always", "Always emit ANSI color codes"),
        ("never", "Never emit ANSI color codes"),
    ]
    .into_iter()
    .filter(|(mode, _)| mode.starts_with(input.as_str()))
    .map(|(mode, desc)| (mode.to_owned(), Some(desc.to_owned())))
    .collect()
}

/// Complete shell names for `kizz completions`.
pub(crate) fn shells(input: &String) -> Vec<(String, Option<String>)> {
    [
        ("bash", "GNU Bash completion script"),
        ("zsh", "Zsh completion script"),
        ("fish", "Fish completion script"),
        ("elvish", "Elvish completion script"),
    ]
    .into_iter()
    .filter(|(shell, _)| shell.starts_with(input.as_str()))
    .map(|(shell, desc)| (shell.to_owned(), Some(desc.to_owned())))
    .collect()
}

/// Complete existing directory or file paths for `kizz cache reset`.
pub(crate) fn paths(input: &String) -> Vec<(String, Option<String>)> {
    let (dir, leaf) = match input.rsplit_once('/') {
        Some((d, l)) => (Path::new(if d.is_empty() { "/" } else { d }), l),
        None => (Path::new("."), input.as_str()),
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(leaf) {
            continue;
        }
        let full = if dir == Path::new(".") {
            name
        } else {
            format!("{}/{name}", dir.display())
        };
        matches.push((full, None));
    }
    matches.sort();
    matches
}
