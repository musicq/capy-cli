//! 消息区的“行模型”：把所有消息排版成一行行屏幕行，同时记住每段文字来自原文的哪里。
//!
//! 以前直接交给 Paragraph 折行，画完就只剩屏幕上的字符，分不清哪些是正文、哪些是
//! 角色标记和缩进。现在自己折行，每一段都带上出处，选中和复制就能只认正文。
//! 纯文本和 markdown 都通过 MessageBuilder 输出成这里的 VisualLine。

use std::ops::Range;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::markdown;
use super::{Message, Role};
use crate::ui::theme::{ACCENT, MUTED, TOOL, USER_TEXT};

/// 角色标记和续行缩进都占 2 格
const PREFIX_WIDTH: usize = 2;

/// 原文里的一个位置：第几条消息，消息文字里的第几个字节（总是落在字符边界上）。
/// 字段顺序决定了 derive 出来的比较规则：先比消息，再比字节，正好就是阅读顺序
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TextPos {
    pub msg: usize,
    pub offset: usize,
}

/// 屏幕行上样式相同的一段文字
pub struct Piece {
    pub text: String,
    pub style: Style,
    /// 这段文字在原文里从第几个字节开始。None = 装饰（角色标记、缩进），不能被选中
    pub source: Option<usize>,
}

/// 折行之后的一个屏幕行
pub struct VisualLine {
    /// 属于第几条消息
    pub msg: usize,
    pub pieces: Vec<Piece>,
    /// 点这一行会展开/收起这条消息（工具调用的标题行）
    pub toggle: bool,
    /// 这一行是展开的工具内容，内容自己能滚动：最多能滚到第几行。None = 不能滚
    pub scroll_max: Option<usize>,
}

impl VisualLine {
    /// 转成 ratatui 的 Line，借用 pieces 里的字符串，不复制。
    /// selected = 这条消息里被选中的字节范围，落在其中的正文反色显示，装饰不受影响
    pub fn to_line(&self, selected: Option<Range<usize>>) -> Line<'_> {
        let mut spans = Vec::new();
        for piece in &self.pieces {
            let (Some(src), Some(sel)) = (piece.source, &selected) else {
                spans.push(Span::styled(piece.text.as_str(), piece.style));
                continue;
            };
            // 选区和这段文字的交集，换算成这段文字内部的下标。
            // 选区的端点都落在字符边界上，所以可以直接按字节切
            let end = src + piece.text.len();
            let lo = sel.start.clamp(src, end) - src;
            let hi = sel.end.clamp(src, end) - src;
            // 反色：每段文字自己的前景色、背景色对调。红字选中后变成红底，
            // 以后 markdown 里不同颜色的字，选中后也各自是对应的反色
            let highlight = piece.style.add_modifier(Modifier::REVERSED);
            // 切成 选区前 / 选区内 / 选区后 三段，空的段跳过
            for (range, style) in [
                (0..lo, piece.style),
                (lo..hi, highlight),
                (hi..piece.text.len(), piece.style),
            ] {
                if !range.is_empty() {
                    spans.push(Span::styled(&piece.text[range], style));
                }
            }
        }
        Line::from(spans)
    }

    /// 这一行第一段正文的起点。没有正文（消息之间的空行）时是 None
    pub fn text_start(&self) -> Option<TextPos> {
        let src = self.pieces.iter().find_map(|p| p.source)?;
        Some(TextPos {
            msg: self.msg,
            offset: src,
        })
    }

    /// 这一行最后一段正文的终点
    pub fn text_end(&self) -> Option<TextPos> {
        let piece = self.pieces.iter().rev().find(|p| p.source.is_some())?;
        Some(TextPos {
            msg: self.msg,
            offset: piece.source? + piece.text.len(),
        })
    }
}

/// 排好版的整个消息区
#[derive(Default)]
pub struct Document {
    /// 每条消息可以被选中、复制的文字：真正显示出来的那些字（markdown 的 ** 之类的标记、
    /// 列表符号、表格边框都不在里面）。TextPos.offset 指的就是这里面的字节
    pub texts: Vec<String>,
    pub lines: Vec<VisualLine>,
}

