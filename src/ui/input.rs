use std::sync::LazyLock;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Block, BorderType, Padding, Widget};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};
use regex::Regex;

use super::theme::ACCENT;
use crate::attachment::Attachment;

/// 文字区最少显示几行；随内容自动长高时最多长到几行（再多就滚动）。
/// 用鼠标拖上边框可以拉得比 AUTO_MAX_LINES 更高
const MIN_LINES: u16 = 3;
const AUTO_MAX_LINES: u16 = 6;
/// 上下边框各占 1 行
const BORDER_ROWS: u16 = 2;
/// 滚轮一格滚几行，和消息区一样
const WHEEL_LINES: i16 = 3;

/// 底部输入框：编辑、折行、滚动都交给 ratatui-textarea，我们只做配置和真光标
pub struct InputBox {
    // 'static：TextArea 里的 Block 标题等只用字符串字面量，不借用别的数据
    textarea: TextArea<'static>,
    /// 用户拖上边框设定的文字行数。None = 没拖过，完全按内容自动长高
    manual_lines: Option<u16>,
    /// 上一次画在屏幕上的区域，鼠标事件要用它判断点没点中上边框
    area: Rect,
    /// 鼠标正悬停在上边框上
    top_hover: bool,
    /// 正按着上边框拖动调整高度
    resizing: bool,
    /// 挂在输入框上的图片。文字里的 [图片 N] 占位符里的 N 就是这里的第 N 张（从 1 数）
    images: Vec<Attachment>,
}

/// 按 Enter 发出去的一条消息：去掉占位符的文字，加上它引用的图片
pub struct Submission {
    pub text: String,
    pub images: Vec<Attachment>,
}

