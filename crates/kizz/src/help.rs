// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Console-rendered Markdown help for `kizz run <name> --help` and
//! `kizz build <tag...> --help`, plus bare `kizz run` task listings.

use std::{collections::BTreeMap, env, process::ExitCode};

use console::style;
use kizz_core::{Project, TagDoc, TargetExpr, Task, names_equal, select_by_name, task_level};

use crate::{
    build::{load_project, worker_pool},
    cli::USAGE_ERROR,
    markdown, ui,
};

/// Show console-rendered Markdown help for one task (`kizz run <name> --help`).
pub(crate) fn run_task_help(name: &str) -> ExitCode {
    let Some(project) = load_cwd_project() else {
        return ExitCode::from(USAGE_ERROR);
    };
    let task = match select_by_name(&project.tasks, name) {
        Ok(task) => task,
        Err(kizz_core::NameError::NotRunnable { .. }) => {
            // Still allow reading documentation for a build-only task.
            let Some(found) = project
                .tasks
                .iter()
                .filter(|t| names_equal(&t.name, name))
                .min_by_key(|t| task_level(t))
            else {
                ui::print_error(&format!("no task named `{name}` under `.`"));
                return ExitCode::from(USAGE_ERROR);
            };
            found
        },
        Err(error) => {
            ui::print_error(&error.to_string());
            return ExitCode::from(USAGE_ERROR);
        },
    };
    print_task_help(task);
    ExitCode::SUCCESS
}

/// Show console-rendered Markdown help for one or more build tags (`kizz build <tag...>
/// --help`).
pub(crate) fn build_tag_help(tags: &[String]) -> ExitCode {
    let expression = match TargetExpr::from_tags(tags) {
        Ok(expr) => expr,
        Err(error) => {
            ui::print_error(&error.to_string());
            return ExitCode::from(USAGE_ERROR);
        },
    };
    let Some(project) = load_cwd_project() else {
        return ExitCode::from(USAGE_ERROR);
    };
    let screen = ui::screen();

    for (idx, tag) in expression.targets().iter().enumerate() {
        if idx > 0 {
            ui::print_line("");
        }
        let matching_docs: Vec<&TagDoc> = project
            .tag_docs
            .iter()
            .filter(|doc| names_equal(&doc.tag, tag))
            .collect();
        let matching_tasks: Vec<&Task> = project
            .tasks
            .iter()
            .filter(|task| task.targets.iter().any(|t| names_equal(t, tag)))
            .collect();

        ui::print_line(&format!(
            "{} {}",
            style("Tag:").bold(),
            style(tag).cyan().bold()
        ));

        if matching_docs.is_empty() {
            ui::print_line(&format!(
                "{}",
                style("No `## Tag:` documentation found for this tag.").dim()
            ));
        } else {
            for doc in &matching_docs {
                if matching_docs.len() > 1 {
                    ui::print_line(&format!(
                        "\n{}",
                        style(format!("{}:{}", doc.relative_file.display(), doc.line)).dim()
                    ));
                }
                if !doc.doc.is_empty() {
                    ui::print_line("");
                    ui::print_line(&markdown::render(&doc.doc, screen));
                }
            }
        }

        ui::print_line("");
        if matching_tasks.is_empty() {
            ui::print_line(&format!(
                "{}",
                style(format!("No tasks are tagged `{tag}` under `.`.")).dim()
            ));
        } else {
            ui::print_line(&format!(
                "{}",
                style(format!("Tasks ({}):", matching_tasks.len())).bold()
            ));
            print_task_table(&matching_tasks);
        }
    }
    ExitCode::SUCCESS
}

/// Print the list of runnable tasks under `cwd` when `kizz run` is invoked with no name.
pub(crate) fn list_runnable() -> ExitCode {
    let Some(project) = load_cwd_project() else {
        return ExitCode::from(USAGE_ERROR);
    };
    let runnable: Vec<&Task> = project
        .tasks
        .iter()
        .filter(|task| task.options.runnable)
        .collect();
    if runnable.is_empty() {
        ui::print_summary("No runnable tasks under `.`.");
        return ExitCode::SUCCESS;
    }
    ui::print_line(&format!("{}", style("Runnable tasks:").bold()));
    print_task_table(&runnable);
    ui::print_line("");
    ui::print_summary(
        "Run a task with `kizz run <name>`, or view its docs with `kizz run <name> --help`.",
    );
    ExitCode::SUCCESS
}

