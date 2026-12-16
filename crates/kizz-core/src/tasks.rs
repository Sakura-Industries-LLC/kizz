// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Task blocks and tag documentation in `kizz.md` files.
//!
//! A task is a fenced code block, with a backtick or tilde fence, whose info string
//! starts with `starlark <name>` followed by optional attributes:
//!
//! ```text
//! starlark <name> [tags=[a,b]] [runnable] [interactive] [cache=never] [doc="Heading Text"]
//! ```
//!
//! A bare `starlark` block with no name is plain Markdown documentation, not a task.
//! Task names and tag names use only ASCII letters, digits, `_` and `-`, and match
//! case-insensitively. `runnable` defaults to false; `interactive` implies `runnable`
//! and forbids `tags=`. A named task with neither `tags=` nor `runnable` gets a warning.
//!
//! Each task binds to a Markdown heading above its block for its documentation:
//! 1. Explicit `doc="Heading Text"` (case-insensitive match; error if not found above).
//! 2. Heading matching `<name>` with `-` and `_` replaced by spaces (case-insensitive).
//! 3. Nearest heading above the block.
//!
//! Any heading of the form `Tag: <name>` defines documentation for build tag `<name>`.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use kizz_store::TaskId;
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Parser, Tag, TagEnd};

use crate::{
    project::ConfigError,
    targets::{canonical_name, is_valid_target, names_equal},
    warning::Warning,
};

/// The first word of the info string of every task block.
pub const TASK_LANGUAGE: &str = "starlark";

/// The keys of the task options, in the order output shows them.
pub const TASK_OPTION_KEYS: &[&str] = &[RUNNABLE_FLAG, INTERACTIVE_FLAG, CACHE_KEY, DOC_KEY];

/// The flag that marks a task runnable with `kizz run`.
const RUNNABLE_FLAG: &str = "runnable";

/// The flag that marks a task interactive (and implies `runnable`).
const INTERACTIVE_FLAG: &str = "interactive";

/// The key of the task option that lists build tags.
const TAGS_KEY: &str = "tags";

/// The key of the task option that chooses how a task's commands are cached.
const CACHE_KEY: &str = "cache";

/// The one value that the `cache` option accepts.
const CACHE_NEVER: &str = "never";

/// The key of the task option that overrides the documentation heading.
const DOC_KEY: &str = "doc";

/// The rule every task name follows, as error messages state it.
pub const TASK_NAME_RULE: &str = "task names use only letters, digits, `_` and `-`";

/// The options of a task block (everything after `starlark <name>` other than `tags=`).
///
/// Task options are not part of the task program, so they change no step key
/// (except `interactive`, which makes every command untraced).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskOptions {
    /// Whether `runnable` (or `interactive`) marks the task runnable via `kizz run`.
    pub runnable: bool,
    /// Whether `cache=never` marks the task, so every command of the task runs as if
    /// it were marked `always`.
    pub cache_never: bool,
    /// Whether `interactive` marks the task interactive, so that its commands marked
    /// `interactive=True` may get the terminal under `kizz run`.
    pub interactive: bool,
    /// Explicit `doc="Heading Text"` override, if written.
    pub doc: Option<String>,
}

impl TaskOptions {
    /// The options in their info-string form, such as `runnable`, `interactive`,
    /// `cache=never`, `doc="Heading"`.
    #[must_use]
    pub fn words(&self) -> Vec<String> {
        let mut words = Vec::new();
        if self.interactive {
            words.push(INTERACTIVE_FLAG.to_owned());
        } else if self.runnable {
            words.push(RUNNABLE_FLAG.to_owned());
        }
        if self.cache_never {
            words.push(format!("{CACHE_KEY}={CACHE_NEVER}"));
        }
        if let Some(doc) = &self.doc {
            words.push(format!("{DOC_KEY}=\"{}\"", escape_quoted(doc)));
        }
        words
    }
}

/// Escape `\` and `"` inside a quoted info-string value.
fn escape_quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// What is wrong with a task header or option, a configuration error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionProblem {
    /// The first token after `starlark` is not a valid task name.
    InvalidName,
    /// The option or flag is not recognized.
    UnknownOption,
    /// An earlier token of the same info string already gave this option/flag.
    RepeatedOption {
        /// The repeated key or flag.
        key: String,
    },
    /// The option has nothing after its `=`.
    EmptyValue,
    /// The `tags=` value is not a `[tag1,tag2]` list or has an invalid tag.
    InvalidTags {
        /// Detail about what was wrong.
        detail: String,
    },
    /// The `cache` option's value is not `never`.
    InvalidCache,
    /// The `doc` option's value is not a non-empty quoted string.
    InvalidDoc {
        /// Detail about what was wrong.
        detail: String,
    },
    /// The heading named by `doc="..."` does not exist above the block.
    DocHeadingNotFound,
    /// The `interactive` flag is on a block with `tags=`.
    InteractiveWithTags,
    /// An earlier task block of the same `kizz.md` already has this name.
    DuplicateName {
        /// The line of that block's opening fence, counting from 1.
        first_line: usize,
    },
}

