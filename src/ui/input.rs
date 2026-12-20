use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Block, BorderType, Widget};
use ratatui_textarea::{TextArea, WrapMode};

/// 底部输入框：编辑、折行、滚动都交给 ratatui-textarea，我们只做配置和真光标
pub struct InputBox {
    // 'static：TextArea 里的 Block 标题等只用字符串字面量，不借用别的数据
    textarea: TextArea<'static>,
}

impl Default for InputBox {
    fn default() -> Self {
        let mut textarea = TextArea::default();
        textarea.set_block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title(" 输入 "),
        );
        // 优先按单词折行，单词比一行还长时再按字符切
        textarea.set_wrap_mode(WrapMode::WordOrGlyph);
        // 它默认画一个反色方块当光标，我们改用终端真光标，所以把样式清空
        textarea.set_cursor_style(Style::default());
        // 它默认给光标所在行加下划线，输入框不需要
        textarea.set_cursor_line_style(Style::default());
        Self { textarea }
    }
}

impl InputBox {
    pub fn handle_key(&mut self, key: KeyEvent) {
        // 按键直接交给 TextArea：打字、删除、方向键、Ctrl+A/E 等都由它处理
        self.textarea.input(key);
    }

    /// 真光标在屏幕上的位置。要在 render 之后调用，因为滚动位置是 render 时算出来的
    pub fn cursor_position(&self, area: Rect) -> Option<Position> {
        // 文字画在边框里面
        let inner = self.textarea.block().map_or(area, |b| b.inner(area));
        // screen_cursor：光标在“折行后的全文”里的第几行第几列
        let cursor = self.textarea.screen_cursor();
        // scroll_offset：当前可见区域左上角是全文的第几行第几列
        let (top_row, top_col) = self.textarea.scroll_offset();

        // 两者相减 = 光标在可见区域里的位置；滚出去了就返回 None
        let row = cursor.row.checked_sub(top_row.into())?;
        let col = cursor.col.checked_sub(top_col.into())?;
        if row >= inner.height.into() || inner.width == 0 {
            return None;
        }
        // 一行刚好写满时，光标的列号等于宽度，落在框外面了，
        // 这时先让它停在最后一格（TextArea 不会为它多折一行）
        let col = col.min(usize::from(inner.width) - 1);
        Some(Position::new(inner.x + col as u16, inner.y + row as u16))
    }
}

impl Widget for &InputBox {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // &TextArea 本身就实现了 Widget，直接转交
        self.textarea.render(area, buf);
    }
}
