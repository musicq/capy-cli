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
        Paragraph::new(self.text.as_str())
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .title(" 输入 "),
            )
            // 超过宽度自动换行；trim: false 保留行首空格
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }
}
