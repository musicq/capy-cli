//! 消息区：保存所有消息，负责滚动和把排好版的行画出来。
//! 排版在 layout，滚动条在 scrollbar，选中文字在 selection

mod layout;
mod scrollbar;
mod selection;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::widgets::Widget;

use layout::Document;
use scrollbar::{MessageScrollbar, ScrollbarAction};
use selection::{Hit, Selection};

/// 一条消息是谁说的
pub enum Role {
    User,
    Assistant,
}

pub struct Message {
    pub role: Role,
    pub text: String,
}

/// 消息区处理鼠标事件的结果
pub enum MouseResult {
    /// 和消息区无关
    Ignored,
    /// 消息区用掉了这个事件
    Handled,
    /// 选完了一段文字（松开了鼠标），这是选中的内容，交给上层复制
    Copy(String),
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
    /// 上一次画的时候文字区在屏幕上的位置，鼠标坐标要靠它换算成第几行第几列
    text_area: Rect,
    scrollbar: MessageScrollbar,
    /// 当前选中的文字。松开鼠标后还保留着，直到下一次点击
    selection: Option<Selection>,
    /// 正按着鼠标在选文字
    selecting: bool,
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

    /// 处理鼠标事件
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> MouseResult {
        // 滚动条优先，它不要的事件再看是不是在选文字
        match self
            .scrollbar
            .handle_mouse(mouse, self.total_lines, self.page_height)
        {
            ScrollbarAction::Ignored => self.handle_selection_mouse(mouse),
            ScrollbarAction::Consumed => MouseResult::Handled,
            ScrollbarAction::JumpTo(top) => {
                self.scroll_up = self.max_scroll() - top;
                MouseResult::Handled
            }
        }
    }

    /// 按下开始选，拖动扩大选区，松开结束并把选中的文字交出去复制
    fn handle_selection_mouse(&mut self, mouse: MouseEvent) -> MouseResult {
        let handled = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let pos = Position::new(mouse.column, mouse.row);
                // 不管点在哪，旧的选区都取消；点在文字区里才开始新的一次
                self.selection = None;
                if !self.text_area.contains(pos) {
                    return MouseResult::Ignored;
                }
                self.selection = self.hit(mouse.column, mouse.row).map(Selection::start);
                self.selecting = self.selection.is_some();
                self.selecting
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                if let Some(hit) = self.hit(mouse.column, mouse.row)
                    && let Some(selection) = &mut self.selection
                {
                    selection.extend(hit);
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                // 松开就复制（和很多终端的“选中即复制”一样）。只是点了一下没拖动时没有文字
                if let Some(text) = self.selected_text() {
                    return MouseResult::Copy(text);
                }
                true
            }
            _ => false,
        };
        if handled {
            MouseResult::Handled
        } else {
            MouseResult::Ignored
        }
    }

    fn selected_text(&self) -> Option<String> {
        let (_, doc) = self.layout.as_ref()?;
        self.selection.as_ref()?.text(doc)
    }

    /// 屏幕坐标 → 原文位置。拖出文字区时夹回边上：拖到上面算第一行，拖到左边算行首
    fn hit(&self, column: u16, row: u16) -> Option<Hit> {
        let (_, doc) = self.layout.as_ref()?;
        let area = self.text_area;
        if area.is_empty() {
            return None;
        }
        let row = row.clamp(area.y, area.bottom() - 1) - area.y;
        let col = column.saturating_sub(area.x);
        selection::hit_test(
            doc,
            usize::from(self.top()) + usize::from(row),
            usize::from(col),
        )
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
        self.text_area = area;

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

        // 从第 top 行开始，一行行画到屏幕上；set_line 会把超出宽度的部分裁掉。
        // 选中的部分在 to_line 里加上高亮背景
        for (y, line) in (area.y..area.bottom()).zip(doc.lines.iter().skip(usize::from(top))) {
            let selected = self.selection.as_ref().and_then(|s| s.range_in(line.msg));
            buf.set_line(area.x, y, &line.to_line(selected), area.width);
        }

        self.scrollbar
            .render(scrollbar_area, buf, self.total_lines, top, self.page_height);
    }
}