impl Document {
    /// 按宽度把所有消息排版成屏幕行。用户消息原样显示，助手消息按 markdown 渲染
    pub fn build(messages: &[Message], width: u16) -> Self {
        let mut doc = Document::default();
        // 正文可用的宽度 = 总宽度 - 前面的角色标记/缩进
        let text_width = usize::from(width).saturating_sub(PREFIX_WIDTH);
        for (msg_index, msg) in messages.iter().enumerate() {
            let mut builder = MessageBuilder::new(msg_index, &msg.role, text_width);
            match msg.role {
                Role::User => render_plain(&mut builder, &msg.text),
                Role::Assistant => markdown::render(&mut builder, &msg.text),
                Role::Tool => render_tool(&mut builder, msg),
                Role::Thinking => render_thinking(&mut builder, &msg.text),
            }
            let (text, lines) = builder.finish();
            doc.texts.push(text);
            doc.lines.extend(lines);
            // 消息之间空一行。这一行不属于任何消息的文字
            doc.lines.push(VisualLine {
                msg: msg_index,
                pieces: Vec::new(),
                toggle: false,
                scroll_max: None,
            });
        }
        doc
    }
}

/// 用户消息：纯文本，按 '\n' 分行，每行自动折行。文字用暗一点的颜色，和回复的正文区分开
fn render_plain(builder: &mut MessageBuilder, text: &str) {
    let style = Style::new().fg(USER_TEXT);
    for line in text.split('\n') {
        builder.paragraph(&[(line.to_string(), style)], &[], &[]);
    }
}

/// 展开的内容最多占几行，再多就在这个高度里滚动
const DETAIL_HEIGHT: usize = 10;

/// 工具调用。text 第一行是调用了什么，后面是状态（执行中、读了 N 行……），合成一行显示。
/// 有详细内容的话标记换成 ▸ / ▾，点标题展开，内容缩进显示在下面
fn render_tool(builder: &mut MessageBuilder, msg: &Message) {
    let muted = Style::new().fg(MUTED);
    let (title, status) = msg.text.split_once('\n').unwrap_or((&msg.text, ""));
    let mut runs = vec![(title.to_string(), Style::new())];
    if !status.is_empty() {
        runs.push((format!("  {}", status.replace('\n', " ")), muted));
    }
    if msg.detail.is_some() {
        let arrow = if msg.expanded { "▾ " } else { "▸ " };
        builder.marker = (arrow, Style::new().fg(TOOL));
    }
    builder.paragraph(&runs, &[], &[]);
    // 标题可能折成好几行，都能点
    if msg.detail.is_some() {
        for line in &mut builder.lines {
            line.toggle = true;
        }
    }

    if let Some(detail) = msg.detail.as_ref().filter(|_| msg.expanded) {
        render_detail(builder, detail, msg.detail_scroll);
    }
}

