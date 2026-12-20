//! 消息区的“行模型”：把所有消息排版成一行行屏幕行，同时记住每段文字来自原文的哪里。
//!
//! 以前直接交给 Paragraph 折行，画完就只剩屏幕上的字符，分不清哪些是正文、哪些是
//! 角色标记和缩进。现在自己折行，每一段都带上出处，选中和复制就能只认正文。
//! 以后 markdown 渲染也输出成这里的 VisualLine。

use std::ops::Range;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{Message, Role};
use crate::ui::theme::ACCENT;

/// 角色标记和续行缩进都占 2 格
const PREFIX_WIDTH: usize = 2;

/// 屏幕行上样式相同的一段文字
pub struct Piece {
    pub text: String,
    pub style: Style,
}

/// 折行之后的一个屏幕行
pub struct VisualLine {
    /// 属于第几条消息
    pub msg: usize,
    pub pieces: Vec<Piece>,
}

impl VisualLine {
    /// 转成 ratatui 的 Line，借用 pieces 里的字符串，不复制
    pub fn to_line(&self) -> Line<'_> {
        Line::from(
            self.pieces
                .iter()
                .map(|p| Span::styled(p.text.as_str(), p.style))
                .collect::<Vec<_>>(),
        )
    }
}

/// 排好版的整个消息区
#[derive(Default)]
pub struct Document {
    pub lines: Vec<VisualLine>,
}

impl Document {
    /// 按宽度把所有消息排版成屏幕行
    pub fn build(messages: &[Message], width: u16) -> Self {
        let mut doc = Document::default();
        // 正文可用的宽度 = 总宽度 - 前面的标记/缩进
        let text_width = usize::from(width).saturating_sub(PREFIX_WIDTH);
        for (msg_index, msg) in messages.iter().enumerate() {
            push_message(&mut doc.lines, msg_index, msg, text_width);
        }
        doc
    }
}

/// 一条消息 → 若干屏幕行：第一行带角色标记，其余行（包括折下来的行）都缩进 2 格对齐，
/// 最后空一行把消息隔开
fn push_message(lines: &mut Vec<VisualLine>, msg_index: usize, msg: &Message, text_width: usize) {
    let marker = match msg.role {
        Role::User => ("› ", Style::new().cyan()),
        Role::Assistant => ("● ", Style::new().fg(ACCENT)),
    };

    // 按 '\n' 拆成原文里的一行行
    for hard_line in msg.text.split('\n') {
        for row in wrap(hard_line, text_width) {
            let prefix = if lines.last().is_none_or(|l| l.msg != msg_index) {
                marker
            } else {
                ("  ", Style::new())
            };
            lines.push(VisualLine {
                msg: msg_index,
                pieces: vec![
                    Piece {
                        text: prefix.0.to_string(),
                        style: prefix.1,
                    },
                    Piece {
                        text: hard_line[row].to_string(),
                        style: Style::new(),
                    },
                ],
            });
        }
    }

    lines.push(VisualLine {
        msg: msg_index,
        pieces: Vec::new(),
    });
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
}
