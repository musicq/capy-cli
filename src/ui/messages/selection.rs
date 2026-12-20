//! 文字选中：把鼠标落点换算成原文位置，维护选区，取出选中的文字。
//!
//! 选区记的是原文位置（第几条消息的第几个字节），不是屏幕坐标，所以滚动、窗口变宽变窄、
//! 来了新消息，选区都还停在原来那几个字上

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::layout::{Document, TextPos, VisualLine};

/// 鼠标落在了哪。
/// 落在一个字上时，before / after 是这个字前、后两个位置；
/// 落在装饰或空白上时吸附到最近的正文，before == after
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    before: TextPos,
    after: TextPos,
}

impl Hit {
    fn at(pos: TextPos) -> Self {
        Hit {
            before: pos,
            after: pos,
        }
    }
}

/// 一次选中：从按下的位置（anchor）拖到当前位置（focus）
pub struct Selection {
    anchor: Hit,
    focus: Hit,
    /// 按下之后还没拖动过：这时只是一次点击，不算选中了东西
    moved: bool,
}

impl Selection {
    /// 按下鼠标，开始一次新的选中
    pub fn start(hit: Hit) -> Self {
        Selection {
            anchor: hit,
            focus: hit,
            moved: false,
        }
    }

    /// 拖到了新位置
    pub fn extend(&mut self, hit: Hit) {
        self.focus = hit;
        self.moved = true;
    }

    /// 选中的范围 [start, end)。没选中任何字时是 None。
    ///
    /// 往后拖时从按下那个字的前面选到当前这个字的后面，往前拖时反过来，
    /// 这样两头的字都会被选上，和终端、编辑器的手感一样
    pub fn range(&self) -> Option<(TextPos, TextPos)> {
        if !self.moved {
            return None;
        }
        let (start, end) = if self.focus.before >= self.anchor.before {
            (self.anchor.before, self.focus.after)
        } else {
            (self.focus.before, self.anchor.after)
        };
        (start < end).then_some((start, end))
    }

    /// 第 msg 条消息里被选中的字节范围，画高亮时用
    pub fn range_in(&self, msg: usize) -> Option<Range<usize>> {
        let (start, end) = self.range()?;
        if msg < start.msg || msg > end.msg {
            return None;
        }
        let lo = if msg == start.msg { start.offset } else { 0 };
        let hi = if msg == end.msg {
            end.offset
        } else {
            usize::MAX
        };
        Some(lo..hi)
    }

    /// 取出选中的文字。跨消息时，消息之间空一行，和屏幕上看到的一样
    pub fn text(&self, doc: &Document) -> Option<String> {
        let (start, end) = self.range()?;
        let parts: Vec<&str> = (start.msg..=end.msg)
            .filter_map(|msg| {
                let text = doc.texts.get(msg)?;
                let lo = if msg == start.msg { start.offset } else { 0 };
                let hi = if msg == end.msg {
                    end.offset
                } else {
                    text.len()
                };
                Some(&text[lo..hi])
            })
            // 选区可能刚好从一条消息的末尾开始，那一条贡献的是空字符串
            .filter(|part| !part.is_empty())
            .collect();
        Some(parts.join("\n\n"))
    }
}

/// 排版后的第 row 行、第 col 列（都从 0 开始，col 不含左边距）落在原文哪里。
/// row 超出最后一行时按最后一行算；整个消息区是空的时候返回 None
pub fn hit_test(doc: &Document, row: usize, col: usize) -> Option<Hit> {
    let row = row.min(doc.lines.len().checked_sub(1)?);
    if let Some(hit) = hit_in_line(&doc.lines[row], col) {
        return Some(hit);
    }
    // 这一行没有正文（消息之间的空行）：吸附到上面最近一行正文的末尾，
    // 上面没有就吸附到下面最近一行的开头
    doc.lines[..row]
        .iter()
        .rev()
        .find_map(VisualLine::text_end)
        .or_else(|| doc.lines[row + 1..].iter().find_map(VisualLine::text_start))
        .map(Hit::at)
}