/// Print a grouped overview of runnable tasks and build tags for `kizz list`.
pub(crate) fn print_project_overview(
    project: &Project,
    selected_tags: Option<&TargetExpr>,
) {
    if let Some(expr) = selected_tags {
        let selected = expr.select(&project.tasks);
        let tasks: Vec<&Task> = selected.iter().map(|s| s.task).collect();
        if tasks.is_empty() {
            ui::print_summary(&format!("No tasks match `{expr}`."));
            return;
        }
        print_task_table(&tasks);
        ui::print_summary(&format!(
            "{} of {} selected by `{expr}`.",
            tasks.len(),
            ui::count(project.tasks.len(), "task")
        ));
        return;
    }

    let runnable: Vec<&Task> = project
        .tasks
        .iter()
        .filter(|task| task.options.runnable)
        .collect();
    if !runnable.is_empty() {
        ui::print_line(&format!("{}", style("Runnable tasks:").bold()));
        print_task_table(&runnable);
        ui::print_line("");
    }

    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    for task in &project.tasks {
        for tag in &task.targets {
            let entry = tag_counts.entry(tag.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
    let mut tag_summaries: BTreeMap<String, String> = BTreeMap::new();
    for doc in &project.tag_docs {
        if let Some(summary) = doc.summary() {
            tag_summaries.entry(doc.tag.clone()).or_insert(summary);
        }
    }
    if !tag_counts.is_empty() {
        ui::print_line(&format!("{}", style("Build tags:").bold()));
        let width = tag_counts.keys().map(String::len).max().unwrap_or(0).max(8);
        for (tag, count) in &tag_counts {
            let count_str = ui::count(*count, "task");
            if let Some(summary) = tag_summaries.get(tag) {
                ui::print_line(&format!(
                    "  {:<width$}  {}  {}",
                    style(tag).cyan().bold(),
                    style(format!("({count_str})")).dim(),
                    summary
                ));
            } else {
                ui::print_line(&format!(
                    "  {:<width$}  {}",
                    style(tag).cyan().bold(),
                    style(format!("({count_str})")).dim()
                ));
            }
        }
        ui::print_line("");
    }

    ui::print_summary(&format!(
        "{} in {}. Use `kizz run <name> --help` or `kizz build <tag> --help` for details.",
        ui::count(project.tasks.len(), "task"),
        ui::count(project.files.len(), "kizz.md file")
    ));
}

/// Print metadata and rendered Markdown documentation for one task.
fn print_task_help(task: &Task) {
    let screen = ui::screen();
    let title = task.heading.as_deref().unwrap_or(&task.name);
    ui::print_line(&format!(
        "{}  {}",
        style(&task.name).green().bold(),
        style(format!("{}:{}", task.relative_file.display(), task.line)).dim()
    ));
    if title != task.name {
        ui::print_line(&format!("{}", style(title).bold()));
    }

    let mut meta = Vec::new();
    if !task.targets.is_empty() {
        meta.push(format!("tags=[{}]", task.targets.join(", ")));
    }
    meta.extend(task.options.words());
    if !meta.is_empty() {
        ui::print_line(&format!("{}", style(meta.join("  ")).cyan()));
    }

    if let Some(doc) = &task.doc {
        ui::print_line("");
        ui::print_line(&markdown::render(doc, screen));
    } else {
        ui::print_line("");
        ui::print_line(&format!(
            "{}",
            style("No Markdown documentation found above this task.").dim()
        ));
    }
}

/// Print an aligned two-column table of tasks and their one-line doc summaries.
fn print_task_table(tasks: &[&Task]) {
    let width = tasks
        .iter()
        .map(|t| t.selector().len())
        .max()
        .unwrap_or(0)
        .max(8);
    for task in tasks {
        let label = task.selector();
        let summary = task
            .summary()
            .or_else(|| task.heading.clone())
            .unwrap_or_default();
        let badge = if task.options.interactive {
            format!(" {}", style("[interactive]").magenta())
        } else {
            String::new()
        };
        if summary.is_empty() {
            ui::print_line(&format!("  {}{badge}", style(label).green().bold()));
        } else {
            ui::print_line(&format!(
                "  {:<width$}  {summary}{badge}",
                style(label).green().bold()
            ));
        }
    }
}

/// Load the project under the current working directory.
fn load_cwd_project() -> Option<Project> {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            ui::print_error(&format!("cannot read the current directory: {error}"));
            return None;
        },
    };
    let pool = worker_pool()?;
    load_project(&cwd, &pool)
}
