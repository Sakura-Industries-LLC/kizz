// Copyright (c) 2026 Sakura Industries LLC.
//
// SPDX-License-Identifier: AGPL-3.0-only

//! Console Markdown renderer for `kizz run <name> --help` and `kizz build <tag> --help`.
//!
//! Parses `CommonMark` (plus tables) with `pulldown_cmark` and emits terminal-styled
//! lines wrapped to the screen width, or plain text when color is disabled.

use std::fmt::Write as _;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::ui::Screen;

/// Render `markdown` for `screen`, wrapping prose paragraphs to `screen.width` and
/// applying ANSI styles when `screen.color` is enabled.
#[must_use]
pub(crate) fn render(
    markdown: &str,
    screen: Screen,
) -> String {
    let mut state = Renderer::new(screen);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    for event in Parser::new_ext(markdown, options) {
        state.handle(event);
    }
    state.finish()
}

/// Active inline styling flags.
#[derive(Debug, Default, Clone, Copy)]
struct InlineStyle {
    /// Bold (`**...**`).
    strong: bool,
    /// Italic (`*...*`).
    emphasis: bool,
}

/// Incremental Markdown-to-console renderer.
struct Renderer {
    /// Target terminal width and color policy.
    screen: Screen,
    /// Accumulated output.
    out: String,
    /// Current paragraph / list item buffer (plain + styled tokens).
    buf: Vec<Span>,
    /// Active inline style.
    style: InlineStyle,
    /// Active heading level, if inside a heading.
    heading: Option<HeadingLevel>,
    /// Nested list state: `None` for bullet list, `Some(next_number)` for ordered list.
    lists: Vec<Option<u64>>,
    /// Whether we are inside a fenced or indented code block.
    in_code_block: bool,
    /// Accumulated code block text.
    code_buf: String,
    /// Whether we are inside a block quote.
    blockquote_depth: usize,
    /// Table rows currently being collected.
    table_rows: Vec<Vec<String>>,
    /// Current table row cells.
    table_row: Vec<String>,
    /// Current table cell text.
    table_cell: String,
    /// Whether we are inside a table cell.
    in_table_cell: bool,
}

/// One styled inline span in the current block buffer.
#[derive(Debug, Clone)]
struct Span {
    /// Visible text (without ANSI escapes).
    text: String,
    /// Optional SGR code.
    sgr: Option<&'static str>,
}

