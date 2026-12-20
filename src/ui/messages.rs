use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Widget, Wrap};

/// 一条消息是谁说的
pub enum Role {
    User,
    Assistant,
}

pub struct Message {
    pub role: Role,
    pub text: String,
}

/// 消息区：按顺序保存所有消息，默认停在最新一条，可以用 PageUp/PageDown 往回翻
#[derive(Default)]
pub struct MessageList {
    messages: Vec<Message>,
    /// 从底部往上滚了几行。0 = 停在底部，跟着最新消息（和之前输入框的做法一样）
    scroll_up: u16,
    /// 上一次画的时候可见区域有几行，翻页时用它决定一页翻多少
    page_height: u16,
}

impl MessageList {
    pub fn push(&mut self, role: Role, text: String) {
        self.messages.push(Message { role, text });
        // 来了新消息就跳回底部
        self.scroll_up = 0;
    }

    /// 往上滚 n 行。这里不管上限，render 时才知道最多能滚多少
    pub fn scroll_up_by(&mut self, n: u16) {
        self.scroll_up = self.scroll_up.saturating_add(n);
    }

    pub fn scroll_down_by(&mut self, n: u16) {
        self.scroll_up = self.scroll_up.saturating_sub(n);
    }

    /// 往上翻一页。保留 1 行重叠，翻页后还能看到上一页的最后一行，不容易看丢
    pub fn page_up(&mut self) {
        self.scroll_up_by(self.page_step());
    }

    pub fn page_down(&mut self) {
        self.scroll_down_by(self.page_step());
    }

    fn page_step(&self) -> u16 {
        self.page_height.saturating_sub(1).max(1)
    }
}

/// 给 &mut 实现：render 时要修正 scroll_up，并记下可见高度
impl Widget for &mut MessageList {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 左右各留 1 格，和输入框里的文字大致对齐
        let area = area.inner(Margin::new(1, 0));

        // 所有消息拼成一个多行的 Text
        let mut text = Text::default();
        for msg in &self.messages {
            text.extend(message_lines(msg));
        }

        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });

        // 最多能往上滚几行 = 折行后总行数 - 可见行数（宽度和高度只有现在才知道）
        let lines = paragraph.line_count(area.width) as u16;
        let max_scroll = lines.saturating_sub(area.height);
        // 翻过头了就修正回来，并记下这次的可见高度给下次翻页用
        self.scroll_up = self.scroll_up.min(max_scroll);
        self.page_height = area.height;

        // Paragraph::scroll 要的是“从顶部跳过几行”，从底部的偏移换算一下
        let top = max_scroll - self.scroll_up;
        paragraph.scroll((top, 0)).render(area, buf);
    }
}

/// 一条消息 → 若干行：第一行带角色标记，后面的行缩进对齐，最后空一行
fn message_lines(msg: &Message) -> Vec<Line<'_>> {
    let marker = match msg.role {
        Role::User => "› ".cyan(),
        Role::Assistant => "● ".green(),
    };

    let mut lines = Vec::new();
    // lines() 按 '\n' 拆开，每一段都是借用 msg.text 的 &str，不复制字符串
    for (i, part) in msg.text.lines().enumerate() {
        let prefix = if i == 0 {
            marker.clone()
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![prefix, Span::raw(part)]));
    }
    lines.push(Line::default());
    lines
}