impl OptionProblem {
    /// The message of this problem with the token `option`, as written.
    #[must_use]
    pub fn message(
        &self,
        option: &str,
    ) -> String {
        match self {
            Self::InvalidName => {
                format!(
                    "invalid task name `{option}`: the first token after `starlark` must be the \
                     task name; {TASK_NAME_RULE}"
                )
            },
            Self::UnknownOption => {
                format!(
                    "unknown task attribute `{option}`: expected `tags=[...]`, `runnable`, \
                     `interactive`, `cache=never`, or `doc=\"Heading\"`"
                )
            },
            Self::RepeatedOption { key } => {
                format!(
                    "task attribute `{option}` gives `{key}` again, which a block may give only \
                     once"
                )
            },
            Self::EmptyValue => format!("task option `{option}` has an empty value"),
            Self::InvalidTags { detail } => {
                format!("invalid `tags` option `{option}`: {detail}")
            },
            Self::InvalidCache => {
                format!("invalid value in task option `{option}`: `cache` accepts only `never`")
            },
            Self::InvalidDoc { detail } => {
                format!("invalid `doc` option `{option}`: {detail}")
            },
            Self::DocHeadingNotFound => {
                format!(
                    "task option `{option}` names a heading that does not appear above this block"
                )
            },
            Self::InteractiveWithTags => {
                format!(
                    "task attribute `{option}` cannot be combined with `tags=`: an interactive \
                     task cannot run in a build"
                )
            },
            Self::DuplicateName { first_line } => {
                format!(
                    "task name `{option}` is already used at line {first_line} of this file \
                     (task names are unique per kizz.md, ignoring case)"
                )
            },
        }
    }
}

/// A task: one named `starlark` block with build tags, `runnable`, or `interactive`
/// in a `kizz.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// The task's identity: the absolute path of its `kizz.md` and its position among
    /// the task blocks of that file.
    pub id: TaskId,
    /// The path of the task's `kizz.md`, relative to the directory discovery started
    /// in.
    pub relative_file: PathBuf,
    /// The line of the block's opening fence, counting from 1.
    pub line: usize,
    /// The task's name, as written on the opening fence.
    pub name: String,
    /// The matched Markdown heading above the block, if there is one.
    pub heading: Option<String>,
    /// The Markdown documentation body under the matched heading, with task code
    /// blocks removed, if non-empty.
    pub doc: Option<String>,
    /// The block's distinct canonical (lowercase) build tags, in the order written;
    /// empty for a task that only `kizz run` selects.
    pub targets: Vec<String>,
    /// The block's task options.
    pub options: TaskOptions,
    /// The block's Starlark source.
    pub source: String,
}

impl Task {
    /// The task as output shows it: `path/kizz.md:LINE (Heading)` or `path/kizz.md:LINE
    /// (name)`.
    #[must_use]
    pub fn location(&self) -> String {
        let label = self.heading.as_deref().unwrap_or(&self.name);
        crate::warning::location(&self.relative_file, self.line, Some(label))
    }

    /// The short selector for `kizz why` and tab completion: `<name>` when the task is
    /// in the root `kizz.md`, or `<subdir>/<name>` when in a subdirectory.
    #[must_use]
    pub fn selector(&self) -> String {
        match self.relative_file.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                format!("{}/{}", dir.display(), self.name)
            },
            _ => self.name.clone(),
        }
    }

    /// A one-line plain-text summary extracted from the task's Markdown documentation,
    /// if available.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        self.doc.as_deref().and_then(doc_summary)
    }
}

/// Documentation for a build tag, defined by a `## Tag: <name>` heading in a `kizz.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDoc {
    /// The canonical (lowercase) tag name.
    pub tag: String,
    /// The path of the `kizz.md`, relative to discovery root.
    pub relative_file: PathBuf,
    /// The line of the heading, counting from 1.
    pub line: usize,
    /// The plain heading text, e.g. `Tag: ci`.
    pub heading: String,
    /// The Markdown documentation body under the heading, with task blocks stripped.
    pub doc: String,
}

impl TagDoc {
    /// A one-line plain-text summary extracted from the tag's documentation.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        doc_summary(&self.doc)
    }
}

