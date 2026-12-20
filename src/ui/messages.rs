//! 消息区：保存所有消息，负责滚动和把排好版的行画出来。
//! 排版在 layout，滚动条在 scrollbar

mod layout;
mod scrollbar;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::MouseEvent;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::widgets::Widget;

use layout::Document;
use scrollbar::{MessageScrollbar, ScrollbarAction};

/// 一条消息是谁说的
pub enum Role {
    User,
    Assistant,
}

pub struct Message {
    pub role: Role,
    pub text: String,
}

/// 消息区：按顺序保存所有消息，默认停在最新一条，可以往回翻
#[derive(Default)]
pub struct MessageList {
    messages: Vec<Message>,
    /// 排版结果的缓存，和排版时的宽度一起存。来了新消息或宽度变了才重新排版，
    /// 鼠标每动一下都会重画，不缓存的话每次都要把所有消息重新折一遍
    layout: Option<(u16, Document)>,
    /// 从底部往上滚了几行。0 = 停在底部，跟着最新消息
    scroll_up: u16,
    /// 上一次画的时候可见区域有几行，翻页时用它决定一页翻多少
    page_height: u16,
    /// 上一次画的时候排版后一共几行，拖动滚动条时用来换算位置
    total_lines: u16,
    scrollbar: MessageScrollbar,
}

impl MessageList {
    pub fn push(&mut self, role: Role, text: String) {
        self.messages.push(Message { role, text });
        // 内容变了，排版要重来
        self.layout = None;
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

    /// 处理鼠标事件。返回 true 表示这个事件被消息区用掉了
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        match self
            .scrollbar
            .handle_mouse(mouse, self.total_lines, self.page_height)
        {
            ScrollbarAction::Ignored => false,
            ScrollbarAction::Consumed => true,
            ScrollbarAction::JumpTo(top) => {
                self.scroll_up = self.max_scroll() - top;
                true
            }
        }
    }

    /// 鼠标在不在滚动条上
    pub fn on_scrollbar(&self, pos: Position) -> bool {
        self.scrollbar.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.scrollbar.is_dragging()
    }

    /// 最多能往上滚几行 = 总行数 - 可见行数
    fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.page_height)
    }

    /// 可见区域第一行是第几行（从顶部数）
    fn top(&self) -> u16 {
        self.max_scroll() - self.scroll_up
    }
}

/// 给 &mut 实现：render 时要更新排版缓存、修正 scroll_up，并记下可见高度
impl Widget for &mut MessageList {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // 最右边一列留给滚动条。没有滚动条时也留着，免得出现滚动条时文字重新折行跳一下
        let [text_area, scrollbar_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        // 左右各留 1 格，和输入框里的文字大致对齐
        let area = text_area.inner(Margin::new(1, 0));

        // 宽度变了（或者还没排过版）就重新排版
        if self.layout.as_ref().is_none_or(|(w, _)| *w != area.width) {
            self.layout = Some((area.width, Document::build(&self.messages, area.width)));
        }
        let Some((_, doc)) = &self.layout else {
            return;
        };

        // 宽度和高度只有现在才知道：记下来，再把翻过头的 scroll_up 修正回来
        self.total_lines = doc.lines.len() as u16;
        self.page_height = area.height;
        self.scroll_up = self.scroll_up.min(self.max_scroll());
        let top = self.top();

        // 从第 top 行开始，一行行画到屏幕上；set_line 会把超出宽度的部分裁掉
        for (y, line) in (area.y..area.bottom()).zip(doc.lines.iter().skip(usize::from(top))) {
            buf.set_line(area.x, y, &line.to_line(), area.width);
        }

        self.scrollbar
            .render(scrollbar_area, buf, self.total_lines, top, self.page_height);
    }
}