/// 在一行里找第 col 列。这一行没有正文时返回 None
fn hit_in_line(line: &VisualLine, col: usize) -> Option<Hit> {
    let pos = |offset| TextPos {
        msg: line.msg,
        offset,
    };
    // 屏幕上从左往右数到第几格了
    let mut x = 0;
    // 点在了装饰（标记、缩进）上：吸附到它右边第一段正文的开头
    let mut on_decoration = false;

    for piece in &line.pieces {
        let width = piece.text.width();
        let Some(src) = piece.source else {
            on_decoration |= (x..x + width).contains(&col);
            x += width;
            continue;
        };
        if on_decoration {
            return Some(Hit::at(pos(src)));
        }
        // 一个字一个字地数宽度，找到 col 落在哪个字上
        for (i, g) in piece.text.grapheme_indices(true) {
            let w = g.width();
            if (x..x + w).contains(&col) {
                return Some(Hit {
                    before: pos(src + i),
                    after: pos(src + i + g.len()),
                });
            }
            x += w;
        }
    }
    // 点在了这一行文字的右边（或者装饰后面已经没有正文）：吸附到这一行正文的末尾
    line.text_end().map(Hit::at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::messages::{Message, Role};

    fn doc() -> Document {
        let messages = vec![
            Message {
                role: Role::User,
                text: "hello world".into(),
            },
            Message {
                role: Role::Assistant,
                text: "你好\nsecond".into(),
            },
        ];
        // 正文宽 8 格："hello " / "world" 折成两行
        Document::build(&messages, 10)
    }

    fn pos(msg: usize, offset: usize) -> TextPos {
        TextPos { msg, offset }
    }

    #[test]
    fn hit_on_text_and_decoration() {
        let doc = doc();
        // 第 0 行 "› hello "：第 2 列是 h
        assert_eq!(
            hit_test(&doc, 0, 2),
            Some(Hit {
                before: pos(0, 0),
                after: pos(0, 1)
            })
        );
        // 点在标记上：吸附到 h 前面
        assert_eq!(hit_test(&doc, 0, 0), Some(Hit::at(pos(0, 0))));
        // 第 1 行 "  world"，点在右边空白：吸附到 world 末尾
        assert_eq!(hit_test(&doc, 1, 9), Some(Hit::at(pos(0, 11))));
        // 第 2 行是空行：吸附到上一条消息末尾
        assert_eq!(hit_test(&doc, 2, 3), Some(Hit::at(pos(0, 11))));
        // 第 3 行 "● 你好"：第 4、5 列都是“好”（宽字符占两格）
        let hao = Some(Hit {
            before: pos(1, 3),
            after: pos(1, 6),
        });
        assert_eq!(hit_test(&doc, 3, 4), hao);
        assert_eq!(hit_test(&doc, 3, 5), hao);
    }

    #[test]
    fn selection_range() {
        let doc = doc();
        // 只按下没拖动：不算选中
        let mut sel = Selection::start(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.range(), None);
        // 从 "world" 的 w 拖到 "你"：两头的字都选上
        sel.extend(hit_test(&doc, 3, 2).unwrap());
        assert_eq!(sel.range(), Some((pos(0, 6), pos(1, 3))));
        // 反过来拖，结果一样
        let mut sel = Selection::start(hit_test(&doc, 3, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.range(), Some((pos(0, 6), pos(1, 3))));
        // 高亮范围：第 0 条从 w 到末尾，第 1 条从开头到“你”后面
        assert_eq!(sel.range_in(0), Some(6..usize::MAX));
        assert_eq!(sel.range_in(1), Some(0..3));
    }

    #[test]
    fn selection_text_skips_decoration() {
        let doc = doc();
        // 从 "world" 的 w 拖到 "你"
        let mut sel = Selection::start(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.text(&doc), None);
        sel.extend(hit_test(&doc, 3, 2).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("world\n\n你"));
        // 反过来拖，结果一样
        let mut sel = Selection::start(hit_test(&doc, 3, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("world\n\n你"));
        // 软换行处不会多出换行符
        let mut sel = Selection::start(hit_test(&doc, 0, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 6).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("hello world"));
    }
}
