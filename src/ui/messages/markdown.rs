//! Render markdown into screen lines.
//!
//! pulldown-cmark is a "pull" parser: it doesn't build a syntax tree but emits a sequence of events, e.g.
//! Start(Strong) -> Text("bold") -> End(Strong). While reading the events we maintain a few stacks:
//! - inline style stack: entering ** pushes bold, leaving pops it; text uses the style on top
//! - container stack: block quotes, lists, list items; decides what goes in front of each line (bar, bullet, indent)
//!
//! A piece of text is only handed to MessageBuilder for wrapping once it's complete (end of paragraph or heading).
//! Displayed text goes into the copyable text; bullets and borders are decoration, so selection and copy only see the content

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::layout::{MessageBuilder, Part, Runs, parts_width, slice_runs, wrap};
use crate::ui::theme::{ACCENT, CODE_BG, CODE_FG, LINK, MUTED, QUOTE};

/// Render one markdown message
pub fn render(builder: &mut MessageBuilder, source: &str) {
    // Besides standard CommonMark, enable GitHub-style tables, strikethrough and task lists
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer {
        builder,
        containers: Vec::new(),
        styles: vec![Style::new()],
        runs: Vec::new(),
        fresh: false,
        code: None,
        table: None,
    };
    for event in Parser::new_ext(source, options) {
        renderer.event(event);
    }
    renderer.flush();
}

/// Containers that affect the prefix of every line
enum Container {
    /// Block quote: a bar in front of each line
    Quote,
    /// List. Some(n) = ordered list, number of the next item; None = unordered list
    List(Option<u64>),
    /// List item: marker is a symbol like "• ", "1. ", "☐ ", shown only on the first line; later lines use spaces of the same width
    Item { marker: String, shown: bool },
}

/// The code block being collected
struct CodeBlock {
    lang: String,
    text: String,
}

/// The table being collected
struct Table {
    aligns: Vec<Alignment>,
    /// Text of every row and cell
    rows: Vec<Vec<Runs>>,
    /// How many header rows (just the first one)
    header_rows: usize,
    /// The cell being collected
    cell: Runs,
}

struct Renderer<'a> {
    builder: &'a mut MessageBuilder,
    containers: Vec<Container>,
    /// Inline style stack. The bottom is the default style, so it's never empty
    styles: Vec<Style>,
    /// The text being collected
    runs: Runs,
    /// Just entered a block quote: no empty line before its first block
    fresh: bool,
    code: Option<CodeBlock>,
    table: Option<Table>,
}

