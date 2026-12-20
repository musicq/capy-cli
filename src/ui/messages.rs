use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Widget, Wrap};

/// 一条消息是谁说的
pub enum Role {
    User,
    // 接上 agent 之后才会用到，先让编译器别报“没用到”的警告
    #[allow(dead_code)]
    Assistant,
}

pub struct Message {
    pub role: Role,
    pub text: String,
}

/// 消息区：按顺序保存所有消息，画的时候自动滚到最新一条
#[derive(Default)]
pub struct MessageList {
    messages: Vec<Message>,
}

impl MessageList {
    pub fn push(&mut self, role: Role, text: String) {
        self.messages.push(Message { role, text });
    }
}

impl Widget for &MessageList {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 左右各留 1 格，和输入框里的文字大致对齐
        let area = area.inner(Margin::new(1, 0));

        // 所有消息拼成一个多行的 Text
        let mut text = Text::default();
        for msg in &self.messages {
            text.extend(message_lines(msg));
        }

        // 自动滚到底：折行后的总行数超过可见高度，就跳过前面多出来的行
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let lines = paragraph.line_count(area.width) as u16;
        let scroll = lines.saturating_sub(area.height);
        paragraph.scroll((scroll, 0)).render(area, buf);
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