/// 展开的内容：先全部折好行，再只取从 scroll 开始的 DETAIL_HEIGHT 行显示。
/// 超出高度时右边画一条小滚动条，滚轮在内容上滚的是它自己
fn render_detail(builder: &mut MessageBuilder, detail: &str, scroll: usize) {
    let muted = Style::new().fg(MUTED);
    // 左边缩进 2 格；右边留 2 格（空一格 + 滚动条），有没有滚动条都留，免得折行跟着变
    let width = builder.width.saturating_sub(4);
    // 每个屏幕行：文字，以及它是不是原文里新的一行（折下来的续行复制时不加换行）
    let mut rows: Vec<(String, bool)> = Vec::new();
    for line in detail.trim_end().lines() {
        // 制表符在终端里宽度不定（read_file 的行号后面就是一个），换成空格
        let line = line.replace('\t', "  ");
        for (i, range) in wrap(&line, width).into_iter().enumerate() {
            rows.push((line[range].to_string(), i == 0));
        }
    }

    let max_scroll = rows.len().saturating_sub(DETAIL_HEIGHT);
    let scroll = scroll.min(max_scroll);
    let visible = &rows[scroll..rows.len().min(scroll + DETAIL_HEIGHT)];
    // 滚动条的滑块：长度按可见比例，位置按滚动比例
    let thumb = (max_scroll > 0).then(|| {
        let len = (DETAIL_HEIGHT * DETAIL_HEIGHT / rows.len()).max(1);
        let start = scroll * (DETAIL_HEIGHT - len) / max_scroll;
        start..start + len
    });

    for (i, (row, new_line)) in visible.iter().enumerate() {
        // 第一行前面有个拐角，表示它属于上面那次调用。拐角、缩进、滚动条都是装饰，不会被复制
        let lead = if i == 0 { "└ " } else { "  " };
        let mut parts = vec![
            Part::Decor(lead.to_string(), muted),
            Part::Text(row.clone(), muted),
        ];
        if let Some(thumb) = &thumb {
            let pad = width.saturating_sub(row.width()) + 1;
            let (bar, style) = if thumb.contains(&i) {
                ("┃", Style::new().fg(TOOL))
            } else {
                ("│", muted)
            };
            parts.push(Part::Decor(" ".repeat(pad), muted));
            parts.push(Part::Decor(bar.to_string(), style));
        }
        // 第一行一定算新的一行：前面是标题
        builder.push_line(parts, *new_line || i == 0);
        if max_scroll > 0
            && let Some(line) = builder.lines.last_mut()
        {
            line.scroll_max = Some(max_scroll);
        }
    }
}

/// 思考过程：暗色斜体，按原样分行
fn render_thinking(builder: &mut MessageBuilder, text: &str) {
    let style = Style::new().fg(MUTED).add_modifier(Modifier::ITALIC);
    for line in text.split('\n') {
        builder.paragraph(&[(line.to_string(), style)], &[], &[]);
    }
}

/// 交给 MessageBuilder 的一行里的一个片段
#[derive(Clone)]
pub enum Part {
    /// 正文：显示出来，写进这条消息的可复制文字，能被选中
    Text(String, Style),
    /// 装饰：列表符号、引用竖线、表格边框、补齐背景色的空格……只显示，不能选中
    Decor(String, Style),
    /// 只进可复制文字、不显示：比如表格单元格之间的制表符，复制出来贴到表格软件里正好分列
    CopyOnly(&'static str),
}

/// 一串带样式的文字，比如 “普通 **粗体** 普通” 是三段
pub type Runs = Vec<(String, Style)>;

/// 一组片段一共占几格
pub fn parts_width(parts: &[Part]) -> usize {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text, _) | Part::Decor(text, _) => text.width(),
            Part::CopyOnly(_) => 0,
        })
        .sum()
}