impl Default for InputBox {
    fn default() -> Self {
        Self {
            textarea: new_textarea(),
            manual_lines: None,
            area: Rect::default(),
            top_hover: false,
            resizing: false,
            images: Vec::new(),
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
    /// 粘贴：整段文字原样插进光标处，里面的换行只是换行，不会触发发送。
    /// 有的终端粘贴时把换行发成 \r，统一换成 \n
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.textarea.insert_str(text);
    }

    /// 把一张图片挂到输入框上：在光标处插一个 [图片 N] 占位符，
    /// 和别的文字一样能编辑——把它删掉就是不要这张图了。返回占位符里的 N
    pub fn attach(&mut self, image: Attachment) -> usize {
        self.images.push(image);
        let number = self.images.len();
        self.textarea.insert_str(format!("[图片 {number}]"));
        number
    }

    /// 发送没成功（比如模型不看图）：把文字和图片放回输入框，别让用户重打。
    /// 占位符统一挪到文字后面，按 1..n 重新编号
    pub fn restore(&mut self, submission: Submission) {
        let tokens = placeholders(submission.images.len());
        let text = match (submission.text.is_empty(), tokens.is_empty()) {
            (_, true) => submission.text,
            (true, false) => tokens,
            (false, false) => format!("{} {tokens}", submission.text),
        };
        self.images = submission.images;
        self.paste(&text);
    }

    /// 处理按键。按 Enter 发送时返回要发出去的内容，其他情况返回 None
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Submission> {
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

    /// 取出全部文字并清空输入框（图片也一起交出去）。空白内容不发送
    fn submit(&mut self) -> Option<Submission> {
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
        let raw = old.into_lines().join("\n");
        Some(parse_submission(raw, std::mem::take(&mut self.images)))
    }

    /// 输入框需要的总高度（含边框），不超过 max_height。
    /// 按内容自动长高（3 到 6 行），用户拖高过的话取两者中较大的
    pub fn height(&self, width: u16, max_height: u16) -> u16 {
        let auto = self.visual_lines(width).clamp(MIN_LINES, AUTO_MAX_LINES);
        let lines = auto.max(self.manual_lines.unwrap_or(0));
        (lines + BORDER_ROWS).min(max_height)
    }

    /// 鼠标在不在上边框那一行上
    pub fn on_top_border(&self, pos: Position) -> bool {
        pos.y == self.area.y && pos.x >= self.area.x && pos.x < self.area.right()
    }

    pub fn is_resizing(&self) -> bool {
        self.resizing
    }

    /// 处理鼠标：悬停高亮上边框、按住上边框拖动调整高度。返回 true 表示事件被用掉了
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        // 不管什么事件，先更新悬停状态
        self.top_hover = self.on_top_border(pos);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if self.top_hover => {
                self.resizing = true;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if self.resizing => {
                // 输入框底边不动，上边框跟着鼠标走：新的总高度 = 底边 - 鼠标所在行
                let height = self.area.bottom().saturating_sub(mouse.row);
                let lines = height.saturating_sub(BORDER_ROWS).max(MIN_LINES);
                self.manual_lines = Some(lines);
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.resizing => {
                self.resizing = false;
                true
            }
            // 鼠标在输入框上滚轮：滚输入框自己的内容，一格 3 行。
            // TextArea::scroll 移动可见区域，光标被挤出去时会跟着移回可见区域里
            MouseEventKind::ScrollUp if self.area.contains(pos) => {
                self.textarea.scroll((-WHEEL_LINES, 0));
                true
            }
            MouseEventKind::ScrollDown if self.area.contains(pos) => {
                self.textarea.scroll((WHEEL_LINES, 0));
                true
            }
            _ => false,
        }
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

/// 文字里的图片占位符，比如 [图片 1]
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[图片 (\d+)\]").expect("占位符正则写错了"));

/// 按 1..=count 拼出占位符，中间用空格隔开
fn placeholders(count: usize) -> String {
    (1..=count)
        .map(|n| format!("[图片 {n}]"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 把文字里的占位符换成真正的图片：占位符的位置决定图片的顺序，
/// 删掉占位符就是不要那张图（图片还存在，只是没人引用，跟着这次发送一起丢掉）
fn parse_submission(raw: String, images: Vec<Attachment>) -> Submission {
    let mut attached = Vec::new();
    for captures in PLACEHOLDER.captures_iter(&raw) {
        let number: usize = captures[1].parse().unwrap_or(0);
        if let Some(image) = number.checked_sub(1).and_then(|i| images.get(i)) {
            attached.push(image.clone());
        }
    }
    Submission {
        text: PLACEHOLDER.replace_all(&raw, "").trim().to_string(),
        images: attached,
    }
}

/// 给 &mut 实现：render 时要记下自己画在哪，鼠标事件才能判断位置
impl Widget for &mut InputBox {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.area = area;
        // &TextArea 本身就实现了 Widget，直接转交
        self.textarea.render(area, buf);

        // 悬停或拖动时，把上边框那一行换成粗线并染成强调色。
        // 两个角用 ┍ ┑（竖线细、横线粗），才能和下面的细竖边框接上
        if (self.top_hover || self.resizing) && area.width >= 2 {
            let y = area.y;
            for x in area.left()..area.right() {
                let symbol = if x == area.left() {
                    "┍"
                } else if x == area.right() - 1 {
                    "┑"
                } else {
                    "━"
                };
                buf[(x, y)].set_symbol(symbol).set_fg(ACCENT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn image(width: u32) -> Attachment {
        Attachment {
            mime: "image/png",
            data: format!("image-{width}"),
            width,
            height: 10,
        }
    }

    #[test]
    fn attach_then_submit() {
        let mut input = InputBox::default();
        input.paste("看看这个");
        // 占位符插在光标处，编号从 1 开始
        assert_eq!(input.attach(image(100)), 1);
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.text, "看看这个");
        assert_eq!(submission.images.len(), 1);
        assert_eq!(submission.images[0].width, 100);
        // 发完就清空了
        assert!(input.handle_key(key(KeyCode::Enter)).is_none());
    }

    #[test]
    fn only_images_can_be_sent() {
        let mut input = InputBox::default();
        input.attach(image(100));
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.text, "");
        assert_eq!(submission.images.len(), 1);
    }

    #[test]
    fn placeholders_decide_images_and_order() {
        // 先引用的图排在前面；被删掉的占位符、瞎写的编号都不算
        let submission = parse_submission(
            "看 [图片 2] 和 [图片 1]，还有 [图片 9]".to_string(),
            vec![image(100), image(200)],
        );
        assert_eq!(submission.text, "看  和 ，还有");
        let widths: Vec<_> = submission.images.iter().map(|i| i.width).collect();
        assert_eq!(widths, vec![200, 100]);

        // 同一张图可以引用两次
        let twice = parse_submission("[图片 1] [图片 1]".to_string(), vec![image(100)]);
        assert_eq!(twice.images.len(), 2);
        assert_eq!(twice.text, "");

        // 占位符删掉了：图跟着这次发送一起丢掉
        let dropped = parse_submission("算了".to_string(), vec![image(100)]);
        assert!(dropped.images.is_empty());
        assert_eq!(dropped.text, "算了");
    }

    #[test]
    fn restore_puts_everything_back() {
        let mut input = InputBox::default();
        input.paste("看下");
        input.attach(image(100));
        input.attach(image(200));
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.images.len(), 2);

        // 发送失败（比如当前模型不看图）：放回输入框，再发一次还是原来的东西
        input.restore(submission);
        let again = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(again.text, "看下");
        let widths: Vec<_> = again.images.iter().map(|i| i.width).collect();
        assert_eq!(widths, vec![100, 200]);
    }
}
