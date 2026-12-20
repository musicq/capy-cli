use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Widget, Wrap};

/// 底部输入框：自己管自己的文字，也知道怎么把自己画出来
#[derive(Default)]
pub struct InputBox {
    text: String,
    /// 从底部往上滚了几行。0 = 停在底部，跟着最新输入
    scroll_up: u16,
}

impl InputBox {
    pub fn handle_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => {
                self.text.push(c);
                self.scroll_up = 0; // 一打字就跳回底部
            }
            KeyCode::Backspace => {
                self.text.pop();
                self.scroll_up = 0;
            }
            // 这里先不管上限，render 时才知道最多能滚几行
            KeyCode::Up => self.scroll_up = self.scroll_up.saturating_add(1),
            KeyCode::Down => self.scroll_up = self.scroll_up.saturating_sub(1),
            _ => {}
        }
    }
}

/// 给 &mut InputBox 实现 Widget：画的时候可变借用，render 里可以改 scroll_up
impl Widget for &mut InputBox {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 边框和文字分开画：先画框，再在框里面（inner）画文字
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(" 输入 ");
        let inner = block.inner(area);
        block.render(area, buf);

        // 光标：在文字末尾接一个反色的空格，看起来就是一个方块。
        // 它和文字在同一个 Line 里，所以会跟着文字一起折行、一起滚动。
        // 用不换行空格 \u{a0} 而不是普通空格：普通空格刚好落在行尾时，
        // 折行会把它当成断行处吞掉，光标就不见了
        let line = Line::from(vec![
            Span::raw(self.text.as_str()),
            Span::raw("\u{a0}").reversed(),
        ]);

        // 超过宽度自动换行；trim: false 保留行首空格
        let paragraph = Paragraph::new(line).wrap(Wrap { trim: false });

        // 最多能往上滚几行 = 折行后总行数 - 可见行数（宽度只有现在才知道）
        let lines = paragraph.line_count(inner.width) as u16;
        let max_scroll = lines.saturating_sub(inner.height);
        // 按 ↑ 太多次也不会滚过头：在这里把 scroll_up 修正回合法范围
        self.scroll_up = self.scroll_up.min(max_scroll);

        // Paragraph::scroll 要的是“从顶部跳过几行”，从底部的偏移换算一下
        let top = max_scroll - self.scroll_up;
        paragraph.scroll((top, 0)).render(inner, buf);
    }
}