impl Renderer<'_> {
    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.push_text(&text, self.style()),
            Event::Code(code) => {
                // Inline code only changes colour, no background
                let style = self.style().fg(CODE_FG);
                self.push_text(&code, style);
            }
            // A single newline inside a paragraph is just a space in markdown
            Event::SoftBreak => self.push_text(" ", self.style()),
            // Two trailing spaces or a backslash: a real line break
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.begin_block();
                let (_, rest) = self.prefixes(false);
                let width = self.builder.width.saturating_sub(parts_width(&rest));
                let mut parts = rest;
                parts.push(Part::Decor("─".repeat(width), Style::new().fg(MUTED)));
                self.builder.push_line(parts, false);
            }
            Event::TaskListMarker(checked) => {
                if let Some(Container::Item { marker, .. }) = self.containers.last_mut() {
                    *marker = if checked { "☑ " } else { "☐ " }.to_string();
                }
            }
            // HTML, footnotes etc. are shown as plain text for now
            Event::Html(text) | Event::InlineHtml(text) => self.push_text(&text, self.style()),
            Event::FootnoteReference(name) => self.push_text(&format!("[^{name}]"), self.style()),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.begin_block(),
            Tag::Heading { level, .. } => {
                self.begin_block();
                self.styles.push(heading_style(level));
            }
            Tag::BlockQuote(_) => {
                self.begin_block();
                self.containers.push(Container::Quote);
                self.styles.push(self.style().fg(QUOTE));
                self.fresh = true;
            }
            Tag::CodeBlock(kind) => {
                self.begin_block();
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(CodeBlock {
                    lang,
                    text: String::new(),
                });
            }
            Tag::List(start) => {
                // Text before a nested list (tight lists have no paragraph events) is output first
                self.flush();
                if !self.in_list() {
                    self.begin_block();
                }
                self.containers.push(Container::List(start));
            }
            Tag::Item => {
                self.flush();
                let marker = self.next_marker();
                self.containers.push(Container::Item {
                    marker,
                    shown: false,
                });
            }
            Tag::Emphasis => self.push_style(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(Style::new().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.push_style(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { .. } => {
                self.push_style(Style::new().fg(LINK).add_modifier(Modifier::UNDERLINED));
            }
            Tag::Table(aligns) => {
                self.begin_block();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    header_rows: 0,
                    cell: Vec::new(),
                });
            }
            // The table head has no TableRow event; its cells come straight inside TableHead
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.cell.clear();
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.containers.pop();
                self.styles.pop();
                self.fresh = false;
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.render_code(code);
                }
            }
            TagEnd::List(_) | TagEnd::Item => {
                self.flush();
                self.containers.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                self.styles.pop();
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.header_rows = table.rows.len();
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table
                    && let Some(row) = table.rows.last_mut()
                {
                    row.push(std::mem::take(&mut table.cell));
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.render_table(table);
                }
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    /// Layer a style on top of the current one (italic inside bold = bold italic)
    fn push_style(&mut self, style: Style) {
        self.styles.push(self.style().patch(style));
    }

    /// Where text goes: a code block, a table cell, or the current paragraph
    fn push_text(&mut self, text: &str, style: Style) {
        if let Some(code) = &mut self.code {
            code.text.push_str(text);
        } else if let Some(table) = &mut self.table {
            table.cell.push((text.to_string(), style));
        } else {
            self.runs.push((text.to_string(), style));
        }
    }

    fn in_list(&self) -> bool {
        self.containers
            .iter()
            .any(|c| matches!(c, Container::List(_)))
    }

    /// An empty line before a new block (paragraph, heading, code block...).
    /// None inside lists, so they look compact; none before the first block of a block quote either
    fn begin_block(&mut self) {
        self.flush();
        if std::mem::take(&mut self.fresh) || self.builder.is_empty() || self.in_list() {
            return;
        }
        // Empty lines get the quote bar too, so the block quote stays one continuous bar
        let (_, rest) = self.prefixes(false);
        self.builder.push_line(rest, true);
    }

    /// The marker of the next list item: numbers for ordered lists, symbols by nesting depth for unordered ones
    fn next_marker(&mut self) -> String {
        let depth = self
            .containers
            .iter()
            .filter(|c| matches!(c, Container::List(_)))
            .count();
        match self.containers.last_mut() {
            Some(Container::List(Some(n))) => {
                let marker = format!("{n}. ");
                *n += 1;
                marker
            }
            _ => ["• ", "◦ ", "▪ "][(depth.max(1) - 1) % 3].to_string(),
        }
    }

    /// The decoration in front of the current line: (for the first line, for later lines).
    /// show_marker = true marks the list bullet as shown, so later lines of the same item only get spaces
    fn prefixes(&mut self, show_marker: bool) -> (Vec<Part>, Vec<Part>) {
        let mut first = Vec::new();
        let mut rest = Vec::new();
        for container in &mut self.containers {
            match container {
                Container::Quote => {
                    let bar = Part::Decor("│ ".to_string(), Style::new().fg(MUTED));
                    first.push(bar.clone());
                    rest.push(bar);
                }
                Container::List(_) => {}
                Container::Item { marker, shown } => {
                    let blank = Part::Decor(" ".repeat(marker.width()), Style::new());
                    if *shown {
                        first.push(blank.clone());
                    } else {
                        first.push(Part::Decor(marker.clone(), Style::new().fg(ACCENT)));
                        *shown |= show_marker;
                    }
                    rest.push(blank);
                }
            }
        }
        (first, rest)
    }

    /// Wrap and output the collected text
    fn flush(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        let (first, rest) = self.prefixes(true);
        self.builder.paragraph(&runs, &first, &rest);
    }

    /// Code block: a grey language name on the line above, the code on a solid background, no word wrapping (hard wrap when too long).
    /// Only the code itself is copied, not the padding spaces for the background
    fn render_code(&mut self, code: CodeBlock) {
        let (first, rest) = self.prefixes(true);
        let width = self.builder.width.saturating_sub(parts_width(&rest));
        let bg = Style::new().bg(CODE_BG);

        if !code.lang.is_empty() {
            let mut parts = first.clone();
            parts.push(Part::Decor(code.lang.clone(), Style::new().fg(MUTED)));
            self.builder.push_line(parts, false);
        }

        // One cell of background on each side as padding
        let inner = width.saturating_sub(2).max(1);
        let text = code.text.strip_suffix('\n').unwrap_or(&code.text);
        for (i, line) in text.split('\n').enumerate() {
            for (j, row) in hard_wrap(line, inner).into_iter().enumerate() {
                let segment = &line[row];
                let mut parts = if i == 0 && j == 0 && code.lang.is_empty() {
                    first.clone()
                } else {
                    rest.clone()
                };
                let pad = inner.saturating_sub(segment.width()) + 1;
                parts.push(Part::Decor(" ".to_string(), bg));
                parts.push(Part::Text(segment.to_string(), bg));
                parts.push(Part::Decor(" ".repeat(pad), bg));
                self.builder.push_line(parts, j == 0);
            }
        }
    }

    /// Table: first compute the column widths (content width if it fits, otherwise shrink one cell at a time starting with the widest column),
    /// wrap cell text within the column width, then draw a rounded border
    fn render_table(&mut self, table: Table) {
        let (_, rest) = self.prefixes(true);
        let cols = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let cell_width = |runs: &Runs| runs.iter().map(|(t, _)| t.width()).sum::<usize>();
        let mut widths = vec![1; cols];
        for row in &table.rows {
            for (c, cell) in row.iter().enumerate() {
                widths[c] = widths[c].max(cell_width(cell));
            }
        }
        // Borders and padding: │ a │ b │ = 1 + 3 per column
        let available = self
            .builder
            .width
            .saturating_sub(parts_width(&rest) + 1 + 3 * cols);
        while widths.iter().sum::<usize>() > available {
            let (widest, &w) = widths
                .iter()
                .enumerate()
                .max_by_key(|(_, w)| **w)
                .expect("cols > 0");
            if w <= 3 {
                break;
            }
            widths[widest] -= 1;
        }

        let border = Style::new().fg(MUTED);
        let rule = |left: &str, mid: &str, right: &str| {
            let segments: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            Part::Decor(format!("{left}{}{right}", segments.join(mid)), border)
        };
        let border_line = |builder: &mut MessageBuilder, part: Part| {
            let mut parts = rest.clone();
            parts.push(part);
            builder.push_line(parts, false);
        };

        border_line(self.builder, rule("╭", "┬", "╮"));
        for (r, row) in table.rows.iter().enumerate() {
            if r > 0 && r == table.header_rows {
                border_line(self.builder, rule("├", "┼", "┤"));
            }
            let header = r < table.header_rows;
            // Each cell wraps on its own; the row height is the tallest cell
            let wrapped: Vec<(String, Vec<std::ops::Range<usize>>)> = (0..cols)
                .map(|c| {
                    let joined: String = row
                        .get(c)
                        .map(|cell| cell.iter().map(|(t, _)| t.as_str()).collect())
                        .unwrap_or_default();
                    let rows = wrap(&joined, widths[c]);
                    (joined, rows)
                })
                .collect();
            let height = wrapped
                .iter()
                .map(|(_, rows)| rows.len())
                .max()
                .unwrap_or(1);

            for k in 0..height {
                let mut parts = rest.clone();
                parts.push(Part::Decor("│".to_string(), border));
                for c in 0..cols {
                    if c > 0 {
                        // When copied, cells are separated by tabs
                        parts.push(Part::CopyOnly("\t"));
                    }
                    let (_, rows) = &wrapped[c];
                    let empty = Vec::new();
                    let runs = row.get(c).unwrap_or(&empty);
                    let mut texts = rows
                        .get(k)
                        .map(|range| slice_runs(runs, range.clone()))
                        .unwrap_or_default();
                    if header {
                        for (_, style) in &mut texts {
                            *style = style.add_modifier(Modifier::BOLD);
                        }
                    }
                    let used: usize = texts.iter().map(|(t, _)| t.width()).sum();
                    let free = widths[c].saturating_sub(used);
                    // Alignment: extra spaces go on the left, the right, or split between both
                    let (left, right) = match table.aligns.get(c) {
                        Some(Alignment::Right) => (free, 0),
                        Some(Alignment::Center) => (free / 2, free - free / 2),
                        _ => (0, free),
                    };
                    parts.push(Part::Decor(" ".repeat(left + 1), Style::new()));
                    parts.extend(texts.into_iter().map(|(t, s)| Part::Text(t, s)));
                    parts.push(Part::Decor(" ".repeat(right + 1), Style::new()));
                    parts.push(Part::Decor("│".to_string(), border));
                }
                self.builder.push_line(parts, true);
            }
        }
        border_line(self.builder, rule("╰", "┴", "╯"));
    }
}