/// Extract a concise one-line plain-text summary (the first non-empty paragraph or
/// sentence) from a Markdown documentation snippet.
#[must_use]
pub fn doc_summary(markdown: &str) -> Option<String> {
    let mut text = String::new();
    let mut in_paragraph = false;
    let mut in_code_block = false;
    for event in Parser::new(markdown) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Paragraph) if !in_code_block => {
                in_paragraph = true;
            },
            Event::End(TagEnd::Paragraph) if in_paragraph => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(first_sentence(trimmed));
                }
                text.clear();
                in_paragraph = false;
            },
            Event::Text(chunk) | Event::Code(chunk) if in_paragraph && !in_code_block => {
                text.push_str(&chunk);
            },
            Event::SoftBreak | Event::HardBreak if in_paragraph && !in_code_block => {
                text.push(' ');
            },
            _ => {},
        }
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| first_sentence(trimmed))
}

/// Return the first sentence (or the full string if single-sentence), collapsing
/// runs of whitespace.
fn first_sentence(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match normalized.split_once(". ") {
        Some((head, _)) => format!("{head}."),
        None => normalized,
    }
}

/// What parsing one `kizz.md` found.
#[derive(Debug, Default)]
pub struct ParsedFile {
    /// The tasks, in file order.
    pub tasks: Vec<Task>,
    /// The tag documentation sections (`## Tag: <name>`), in file order.
    pub tag_docs: Vec<TagDoc>,
    /// The warnings, in file order.
    pub warnings: Vec<Warning>,
    /// The configuration errors, in file order.
    pub errors: Vec<ConfigError>,
}

/// A Markdown heading found while parsing a `kizz.md`.
#[derive(Debug, Clone)]
struct HeadingInfo {
    /// Heading depth (1..=6).
    level: u8,
    /// Plain text of the heading, trimmed.
    text: String,
    /// Line number of the heading, counting from 1.
    line: usize,
    /// Byte offset where the heading starts.
    byte_start: usize,
    /// Byte offset immediately after the heading ends.
    byte_end: usize,
}

/// A fenced `starlark` block with a non-empty info string after `starlark`.
struct RawBlock {
    /// Line of the opening fence, counting from 1.
    line: usize,
    /// Byte range of the entire fenced block in the source file.
    byte_start: usize,
    /// Byte end of the entire fenced block in the source file.
    byte_end: usize,
    /// Everything in the info string after the leading `starlark` keyword, trimmed.
    rest: String,
    /// The block's Starlark source.
    source: String,
    /// Number of headings seen before this block in the file.
    headings_before: usize,
}

/// Where a block is, as its configuration errors and warnings name it.
struct BlockPlace<'a> {
    /// The path of the `kizz.md`, relative to the directory discovery started in.
    relative_file: &'a Path,
    /// The line of the block's opening fence, counting from 1.
    line: usize,
    /// The nearest heading above the block, if there is one.
    heading: Option<&'a str>,
}

impl BlockPlace<'_> {
    /// The configuration error of the task option `option` at this place.
    fn option_error(
        &self,
        option: &str,
        problem: OptionProblem,
    ) -> ConfigError {
        ConfigError::TaskOption {
            file: self.relative_file.to_path_buf(),
            line: self.line,
            heading: self.heading.map(str::to_owned),
            option: option.to_owned(),
            problem,
        }
    }
}

/// Convert `pulldown_cmark::HeadingLevel` to 1..=6.
const fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Collect all headings and named `starlark` fenced blocks from `source`.
fn scan_markdown(source: &str) -> (Vec<HeadingInfo>, Vec<RawBlock>) {
    let line_starts = line_starts(source);
    let mut headings: Vec<HeadingInfo> = Vec::new();
    let mut raw_blocks: Vec<RawBlock> = Vec::new();

    let mut open_heading: Option<(u8, usize, usize, String)> = None;
    let mut open_block: Option<(usize, usize, String, String, usize)> = None;

    for (event, range) in Parser::new(source).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                open_heading = Some((
                    heading_level_num(level),
                    line_of(&line_starts, range.start),
                    range.start,
                    String::new(),
                ));
            },
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, line, byte_start, text)) = open_heading.take() {
                    let text = text.trim().to_owned();
                    if !text.is_empty() {
                        headings.push(HeadingInfo {
                            level,
                            text,
                            line,
                            byte_start,
                            byte_end: range.end,
                        });
                    }
                }
            },
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                if let Some(rest) = strip_starlark_prefix(&info)
                    && !rest.is_empty()
                {
                    open_block = Some((
                        line_of(&line_starts, range.start),
                        range.start,
                        rest.to_owned(),
                        String::new(),
                        headings.len(),
                    ));
                }
            },
            Event::Text(text) | Event::Code(text) => {
                if let Some(block) = open_block.as_mut() {
                    block.3.push_str(&text);
                } else if let Some(heading) = open_heading.as_mut() {
                    heading.3.push_str(&text);
                }
            },
            Event::SoftBreak | Event::HardBreak => {
                if let Some(heading) = open_heading.as_mut() {
                    heading.3.push(' ');
                }
            },
            Event::End(TagEnd::CodeBlock) => {
                if let Some((line, byte_start, rest, block_source, headings_before)) =
                    open_block.take()
                {
                    raw_blocks.push(RawBlock {
                        line,
                        byte_start,
                        byte_end: range.end,
                        rest,
                        source: block_source,
                        headings_before,
                    });
                }
            },
            _ => {},
        }
    }
    (headings, raw_blocks)
}