impl Renderer {
    /// Start a new renderer for `screen`.
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            out: String::new(),
            buf: Vec::new(),
            style: InlineStyle::default(),
            heading: None,
            lists: Vec::new(),
            in_code_block: false,
            code_buf: String::new(),
            blockquote_depth: 0,
            table_rows: Vec::new(),
            table_row: Vec::new(),
            table_cell: String::new(),
            in_table_cell: false,
        }
    }

    /// Consume one `pulldown_cmark` event.
    fn handle(
        &mut self,
        event: Event<'_>,
    ) {
        match event {
            Event::Start(tag) => self.start_tag(&tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => self.push_code(&code),
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.push_text("\n"),
            Event::Rule => {
                self.flush_paragraph("");
                self.blank_line();
                let rule_width = self.screen.width.clamp(12, 60);
                let rule = repeat_char('─', rule_width);
                self.out.push_str(&self.paint(&rule, "2"));
                self.out.push('\n');
            },
            _ => {},
        }
    }

    /// Handle a `Start` tag.
    fn start_tag(
        &mut self,
        tag: &Tag<'_>,
    ) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_paragraph("");
                self.heading = Some(*level);
            },
            Tag::BlockQuote(_) => {
                self.blockquote_depth = self.blockquote_depth.saturating_add(1);
            },
            Tag::CodeBlock(_) => {
                self.flush_paragraph("");
                self.in_code_block = true;
                self.code_buf.clear();
            },
            Tag::List(first) => {
                self.flush_paragraph("");
                self.lists.push(*first);
            },
            Tag::Item => {
                self.flush_paragraph("");
            },
            Tag::Strong => self.style.strong = true,
            Tag::Emphasis => self.style.emphasis = true,
            Tag::Table(_) => {
                self.flush_paragraph("");
                self.table_rows.clear();
            },
            Tag::TableHead | Tag::TableRow => {
                self.table_row.clear();
            },
            Tag::TableCell => {
                self.in_table_cell = true;
                self.table_cell.clear();
            },
            _ => {},
        }
    }

    /// Handle an `End` tag.
    fn end_tag(
        &mut self,
        tag: TagEnd,
    ) {
        match tag {
            TagEnd::Heading(_) => {
                let text = self.take_plain_buf();
                self.heading = None;
                if !text.is_empty() {
                    self.blank_line();
                    self.out.push_str(&self.paint(&text, "1;36"));
                    self.out.push('\n');
                }
            },
            TagEnd::Paragraph => {
                if self.lists.is_empty() {
                    self.flush_paragraph("");
                } else {
                    let prefix = self.next_list_prefix();
                    self.flush_list_item(&prefix);
                }
            },
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph("");
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
            },
            TagEnd::CodeBlock => {
                self.in_code_block = false;
                let code = std::mem::take(&mut self.code_buf);
                self.blank_line();
                for line in code.lines() {
                    self.out.push_str("  ");
                    self.out.push_str(&self.paint(line, "36"));
                    self.out.push('\n');
                }
            },
            TagEnd::List(_) => {
                self.lists.pop();
            },
            TagEnd::Item => {
                if !self.buf.is_empty() {
                    let prefix = self.next_list_prefix();
                    self.flush_list_item(&prefix);
                }
            },
            TagEnd::Strong => self.style.strong = false,
            TagEnd::Emphasis => self.style.emphasis = false,
            TagEnd::TableCell => {
                self.in_table_cell = false;
                let cell = std::mem::take(&mut self.table_cell);
                self.table_row.push(cell.trim().to_owned());
            },
            TagEnd::TableHead | TagEnd::TableRow => {
                let row = std::mem::take(&mut self.table_row);
                if !row.is_empty() {
                    self.table_rows.push(row);
                }
            },
            TagEnd::Table => {
                self.flush_table();
            },
            _ => {},
        }
    }

    /// Push plain or styled text.
    fn push_text(
        &mut self,
        text: &str,
    ) {
        if self.in_code_block {
            self.code_buf.push_str(text);
            return;
        }
        if self.in_table_cell {
            self.table_cell.push_str(text);
            return;
        }
        let sgr = match (self.style.strong, self.style.emphasis) {
            (true, true) => Some("1;3"),
            (true, false) => Some("1"),
            (false, true) => Some("3"),
            (false, false) => None,
        };
        self.buf.push(Span {
            text: text.to_owned(),
            sgr,
        });
    }

    /// Push inline code.
    fn push_code(
        &mut self,
        code: &str,
    ) {
        if self.in_table_cell {
            self.table_cell.push_str(code);
            return;
        }
        self.buf.push(Span {
            text: code.to_owned(),
            sgr: Some("36"),
        });
    }

    /// Compute the bullet or numbered prefix for the current list item.
    fn next_list_prefix(&mut self) -> String {
        let indent = repeat_char(' ', self.lists.len().saturating_sub(1).saturating_mul(2));
        match self.lists.last_mut() {
            Some(Some(number)) => {
                let current = *number;
                *number = number.saturating_add(1);
                format!("{indent}{current}. ")
            },
            _ => format!("{indent}• "),
        }
    }

    /// Drain the current span buffer as plain text.
    fn take_plain_buf(&mut self) -> String {
        let mut plain = String::new();
        for span in std::mem::take(&mut self.buf) {
            plain.push_str(&span.text);
        }
        plain.trim().to_owned()
    }

    /// Insert a separating blank line when output already has content.
    fn blank_line(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    /// Flush buffered spans as a wrapped paragraph with optional leading prefix.
    fn flush_paragraph(
        &mut self,
        first_prefix: &str,
    ) {
        if self.buf.is_empty() {
            return;
        }
        self.blank_line();
        let quote_prefix = if self.blockquote_depth > 0 {
            format!("{} ", self.paint("│", "2"))
        } else {
            String::new()
        };
        let quote_cols: usize = if self.blockquote_depth > 0 { 2 } else { 0 };
        let full_first = format!("{quote_prefix}{first_prefix}");
        let cont_prefix = format!(
            "{quote_prefix}{}",
            repeat_char(' ', first_prefix.chars().count())
        );
        let first_cols = quote_cols.saturating_add(first_prefix.chars().count());
        self.write_wrapped(&full_first, &cont_prefix, first_cols);
    }

    /// Flush a list item without inserting blank lines between sibling items.
    fn flush_list_item(
        &mut self,
        prefix: &str,
    ) {
        if self.buf.is_empty() {
            return;
        }
        let cont_prefix = repeat_char(' ', prefix.chars().count());
        let cols = prefix.chars().count();
        self.write_wrapped(prefix, &cont_prefix, cols);
    }

    /// Wrap buffered spans to `self.screen.width` and append to `self.out`.
    fn write_wrapped(
        &mut self,
        first_prefix: &str,
        cont_prefix: &str,
        prefix_cols: usize,
    ) {
        let max_width = self.screen.width.max(40);
        let spans = std::mem::take(&mut self.buf);
        let mut col = prefix_cols;
        let mut line_started = false;
        self.out.push_str(first_prefix);

        for span in spans {
            for (idx, word) in span.text.split(' ').enumerate() {
                if idx > 0 && line_started {
                    if col.saturating_add(1) > max_width {
                        self.out.push('\n');
                        self.out.push_str(cont_prefix);
                        col = prefix_cols;
                        line_started = false;
                    } else {
                        self.out.push(' ');
                        col = col.saturating_add(1);
                    }
                }
                if word.is_empty() {
                    continue;
                }
                let word_cols = word.chars().count();
                if line_started && col.saturating_add(word_cols) > max_width {
                    self.out.push('\n');
                    self.out.push_str(cont_prefix);
                    col = prefix_cols;
                }
                match span.sgr {
                    Some(code) => self.out.push_str(&self.paint(word, code)),
                    None => self.out.push_str(word),
                }
                col = col.saturating_add(word_cols);
                line_started = true;
            }
        }
        self.out.push('\n');
    }

    /// Render collected table rows with aligned columns.
    fn flush_table(&mut self) {
        let rows = std::mem::take(&mut self.table_rows);
        if rows.is_empty() {
            return;
        }
        self.blank_line();
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0_usize; cols];
        for row in &rows {
            for (idx, cell) in row.iter().enumerate() {
                if let Some(slot) = widths.get_mut(idx) {
                    *slot = (*slot).max(cell.chars().count());
                }
            }
        }
        for (row_idx, row) in rows.iter().enumerate() {
            for (col_idx, cell) in row.iter().enumerate() {
                if col_idx > 0 {
                    self.out.push_str("  ");
                }
                let width = widths.get(col_idx).copied().unwrap_or(0);
                let pad = width.saturating_sub(cell.chars().count());
                if row_idx == 0 {
                    self.out.push_str(&self.paint(cell, "1"));
                } else {
                    self.out.push_str(cell);
                }
                let _ = write!(self.out, "{:pad$}", "");
            }
            self.out.push('\n');
            if row_idx == 0 {
                for (col_idx, &width) in widths.iter().enumerate() {
                    if col_idx > 0 {
                        self.out.push_str("  ");
                    }
                    let sep = repeat_char('─', width);
                    self.out.push_str(&self.paint(&sep, "2"));
                }
                self.out.push('\n');
            }
        }
    }

    /// Style `text` with `code` when color is enabled.
    fn paint(
        &self,
        text: &str,
        code: &str,
    ) -> String {
        if self.screen.color && !text.is_empty() {
            format!("\u{1b}[{code}m{text}\u{1b}[0m")
        } else {
            text.to_owned()
        }
    }

    /// Flush any remaining buffered text and return the rendered output.
    fn finish(mut self) -> String {
        self.flush_paragraph("");
        self.out.trim_end_matches('\n').to_owned()
    }
}

/// Repeat `ch` `count` times without using `str::repeat`.
fn repeat_char(
    ch: char,
    count: usize,
) -> String {
    std::iter::repeat_n(ch, count).collect()
}