/// Headings: levels 1 and 2 use the accent colour, level 1 is also underlined; level 3 and below are just bold
fn heading_style(level: HeadingLevel) -> Style {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    match level {
        HeadingLevel::H1 => bold.fg(ACCENT).add_modifier(Modifier::UNDERLINED),
        HeadingLevel::H2 => bold.fg(ACCENT),
        _ => bold,
    }
}

/// Hard-wrap code by width: no looking for spaces, break when full, keep indentation and spaces as they are
fn hard_wrap(line: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut rows = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, g) in line.grapheme_indices(true) {
        let w = g.width();
        if used + w > width && i > start {
            rows.push(start..i);
            start = i;
            used = 0;
        }
        used += w;
    }
    rows.push(start..line.len());
    rows
}

#[cfg(test)]
mod tests {
    use crate::ui::messages::layout::Document;
    use crate::ui::messages::{Message, Role};

    /// Render some markdown, return (each screen line, the copyable text)
    fn render(source: &str, width: u16) -> (Vec<String>, String) {
        let messages = vec![Message::new(Role::Assistant, source)];
        let doc = Document::build(&messages, width);
        let lines = doc
            .lines
            .iter()
            .map(|line| line.pieces.iter().map(|p| p.text.as_str()).collect())
            .collect();
        (lines, doc.texts[0].clone())
    }

    #[test]
    fn inline_marks_are_not_copied() {
        let (lines, text) = render("with **bold** and `code`", 40);
        assert_eq!(lines[0], "● with bold and code");
        assert_eq!(text, "with bold and code");
    }

    #[test]
    fn list_markers_are_decoration() {
        let (lines, text) = render("- a\n- [x] b\n  1. c", 40);
        assert_eq!(lines[..3], ["● • a", "  ☑ b", "    1. c"]);
        assert_eq!(text, "a\nb\nc");
    }

    #[test]
    fn table_copies_with_tabs() {
        let (lines, text) = render("| a | b |\n|---|--:|\n| x | 12 |", 40);
        assert_eq!(
            lines[..5],
            [
                "● ╭───┬────╮",
                "  │ a │  b │",
                "  ├───┼────┤",
                "  │ x │ 12 │",
                "  ╰───┴────╯",
            ]
        );
        assert_eq!(text, "a\tb\nx\t12");
    }

    #[test]
    fn code_block_copies_only_code() {
        let (lines, text) = render("```rust\nlet x = 1;\n```", 20);
        assert_eq!(lines[0], "● rust");
        assert_eq!(lines[1], "   let x = 1;       ");
        assert_eq!(text, "let x = 1;");
    }
}