/// Parse the task blocks and tag documentation of one `kizz.md`.
///
/// `file` is the absolute path of the `kizz.md`, which identifies its tasks, and
/// `relative_file` is its path relative to the directory discovery started in, which
/// messages show.
#[must_use]
pub fn parse_tasks(
    file: &Path,
    relative_file: &Path,
    source: &str,
) -> ParsedFile {
    let mut parsed = ParsedFile::default();
    let (headings, raw_blocks) = scan_markdown(source);

    let task_block_ranges: Vec<(usize, usize)> = raw_blocks
        .iter()
        .map(|block| (block.byte_start, block.byte_end))
        .collect();

    // Extract `## Tag: <name>` documentation sections.
    for (index, heading) in headings.iter().enumerate() {
        if let Some(tag) = parse_tag_heading(&heading.text) {
            let doc = extract_section_markdown(source, &headings, index, &task_block_ranges);
            parsed.tag_docs.push(TagDoc {
                tag,
                relative_file: relative_file.to_path_buf(),
                line: heading.line,
                heading: heading.text.clone(),
                doc,
            });
        }
    }

    // Parse each named `starlark` block.
    let mut names: Vec<(String, usize)> = Vec::new();
    for block in raw_blocks {
        let preceding = headings.get(..block.headings_before).unwrap_or(&headings);
        let nearest_heading = preceding.last().map(|h| h.text.as_str());
        let place = BlockPlace {
            relative_file,
            line: block.line,
            heading: nearest_heading,
        };
        finish_block(
            &mut parsed,
            &mut names,
            file,
            &place,
            source,
            &headings,
            block.headings_before,
            &task_block_ranges,
            block,
        );
    }

    parsed
}

/// If `info` begins with the exact word `starlark`, return the trimmed remainder.
fn strip_starlark_prefix(info: &str) -> Option<&str> {
    let trimmed = info.trim_start();
    let rest = trimmed.strip_prefix(TASK_LANGUAGE)?;
    if rest.is_empty() {
        return Some("");
    }
    if rest.chars().next().is_some_and(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// If `heading` is `Tag: <name>` (case-insensitive on `Tag:`), return the canonical
/// tag name.
fn parse_tag_heading(heading: &str) -> Option<String> {
    let (prefix, rest) = heading.split_once(':')?;
    if !prefix.trim().eq_ignore_ascii_case("tag") {
        return None;
    }
    let tag = rest.trim();
    is_valid_target(tag).then(|| canonical_name(tag))
}

/// Extract the Markdown prose under `headings[index]` up to the next heading of the
/// same or higher level, removing any fenced `starlark` task blocks within that range.
fn extract_section_markdown(
    source: &str,
    headings: &[HeadingInfo],
    index: usize,
    task_block_ranges: &[(usize, usize)],
) -> String {
    let Some(current) = headings.get(index) else {
        return String::new();
    };
    let start = current.byte_end;
    let level = current.level;
    let end = headings
        .get(index.saturating_add(1)..)
        .unwrap_or(&[])
        .iter()
        .find(|h| h.level <= level)
        .map_or(source.len(), |h| h.byte_start);
    if start >= end {
        return String::new();
    }
    let mut out = String::new();
    let mut cursor = start;
    for &(block_start, block_end) in task_block_ranges {
        if block_end <= start {
            continue;
        }
        if block_start >= end {
            break;
        }
        let slice_end = block_start.min(end);
        if cursor < slice_end
            && let Some(chunk) = source.get(cursor..slice_end)
        {
            out.push_str(chunk);
        }
        cursor = cursor.max(block_end.min(end));
    }
    if cursor < end
        && let Some(chunk) = source.get(cursor..end)
    {
        out.push_str(chunk);
    }
    collapse_blank_lines(out.trim())
}

/// Collapse runs of 3+ newlines into 2 newlines so removing code blocks leaves tidy
/// Markdown.
fn collapse_blank_lines(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut consecutive_newlines = 0_usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            consecutive_newlines = consecutive_newlines.saturating_add(1);
            if consecutive_newlines <= 1 && !result.is_empty() {
                result.push('\n');
            }
        } else {
            if !result.is_empty() {
                result.push('\n');
            }
            consecutive_newlines = 0;
            result.push_str(line);
        }
    }
    result
}

