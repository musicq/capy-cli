use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Widget, Wrap,
};

use super::theme::ACCENT;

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
    /// 上一次画的时候折行后一共几行，鼠标拖动滚动条时用来换算位置
    total_lines: u16,
    /// 上一次画的时候滚动条在屏幕上的位置。没有滚动条时是空的 Rect，点不中
    scrollbar_area: Rect,
    /// 是否正按着鼠标在拖滚动条
    dragging: bool,
    /// 鼠标正悬停在滚动条上
    hover: bool,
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

    /// 处理鼠标在滚动条上的按下、拖动、松开。返回 true 表示这个事件被滚动条用掉了
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        // 不管什么事件，先更新悬停状态
        self.hover = self.on_scrollbar(pos);
        match mouse.kind {
            // 在滚动条上按下左键：开始拖动，并立刻跳到这个位置
            MouseEventKind::Down(MouseButton::Left) if self.scrollbar_area.contains(pos) => {
                self.dragging = true;
                self.jump_to(mouse.row);
                true
            }
            // 拖动中：鼠标移出滚动条那一列也继续跟着走，体验和普通滚动条一样
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                self.jump_to(mouse.row);
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                self.dragging = false;
                true
            }
            _ => false,
        }
    }

    /// 鼠标在不在滚动条上。没有滚动条时 scrollbar_area 是空的，永远是 false
    pub fn on_scrollbar(&self, pos: Position) -> bool {
        self.scrollbar_area.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// 让滑块的中心对准屏幕上第 row 行
    fn jump_to(&mut self, row: u16) {
        let track = self.scrollbar_area;
        if track.height == 0 {
            return;
        }
        let max_scroll = self.total_lines.saturating_sub(self.page_height);

        // 鼠标在轨道里的第几格，拖到轨道外面也夹回范围内
        let y = row.saturating_sub(track.y).min(track.height - 1);
        // 轨道上的一格代表 total_lines / track.height 行内容。
        // 用这一格的中点（y + 0.5）换算，乘法先转成 u32，免得 u16 溢出
        let center =
            (2 * u32::from(y) + 1) * u32::from(self.total_lines) / (2 * u32::from(track.height));
        // 中心往上半屏就是可见区域的第一行
        let top = (center as u16)
            .saturating_sub(self.page_height / 2)
            .min(max_scroll);
        self.scroll_up = max_scroll - top;
    }
}

/// 给 &mut 实现：render 时要修正 scroll_up，并记下可见高度
impl Widget for &mut MessageList {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 最右边一列留给滚动条。没有滚动条时也留着，免得出现滚动条时文字重新折行跳一下
        let [text_area, scrollbar_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        // 左右各留 1 格，和输入框里的文字大致对齐
        let area = text_area.inner(Margin::new(1, 0));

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

        // 内容没超出一屏就不画滚动条，也不让它接收点击
        self.total_lines = lines;
        if max_scroll == 0 {
            self.scrollbar_area = Rect::default();
            return;
        }
        self.scrollbar_area = scrollbar_area;

        // ScrollbarState 的三个数：
        // content_length = 一共有几个可滚到的位置（0..=max_scroll，所以 +1）
        // position = 现在在哪个位置（顶部跳过的行数）
        // viewport_content_length = 一屏能看到几行，决定滑块有多长
        let mut state = ScrollbarState::new(usize::from(max_scroll) + 1)
            .position(usize::from(top))
            .viewport_content_length(usize::from(area.height));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            // 不要上下两端的箭头，整列都是轨道
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::new().dark_gray())
            // 滑块用整格的方块，比细线粗，也更好点中
            .thumb_symbol("█")
            // 悬停或拖动时滑块用强调色
            .thumb_style(if self.hover || self.dragging {
                Style::new().fg(ACCENT)
            } else {
                Style::new().gray()
            });
        // Scrollbar 是 StatefulWidget：画的时候要带上 state
        scrollbar.render(scrollbar_area, buf, &mut state);
    }
}

/// 一条消息 → 若干行：第一行带角色标记，后面的行缩进对齐，最后空一行
fn message_lines(msg: &Message) -> Vec<Line<'_>> {
    let marker = match msg.role {
        Role::User => "› ".cyan(),
        Role::Assistant => "● ".fg(ACCENT),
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
