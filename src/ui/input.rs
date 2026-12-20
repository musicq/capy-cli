use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Block, BorderType, Padding, Widget};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

/// 文字区最少显示几行、最多长到几行（再多就滚动）
const MIN_LINES: u16 = 3;
const MAX_LINES: u16 = 6;
/// 上下边框各占 1 行
const BORDER_ROWS: u16 = 2;

/// 底部输入框：编辑、折行、滚动都交给 ratatui-textarea，我们只做配置和真光标
pub struct InputBox {
    // 'static：TextArea 里的 Block 标题等只用字符串字面量，不借用别的数据
    textarea: TextArea<'static>,
}

impl Default for InputBox {
    fn default() -> Self {
        Self {
            textarea: new_textarea(),
        }
    }
}

/// 创建一个配置好的空 TextArea。初始化和发送后清空都用它
fn new_textarea() -> TextArea<'static> {
    let mut textarea = TextArea::default();
    textarea.set_block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            // 边框用暗灰色，和正文的默认前景色区分开
            .border_style(Style::new().dark_gray())
            // 左右各留 1 格，文字不贴着边框
            .padding(Padding::horizontal(1)),
    );
    // 优先按单词折行，单词比一行还长时再按字符切
    textarea.set_wrap_mode(WrapMode::WordOrGlyph);
    // 它默认画一个反色方块当光标，我们改用终端真光标，所以把样式清空
    textarea.set_cursor_style(Style::default());
    // 它默认给光标所在行加下划线，输入框不需要
    textarea.set_cursor_line_style(Style::default());
    textarea
}

impl InputBox {
    /// 处理按键。按 Enter 发送时返回输入的文字，其他情况返回 None
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<String> {
        match key.code {
            // Shift+Enter 换行。Alt+Enter 是给分不出 Shift+Enter 的终端留的后备
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.textarea.insert_newline();
                None
            }
            // Ctrl+J 换行：Ctrl+J 发的是 \n，和 Enter 的 \r 是不同的字节，所以任何终端都分得出来。
            // crossterm 在 raw mode 下把它报成 Char('j') + CONTROL。
            // TextArea 默认把 Ctrl+J 当成“删到行首”，这里先截下来
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.insert_newline();
                None
            }
            KeyCode::Enter => self.submit(),
            // 下面两个覆盖 TextArea 的默认映射（它的 Ctrl+U 是撤销），对齐 shell / macOS 习惯。
            // Ctrl+U 删到行首。Zed 终端里 Cmd+Backspace 发的就是 Ctrl+U
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.delete_line_by_head();
                None
            }
            // 撤销挪到 Ctrl+Z（raw mode 下 Ctrl+Z 不会挂起程序，会当普通按键送进来）
            KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.undo();
                None
            }
            // 其他按键交给 TextArea 的默认映射：打字、删除、方向键，以及
            // Ctrl+A/E 行首行尾、Ctrl+K 删到行尾、Ctrl+W / Alt+Backspace 删一个词、Ctrl+R 重做等
            _ => {
                self.textarea.input(key);
                None
            }
        }
    }

    /// 取出全部文字并清空输入框。空白内容不发送
    fn submit(&mut self) -> Option<String> {
        if self
            .textarea
            .lines()
            .iter()
            .all(|line| line.trim().is_empty())
        {
            return None;
        }
        // mem::replace：换上一个新的空 TextArea，把旧的整个拿出来（拿到所有权）
        let old = std::mem::replace(&mut self.textarea, new_textarea());
        Some(old.into_lines().join("\n"))
    }

    /// 输入框在给定宽度下需要的总高度（含边框）：文字 3 到 6 行，超过 6 行就滚动
    pub fn height(&self, width: u16) -> u16 {
        self.visual_lines(width).clamp(MIN_LINES, MAX_LINES) + BORDER_ROWS
    }

    /// 文字按这个宽度折行后一共几行。
    /// TextArea 没有直接提供这个数，所以借一个副本：把光标移到最后，
    /// 在草稿 Buffer 上画一次（让它按这个宽度算折行），光标所在行号 + 1 就是总行数
    fn visual_lines(&self, width: u16) -> u16 {
        let mut probe = self.textarea.clone();
        probe.move_cursor(CursorMove::Bottom);
        probe.move_cursor(CursorMove::End);
        let area = Rect::new(0, 0, width, BORDER_ROWS + 1);
        (&probe).render(area, &mut Buffer::empty(area));
        probe.screen_cursor().row as u16 + 1
    }

    /// 真光标在屏幕上的位置。要在 render 之后调用，因为滚动位置是 render 时算出来的
    pub fn cursor_position(&self, area: Rect) -> Option<Position> {
        // 文字画在边框（和内边距）里面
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