/// Split the info-string remainder (after `starlark`) into tokens, keeping `[...]`
/// and `"..."` values intact even when they contain whitespace.
fn tokenize_info(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut end = start;
        let mut in_quotes = false;
        let mut in_brackets = false;
        let mut escaped = false;
        while let Some(&(idx, c)) = chars.peek() {
            if in_quotes {
                chars.next();
                end = idx.saturating_add(c.len_utf8());
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_quotes = false;
                }
            } else if in_brackets {
                chars.next();
                end = idx.saturating_add(c.len_utf8());
                if c == ']' {
                    in_brackets = false;
                }
            } else if c.is_whitespace() {
                break;
            } else {
                chars.next();
                end = idx.saturating_add(c.len_utf8());
                if c == '"' {
                    in_quotes = true;
                } else if c == '[' {
                    in_brackets = true;
                }
            }
        }
        if let Some(slice) = input.get(start..end) {
            tokens.push(slice.to_owned());
        }
    }
    tokens
}

/// Parse a `tags=[a,b]` value into distinct canonical tag names.
fn parse_tags_value(value: &str) -> Result<Vec<String>, OptionProblem> {
    if value.is_empty() {
        return Err(OptionProblem::EmptyValue);
    }
    let Some(inner) = value.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(OptionProblem::InvalidTags {
            detail: "expected a bracketed list such as `tags=[fix,ci]`".to_owned(),
        });
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut tags = Vec::new();
    for part in inner.split(',') {
        let tag = part.trim();
        if tag.is_empty() {
            return Err(OptionProblem::InvalidTags {
                detail: "empty tag in list".to_owned(),
            });
        }
        if !is_valid_target(tag) {
            return Err(OptionProblem::InvalidTags {
                detail: format!(
                    "invalid tag name `{tag}`: {}",
                    crate::targets::TARGET_NAME_RULE
                ),
            });
        }
        let canonical = canonical_name(tag);
        if !tags.contains(&canonical) {
            tags.push(canonical);
        }
    }
    Ok(tags)
}

/// Parse a `doc="Heading Text"` value.
fn parse_doc_value(value: &str) -> Result<String, OptionProblem> {
    if value.is_empty() {
        return Err(OptionProblem::EmptyValue);
    }
    let Some(inner) = value.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Err(OptionProblem::InvalidDoc {
            detail: "expected a quoted heading such as `doc=\"Heading Text\"`".to_owned(),
        });
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                },
                None => {
                    return Err(OptionProblem::InvalidDoc {
                        detail: "unclosed quote".to_owned(),
                    });
                },
            }
        } else {
            out.push(c);
        }
    }
    let trimmed = out.trim().to_owned();
    if trimmed.is_empty() {
        return Err(OptionProblem::InvalidDoc {
            detail: "heading text cannot be empty".to_owned(),
        });
    }
    Ok(trimmed)
}

/// Resolve the heading index above `headings_before` for a task named `name`.
fn resolve_heading(
    headings: &[HeadingInfo],
    headings_before: usize,
    name: &str,
    explicit_doc: Option<&str>,
) -> Result<Option<usize>, OptionProblem> {
    let preceding = headings.get(..headings_before).unwrap_or(headings);
    if let Some(doc_heading) = explicit_doc {
        let found = preceding
            .iter()
            .rposition(|h| h.text.eq_ignore_ascii_case(doc_heading));
        return match found {
            Some(index) => Ok(Some(index)),
            None => Err(OptionProblem::DocHeadingNotFound),
        };
    }
    let normalized_name = name.replace(['-', '_'], " ");
    if let Some(index) = preceding
        .iter()
        .rposition(|h| h.text.eq_ignore_ascii_case(&normalized_name))
    {
        return Ok(Some(index));
    }
    Ok(preceding.len().checked_sub(1))
}

/// Parsed attributes of one task fence (everything after `<name>`).
#[derive(Default)]
struct ParsedAttributes {
    /// Distinct canonical build tags.
    targets: Vec<String>,
    /// Task options.
    options: TaskOptions,
    /// The `interactive` token, if present.
    interactive_token: Option<String>,
    /// The `doc="..."` token, if present.
    doc_token: Option<String>,
    /// Whether all attributes parsed cleanly.
    valid: bool,
}