/// 排版一条消息：渲染器一行行往里加，它负责加角色标记，
/// 并同时拼出这条消息的可复制文字（Document.texts 里的那一份）
pub struct MessageBuilder {
    msg: usize,
    /// 第一行前面的标记
    marker: (&'static str, Style),
    /// 其余行前面放什么
    continuation: (&'static str, Style),
    /// 正文可用的宽度（已经扣掉了角色标记那 2 格）
    pub width: usize,
    text: String,
    /// 欠着还没写进 text 的换行。等下一段正文来了再补上，
    /// 这样开头和结尾的边框、空行不会让复制出来的文字多出空行
    pending_newlines: usize,
    lines: Vec<VisualLine>,
}

impl MessageBuilder {
    fn new(msg: usize, role: &Role, width: usize) -> Self {
        let (marker, continuation) = match role {
            // 用户消息：每一行左边都有一条青色竖条，整条消息连成一块，和回复区分开
            Role::User => {
                let bar = ("▎ ", Style::new().cyan());
                (bar, bar)
            }
            // 回复：第一行一个绿点，其余行缩进对齐
            Role::Assistant => (("● ", Style::new().fg(ACCENT)), ("  ", Style::new())),
            // 工具调用：第一行一个菱形，结果缩进在下面
            Role::Tool => (("◆ ", Style::new().fg(TOOL)), ("  ", Style::new())),
            Role::Thinking => (("✻ ", Style::new().fg(MUTED)), ("  ", Style::new())),
        };
        MessageBuilder {
            msg,
            marker,
            continuation,
            width,
            text: String::new(),
            pending_newlines: 0,
            lines: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 加一个屏幕行。
    /// new_line = true：这是新的一行，可复制文字里先补一个换行；
    /// false：上一行折下来的续行，或者没有正文的装饰行（边框、分隔线），文字接着往后写
    pub fn push_line(&mut self, parts: Vec<Part>, new_line: bool) {
        if new_line && !self.lines.is_empty() {
            self.pending_newlines += 1;
        }
        let (marker, marker_style) = if self.lines.is_empty() {
            self.marker
        } else {
            self.continuation
        };
        let mut pieces = vec![Piece {
            text: marker.to_string(),
            style: marker_style,
            source: None,
        }];
        for part in parts {
            match part {
                Part::Text(text, style) => {
                    self.write_pending_newlines();
                    pieces.push(Piece {
                        source: Some(self.text.len()),
                        style,
                        text: text.clone(),
                    });
                    self.text.push_str(&text);
                }
                Part::Decor(text, style) => pieces.push(Piece {
                    text,
                    style,
                    source: None,
                }),
                Part::CopyOnly(text) => {
                    self.write_pending_newlines();
                    self.text.push_str(text);
                }
            }
        }
        self.lines.push(VisualLine {
            msg: self.msg,
            pieces,
            toggle: false,
            scroll_max: None,
        });
    }

    /// 正文前面补上欠着的换行。文字还是空的时候（消息开头）不补
    fn write_pending_newlines(&mut self) {
        if !self.text.is_empty() {
            for _ in 0..self.pending_newlines {
                self.text.push('\n');
            }
        }
        self.pending_newlines = 0;
    }

    /// 加一段会自动折行的富文本。第一行前面放 first（比如列表符号 "• "），
    /// 折下来的行放 rest（比如和符号一样宽的空格），这样续行和第一行的文字对齐
    pub fn paragraph(&mut self, runs: &[(String, Style)], first: &[Part], rest: &[Part]) {
        let joined: String = runs.iter().map(|(text, _)| text.as_str()).collect();
        let prefix_width = parts_width(first).max(parts_width(rest));
        let rows = wrap(&joined, self.width.saturating_sub(prefix_width));
        for (i, row) in rows.into_iter().enumerate() {
            let mut parts = if i == 0 {
                first.to_vec()
            } else {
                rest.to_vec()
            };
            let texts = slice_runs(runs, row);
            if texts.is_empty() {
                // 空行也放一段空的正文，这样点在空行上能定位到这里
                parts.push(Part::Text(String::new(), Style::new()));
            }
            parts.extend(
                texts
                    .into_iter()
                    .map(|(text, style)| Part::Text(text, style)),
            );
            self.push_line(parts, i == 0);
        }
    }

    fn finish(mut self) -> (String, Vec<VisualLine>) {
        // 什么都没渲染出来（比如空消息）：至少留一行，让角色标记显示出来
        if self.lines.is_empty() {
            self.push_line(Vec::new(), true);
        }
        (self.text, self.lines)
    }
}

/// 从一串带样式的文字里切出字节范围 range（range 是拼起来以后的下标），保留各段的样式
pub fn slice_runs(runs: &[(String, Style)], range: Range<usize>) -> Runs {
    let mut out = Vec::new();
    let mut start = 0;
    for (text, style) in runs {
        let end = start + text.len();
        // 这一段和 range 的交集
        let lo = range.start.clamp(start, end);
        let hi = range.end.clamp(start, end);
        if lo < hi {
            out.push((text[lo - start..hi - start].to_string(), *style));
        }
        start = end;
    }
    out
}

/// 把一段不含换行符的文字按宽度折行，返回每一行在这段文字里的字节范围。
///
/// 规则和大多数终端程序一样：尽量在空白后面断开；一个词比整行还长时才从中间硬断。
/// 中日韩这类宽字符之间没有空格，所以每个宽字符前后都允许断开。
/// 行尾放不下的空格不换行，挂在行尾（反正看不见），这样下一行不会以空格开头
pub fn wrap(text: &str, width: usize) -> Vec<Range<usize>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    // 当前行从第几个字节开始、已经占了几格
    let mut start = 0;
    let mut line_width = 0;
    // 最近一个可以断开的位置：(字节位置, 当前行到这里为止的宽度)
    let mut break_at: Option<(usize, usize)> = None;

    // grapheme（字素）才是用户眼里的“一个字”，比如 é 可能由两个 char 组成
    for (i, g) in text.grapheme_indices(true) {
        let w = g.width();
        let is_space = g.chars().all(char::is_whitespace);
        if w >= 2 {
            break_at = Some((i, line_width));
        }

        if !is_space && line_width + w > width {
            // 放不下了：先退回到最近的断点
            if let Some((pos, pos_width)) = break_at.take()
                && pos > start
            {
                rows.push(start..pos);
                start = pos;
                line_width -= pos_width;
            }
            // 退回之后还是放不下（一个词比整行还长）：就在这个字前面硬断
            if line_width + w > width && i > start {
                rows.push(start..i);
                start = i;
                line_width = 0;
            }
        }

        line_width += w;
        if is_space || w >= 2 {
            break_at = Some((i + g.len(), line_width));
        }
    }
    rows.push(start..text.len());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, width: usize) -> Vec<&str> {
        wrap(text, width).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn wraps_at_spaces() {
        assert_eq!(rows("hello world foo", 11), ["hello world ", "foo"]);
        assert_eq!(rows("hello world", 5), ["hello ", "world"]);
    }

    #[test]
    fn breaks_long_words() {
        assert_eq!(rows("abcdefgh", 3), ["abc", "def", "gh"]);
    }

    #[test]
    fn wide_chars() {
        assert_eq!(rows("你好世界", 5), ["你好", "世界"]);
        assert_eq!(rows("ab你好", 4), ["ab你", "好"]);
    }

    #[test]
    fn empty_line() {
        assert_eq!(rows("", 10), [""]);
    }

    #[test]
    fn tool_detail_folds() {
        let text = |doc: &Document| -> Vec<String> {
            doc.lines
                .iter()
                .map(|l| l.pieces.iter().map(|p| p.text.as_str()).collect())
                .collect()
        };
        let mut msg = Message::new(Role::Tool, "bash  ls\n输出 2 行");
        msg.detail = Some("a\nb".to_string());
        // 收起：只有一行标题（加消息后面的空行），能点
        let doc = Document::build(std::slice::from_ref(&msg), 40);
        assert_eq!(text(&doc), ["▸ bash  ls  输出 2 行", ""]);
        assert!(doc.lines[0].toggle);
        // 展开：内容缩进在下面，内容行不能点
        msg.expanded = true;
        let doc = Document::build(std::slice::from_ref(&msg), 40);
        assert_eq!(text(&doc), ["▾ bash  ls  输出 2 行", "  └ a", "    b", ""]);
        assert!(!doc.lines[1].toggle);
        // 没超过最大高度：不能滚，没有滚动条
        assert_eq!(doc.lines[1].scroll_max, None);
    }

    #[test]
    fn long_detail_scrolls() {
        let text = |doc: &Document| -> Vec<String> {
            doc.lines
                .iter()
                .map(|l| l.pieces.iter().map(|p| p.text.as_str()).collect())
                .collect()
        };
        let mut msg = Message::new(Role::Tool, "seq 20");
        msg.detail = Some(
            (1..=20)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        msg.expanded = true;
        // 正文宽 10：内容 6 格 + 空格 + 滚动条
        let doc = Document::build(std::slice::from_ref(&msg), 12);
        // 标题 + 10 行内容 + 空行
        assert_eq!(doc.lines.len(), 12);
        assert_eq!(text(&doc)[1], "  └ 1      ┃");
        assert_eq!(doc.lines[1].scroll_max, Some(10));
        // 滚到底：显示 11..20，滑块在最下面
        msg.detail_scroll = 99;
        let doc = Document::build(std::slice::from_ref(&msg), 12);
        assert_eq!(text(&doc)[1], "  └ 11     │");
        assert_eq!(text(&doc)[10], "    20     ┃");
        // 复制出来的只有看得见的那几行
        assert!(doc.texts[0].ends_with("19\n20"));
    }
}
