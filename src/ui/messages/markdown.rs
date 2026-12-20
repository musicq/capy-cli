//! 把 markdown 渲染成屏幕行。
//!
//! pulldown-cmark 是“拉取式”解析器：它不生成语法树，而是按顺序吐出一串事件，比如
//! Start(Strong) → Text("粗体") → End(Strong)。我们边读事件边维护几个栈：
//! - 行内样式栈：进入 ** 压一层粗体，出来弹掉，文字用栈顶的样式
//! - 容器栈：引用块、列表、列表项，决定每一行前面放什么（竖线、符号、缩进）
//!
//! 一段文字收集完（段落、标题结束）才交给 MessageBuilder 折行输出。
//! 显示出来的文字进可复制文字，符号、边框都是装饰，所以选中和复制只认正文

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::layout::{MessageBuilder, Part, Runs, parts_width, slice_runs, wrap};
use crate::ui::theme::{ACCENT, CODE_BG, CODE_FG, LINK, MUTED, QUOTE};

/// 渲染一条 markdown 消息
pub fn render(builder: &mut MessageBuilder, source: &str) {
    // 除了标准 CommonMark，再打开 GitHub 风格的表格、删除线、任务列表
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

/// 会影响每一行前缀的容器
enum Container {
    /// 引用块：每行前面一条竖线
    Quote,
    /// 列表。Some(n) = 有序列表，下一项的编号；None = 无序列表
    List(Option<u64>),
    /// 列表项：marker 是 "• "、"1. "、"☐ " 这样的符号，只在第一行显示，之后的行用等宽的空格
    Item { marker: String, shown: bool },
}

/// 正在收集的代码块
struct CodeBlock {
    lang: String,
    text: String,
}

/// 正在收集的表格
struct Table {
    aligns: Vec<Alignment>,
    /// 每一行、每一格的文字
    rows: Vec<Vec<Runs>>,
    /// 表头有几行（就是第一行）
    header_rows: usize,
    /// 正在收集的这一格
    cell: Runs,
}

struct Renderer<'a> {
    builder: &'a mut MessageBuilder,
    containers: Vec<Container>,
    /// 行内样式栈。栈底是默认样式，所以永远不会是空的
    styles: Vec<Style>,
    /// 正在收集的这一段文字
    runs: Runs,
    /// 刚进入引用块：里面的第一个块前面不要空行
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
                // 行内代码只换颜色，不加背景
                let style = self.style().fg(CODE_FG);
                self.push_text(&code, style);
            }
            // 段落里的单个换行在 markdown 里只是空格
            Event::SoftBreak => self.push_text(" ", self.style()),
            // 行尾两个空格或反斜杠：真的换行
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
            // HTML、脚注等先当普通文字显示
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
                // 嵌套列表前面的文字（紧凑列表里没有段落事件）先输出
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
            // 表头没有 TableRow 事件，单元格直接在 TableHead 里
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

    /// 在当前样式上叠加一层（粗体里再斜体 = 粗斜体）
    fn push_style(&mut self, style: Style) {
        self.styles.push(self.style().patch(style));
    }

    /// 文字该去哪：代码块、表格单元格，或者当前段落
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

    /// 新的块（段落、标题、代码块……）开始前空一行。
    /// 列表里面不空行，显得紧凑；刚进引用块的第一个块也不空
    fn begin_block(&mut self) {
        self.flush();
        if std::mem::take(&mut self.fresh) || self.builder.is_empty() || self.in_list() {
            return;
        }
        // 空行也要带上引用竖线，引用块才是连续的一条
        let (_, rest) = self.prefixes(false);
        self.builder.push_line(rest, true);
    }

    /// 下一个列表项的符号：有序列表用编号，无序列表按嵌套层数换符号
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

    /// 当前这一行前面要放的装饰：(第一行用的, 后面的行用的)。
    /// show_marker = true 时列表符号算是显示过了，之后同一个列表项里的行只用空格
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

    /// 把收集好的这一段文字折行输出
    fn flush(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        let (first, rest) = self.prefixes(true);
        self.builder.paragraph(&runs, &first, &rest);
    }

    /// 代码块：上面一行灰色的语言名，代码整块铺上背景色，不按单词折行（太长就硬折）。
    /// 复制时只有代码本身，背景色补的空格不算
    fn render_code(&mut self, code: CodeBlock) {
        let (first, rest) = self.prefixes(true);
        let width = self.builder.width.saturating_sub(parts_width(&rest));
        let bg = Style::new().bg(CODE_BG);

        if !code.lang.is_empty() {
            let mut parts = first.clone();
            parts.push(Part::Decor(code.lang.clone(), Style::new().fg(MUTED)));
            self.builder.push_line(parts, false);
        }

        // 左右各留 1 格背景色当内边距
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

    /// 表格：先算每列宽度（放得下就用内容宽度，放不下就从最宽的列开始一格格缩），
    /// 单元格里的文字在列宽内折行，再画上圆角边框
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
        // 边框和内边距：│ a │ b │ = 1 + 每列 3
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
            // 每一格各自折行，这一行的高度取最高的那格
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
                        // 复制出来时单元格之间用制表符分开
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
                    // 对齐：多出来的空格放左边、右边，或者两边分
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

/// 标题：一级、二级用强调色，一级再加下划线；三级以下只加粗
fn heading_style(level: HeadingLevel) -> Style {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    match level {
        HeadingLevel::H1 => bold.fg(ACCENT).add_modifier(Modifier::UNDERLINED),
        HeadingLevel::H2 => bold.fg(ACCENT),
        _ => bold,
    }
}

/// 代码按宽度硬折：不找空格，满了就断，缩进和空格原样保留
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

    /// 渲染一段 markdown，返回 (屏幕上的每一行, 可复制文字)
    fn render(source: &str, width: u16) -> (Vec<String>, String) {
        let messages = vec![Message {
            role: Role::Assistant,
            text: source.into(),
        }];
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
        let (lines, text) = render("带 **粗体** 和 `code`", 40);
        assert_eq!(lines[0], "● 带 粗体 和 code");
        assert_eq!(text, "带 粗体 和 code");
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