/// Parse the attribute tokens after `<name>` on a task fence.
fn parse_attributes(
    tokens: &[String],
    place: &BlockPlace<'_>,
    errors: &mut Vec<ConfigError>,
) -> ParsedAttributes {
    let mut parsed = ParsedAttributes {
        valid: true,
        ..ParsedAttributes::default()
    };
    let mut seen: Vec<&'static str> = Vec::new();
    let mut record_dup = |key: &'static str, token: &str, errors: &mut Vec<ConfigError>| -> bool {
        if seen.contains(&key) {
            errors.push(place.option_error(token, OptionProblem::RepeatedOption {
                key: key.to_owned(),
            }));
            true
        } else {
            seen.push(key);
            false
        }
    };

    for token in tokens {
        if token == RUNNABLE_FLAG {
            if record_dup(RUNNABLE_FLAG, token, errors) {
                parsed.valid = false;
            } else {
                parsed.options.runnable = true;
            }
            continue;
        }
        if token == INTERACTIVE_FLAG {
            if record_dup(INTERACTIVE_FLAG, token, errors) {
                parsed.valid = false;
            } else {
                parsed.options.interactive = true;
                parsed.options.runnable = true;
                parsed.interactive_token = Some(token.clone());
            }
            continue;
        }
        if let Some((key, value)) = token.split_once('=') {
            match key {
                TAGS_KEY => {
                    if record_dup(TAGS_KEY, token, errors) {
                        parsed.valid = false;
                    } else {
                        match parse_tags_value(value) {
                            Ok(tags) => parsed.targets = tags,
                            Err(problem) => {
                                parsed.valid = false;
                                errors.push(place.option_error(token, problem));
                            },
                        }
                    }
                },
                CACHE_KEY => {
                    if record_dup(CACHE_KEY, token, errors) {
                        parsed.valid = false;
                    } else if value.is_empty() {
                        parsed.valid = false;
                        errors.push(place.option_error(token, OptionProblem::EmptyValue));
                    } else if value == CACHE_NEVER {
                        parsed.options.cache_never = true;
                    } else {
                        parsed.valid = false;
                        errors.push(place.option_error(token, OptionProblem::InvalidCache));
                    }
                },
                DOC_KEY => {
                    if record_dup(DOC_KEY, token, errors) {
                        parsed.valid = false;
                    } else {
                        match parse_doc_value(value) {
                            Ok(doc_heading) => {
                                parsed.options.doc = Some(doc_heading);
                                parsed.doc_token = Some(token.clone());
                            },
                            Err(problem) => {
                                parsed.valid = false;
                                errors.push(place.option_error(token, problem));
                            },
                        }
                    }
                },
                _ => {
                    parsed.valid = false;
                    errors.push(place.option_error(token, OptionProblem::UnknownOption));
                },
            }
            continue;
        }
        parsed.valid = false;
        errors.push(place.option_error(token, OptionProblem::UnknownOption));
    }
    parsed
}

