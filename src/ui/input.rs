use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::widgets::{Block, BorderType, Paragraph, Widget, Wrap};

/// 底部输入框：自己管自己的文字，也知道怎么把自己画出来
#[derive(Default)]
pub struct InputBox {
    text: String,
}

impl InputBox {
    pub fn handle_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => self.text.push(c),
            KeyCode::Backspace => {
                self.text.pop();
            }
            _ => {}
        }
    }
}

/// 给 &InputBox（引用）实现 Widget：画的时候只借用，不会把 InputBox 消耗掉
impl Widget for &InputBox {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 边框和文字分开画：先画框，再在框里面（inner）画文字
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(" 输入 ");
        let inner = block.inner(area);
        block.render(area, buf);

        // 超过宽度自动换行；trim: false 保留行首空格
        let paragraph = Paragraph::new(self.text.as_str()).wrap(Wrap { trim: false });

        // 滚动：折行后的总行数超过可见行数，就跳过前面多出来的行，
        // 让最后几行（正在打字的地方）总是可见
        let lines = paragraph.line_count(inner.width) as u16;
        let scroll = lines.saturating_sub(inner.height);
        paragraph.scroll((scroll, 0)).render(inner, buf);
    }
}