/// Turn a finished named `starlark` block into a task, a warning, or configuration
/// errors.
#[allow(clippy::too_many_arguments, reason = "internal parser helper")]
fn finish_block(
    parsed: &mut ParsedFile,
    names: &mut Vec<(String, usize)>,
    file: &Path,
    place: &BlockPlace<'_>,
    source: &str,
    headings: &[HeadingInfo],
    headings_before: usize,
    task_block_ranges: &[(usize, usize)],
    block: RawBlock,
) {
    let tokens = tokenize_info(&block.rest);
    let Some((first, rest)) = tokens.split_first() else {
        return;
    };

    let name = first.clone();
    let mut valid = is_valid_target(&name);
    if !valid {
        parsed
            .errors
            .push(place.option_error(&name, OptionProblem::InvalidName));
    }

    let attrs = parse_attributes(rest, place, &mut parsed.errors);
    valid &= attrs.valid;

    if let Some(token) = &attrs.interactive_token
        && !attrs.targets.is_empty()
    {
        valid = false;
        parsed
            .errors
            .push(place.option_error(token, OptionProblem::InteractiveWithTags));
    }

    let heading_index = match resolve_heading(
        headings,
        headings_before,
        &name,
        attrs.options.doc.as_deref(),
    ) {
        Ok(index) => index,
        Err(problem) => {
            valid = false;
            let token = attrs.doc_token.as_deref().unwrap_or(DOC_KEY);
            parsed.errors.push(place.option_error(token, problem));
            None
        },
    };

    if is_valid_target(&name) {
        if let Some((_, first_line)) = names.iter().find(|(known, _)| names_equal(known, &name)) {
            valid = false;
            parsed
                .errors
                .push(place.option_error(&name, OptionProblem::DuplicateName {
                    first_line: *first_line,
                }));
        } else {
            names.push((name.clone(), place.line));
        }
    }

    if !valid {
        return;
    }

    if attrs.targets.is_empty() && !attrs.options.runnable {
        parsed.warnings.push(Warning::UntaggedBlock {
            file: place.relative_file.to_path_buf(),
            line: place.line,
            heading: heading_index
                .and_then(|i| headings.get(i))
                .map(|h| h.text.clone()),
        });
        return;
    }

    let Ok(index) = u32::try_from(parsed.tasks.len()) else {
        parsed.errors.push(ConfigError::TooManyTasks {
            file: place.relative_file.to_path_buf(),
        });
        return;
    };

    let (heading, doc) = match heading_index.and_then(|idx| headings.get(idx).map(|h| (idx, h))) {
        Some((idx, info)) => {
            let text = extract_section_markdown(source, headings, idx, task_block_ranges);
            (Some(info.text.clone()), (!text.is_empty()).then_some(text))
        },
        None => (None, None),
    };

    parsed.tasks.push(Task {
        id: TaskId {
            file: file.to_path_buf(),
            index,
        },
        relative_file: place.relative_file.to_path_buf(),
        line: place.line,
        name,
        heading,
        doc,
        targets: attrs.targets,
        options: attrs.options,
        source: block.source,
    });
}

impl fmt::Display for TaskOptions {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        f.write_str(&self.words().join(" "))
    }
}

/// The byte offsets at which the lines of `source` start.
fn line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            source
                .bytes()
                .enumerate()
                .filter(|&(_, byte)| byte == b'\n')
                .map(|(offset, _)| offset.saturating_add(1)),
        )
        .collect()
}

/// The line, counting from 1, that holds the byte at `offset`.
fn line_of(
    line_starts: &[usize],
    offset: usize,
) -> usize {
    line_starts.partition_point(|&start| start <= offset)
}

/// Unit tests for task-block parsing and documentation extraction.
#[cfg(test)]
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    reason = "test code: the tests assert and lock"
)]
mod tests {
    use std::path::Path;

    use super::{OptionProblem, ParsedFile, TaskOptions, doc_summary, parse_tasks};
    use crate::{project::ConfigError, warning::Warning};

    /// Parse `source` as `/work/sub/kizz.md`.
    fn parse(source: &str) -> ParsedFile {
        parse_tasks(
            Path::new("/work/sub/kizz.md"),
            Path::new("sub/kizz.md"),
            source,
        )
    }

    /// The (line, name, heading, tags) of each task.
    fn summary(parsed: &ParsedFile) -> Vec<(usize, &str, Option<&str>, Vec<&str>)> {
        parsed
            .tasks
            .iter()
            .map(|task| {
                (
                    task.line,
                    task.name.as_str(),
                    task.heading.as_deref(),
                    task.targets.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }

    /// Backtick and tilde fences parse with `<name>`, `tags=[...]`, `runnable`,
    /// `interactive`, `cache=never`, and `doc="..."`.
    #[test]
    fn parses_new_fence_grammar_and_extracts_docs() {
        let parsed = parse(
            "# Project\n\n## Build library\n\nCompiles the library crate.\n\n\
             ```starlark build-library tags=[CI, check]\nrun(\"make\")\n```\n\n\
             ~~~starlark lint tags=[lint] runnable\nrun(\"lint\")\n~~~\n\n\
             ## Interactive Shell\n\nOpens a shell.\n\n\
             ```starlark shell interactive doc=\"Interactive Shell\"\nrun(\"sh\", interactive=True)\n```\n",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(summary(&parsed), [
            (7, "build-library", Some("Build library"), vec![
                "ci", "check"
            ]),
            (11, "lint", Some("Build library"), vec!["lint"]),
            (19, "shell", Some("Interactive Shell"), vec![]),
        ]);
        assert!(!parsed.tasks[0].options.runnable);
        assert!(parsed.tasks[1].options.runnable);
        assert!(parsed.tasks[2].options.runnable && parsed.tasks[2].options.interactive);
        assert_eq!(
            parsed.tasks[0].doc.as_deref(),
            Some("Compiles the library crate.")
        );
        assert_eq!(parsed.tasks[2].doc.as_deref(), Some("Opens a shell."));
        assert_eq!(
            parsed.tasks[0].summary().as_deref(),
            Some("Compiles the library crate.")
        );
    }

    /// Bare `starlark` blocks without a name are plain documentation with no warning.
    #[test]
    fn bare_starlark_block_is_plain_documentation() {
        let parsed =
            parse("# Notes\n\n```starlark\nx = 1\n```\n\n```starlark real tags=[ci]\ny = 2\n```\n");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(summary(&parsed), [(7, "real", Some("Notes"), vec!["ci"])]);
    }

    /// A named block with neither tags nor runnable warns and is not added as a task.
    #[test]
    fn unreachable_named_block_warns() {
        let parsed = parse("# Notes\n\n```starlark orphan cache=never\nx = 1\n```\n");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.tasks, Vec::new());
        assert_eq!(parsed.warnings, [Warning::UntaggedBlock {
            file: "sub/kizz.md".into(),
            line: 3,
            heading: Some("Notes".to_owned()),
        }]);
    }

    /// Duplicate names are rejected case-insensitively.
    #[test]
    fn duplicate_names_are_case_insensitive_errors() {
        let parsed = parse(
            "# One\n\n```starlark Apples tags=[ci]\n```\n\n```starlark apples runnable\n```\n",
        );
        assert_eq!(parsed.tasks.len(), 1);
        assert_eq!(parsed.errors.len(), 1);
        assert!(matches!(&parsed.errors[0], ConfigError::TaskOption {
            problem: OptionProblem::DuplicateName { first_line: 3 },
            ..
        }));
    }

    /// `interactive` implies `runnable`, allows `runnable interactive`, and rejects
    /// `tags=`.
    #[test]
    fn interactive_implies_runnable_and_forbids_tags() {
        let parsed = parse(
            "# Talk\n\n```starlark a interactive runnable\n```\n\n\
             ```starlark b tags=[ci] interactive\n```\n",
        );
        assert_eq!(parsed.tasks.len(), 1);
        assert!(parsed.tasks[0].options.runnable && parsed.tasks[0].options.interactive);
        assert_eq!(parsed.errors.len(), 1);
        assert!(matches!(&parsed.errors[0], ConfigError::TaskOption {
            problem: OptionProblem::InteractiveWithTags,
            ..
        }));
    }

    /// Heading resolution prefers `doc="..."`, then name-matched heading, then nearest
    /// above.
    #[test]
    fn heading_resolution_order() {
        let parsed = parse(
            "# Top\n\n## Install tools\n\nInstalls tools.\n\n## Unrelated\n\nOther prose.\n\n\
             ```starlark install-tools runnable\n```\n\n\
             ```starlark custom runnable doc=\"Top\"\n```\n\n\
             ```starlark fallback runnable\n```\n\n\
             ```starlark broken runnable doc=\"Missing\"\n```\n",
        );
        assert_eq!(parsed.tasks.len(), 3);
        assert_eq!(parsed.tasks[0].heading.as_deref(), Some("Install tools"));
        assert_eq!(parsed.tasks[1].heading.as_deref(), Some("Top"));
        assert_eq!(parsed.tasks[2].heading.as_deref(), Some("Unrelated"));
        assert_eq!(parsed.errors.len(), 1);
        assert!(matches!(&parsed.errors[0], ConfigError::TaskOption {
            problem: OptionProblem::DocHeadingNotFound,
            ..
        }));
    }

    /// `## Tag: <name>` headings are extracted as tag documentation.
    #[test]
    fn tag_headings_are_extracted() {
        let parsed = parse(
            "# Build\n\n## Tag: CI\n\nRuns all checks and tests.\n\n## Format\n\n\
             ```starlark fmt tags=[ci]\n```\n",
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.tag_docs.len(), 1);
        assert_eq!(parsed.tag_docs[0].tag, "ci");
        assert_eq!(parsed.tag_docs[0].doc, "Runs all checks and tests.");
        assert_eq!(
            parsed.tag_docs[0].summary().as_deref(),
            Some("Runs all checks and tests.")
        );
    }

    /// `doc_summary` extracts the first plain-text sentence from Markdown.
    #[test]
    fn doc_summary_strips_markdown_and_takes_first_sentence() {
        assert_eq!(
            doc_summary("Runs `cargo clippy` on [all crates](docs.md). Fails on warnings."),
            Some("Runs cargo clippy on all crates.".to_owned())
        );
    }

    /// `TaskOptions::words` formats flags cleanly.
    #[test]
    fn options_words_format() {
        let opts = TaskOptions {
            runnable: true,
            cache_never: true,
            interactive: false,
            doc: Some("My Heading".to_owned()),
        };
        assert_eq!(opts.to_string(), "runnable cache=never doc=\"My Heading\"");
    }
}
