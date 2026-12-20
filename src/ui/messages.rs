//! 消息区：保存所有消息，负责滚动和把排好版的行画出来。
//! 排版在 layout（助手消息的 markdown 在 markdown），滚动条在 scrollbar，选中文字在 selection

mod layout;
mod markdown;
mod scrollbar;
mod selection;

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::widgets::Widget;

use layout::{Document, VisualLine};
use scrollbar::{MessageScrollbar, ScrollbarAction};
use selection::{ClickCounter, Hit, Selection};

/// 拖选到文字区外面时，每隔多久自动滚一次
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// 一条消息是谁说的
pub enum Role {
    User,
    Assistant,
    /// 一次工具调用：调用了什么，结果怎样
    Tool,
    /// 模型的思考过程，暗色显示，想完折叠成一行
    Thinking,
}

pub struct Message {
    pub role: Role,
    pub text: String,
    /// 折叠起来的详细内容（工具的完整输出、改动的 diff）。有它的消息点一下标题能展开
    pub detail: Option<String>,
    /// 现在是不是展开的
    pub expanded: bool,
    /// 展开的内容超过最大高度时，往下滚了几行
    pub detail_scroll: usize,
}

impl Message {
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        Message {
            role,
            text: text.into(),
            detail: None,
            expanded: false,
            detail_scroll: 0,
        }
    }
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
    /// 正在拖选的文字。松开鼠标复制完就清掉
    selection: Option<Selection>,
    /// 正按着鼠标在选文字
    selecting: bool,
    /// 数双击、三击
    clicks: ClickCounter,
    /// 拖选时鼠标最后的位置。鼠标停在文字区外面不动时也要靠它继续自动滚动
    drag_pos: Position,
    /// 下一次自动滚动的时间。None = 现在不需要自动滚动
    next_autoscroll: Option<Instant>,
    /// 按下鼠标时是不是点在可以展开的标题上，松开时没有选中文字就展开/收起它
    pressed_toggle: Option<usize>,
    /// 展开/收起之后，下次 render 要保持的顶部位置
    keep_top: Option<u16>,
}

impl MessageList {
    /// 加一条消息，返回它的位置，以后可以用 set_text 改它
    pub fn push(&mut self, role: Role, text: String) -> usize {
        self.messages.push(Message::new(role, text));
        // 内容变了，排版要重来
        self.layout = None;
        // 来了新消息就跳回底部
        self.scroll_up = 0;
        self.messages.len() - 1
    }

    /// 改某一条消息的文字（工具结果回来了，补到那条工具调用下面）
    pub fn set_text(&mut self, index: usize, text: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.text = text;
            self.layout = None;
        }
    }

    /// 给某一条消息放上可以展开的详细内容
    pub fn set_detail(&mut self, index: usize, detail: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.detail = Some(detail);
            self.layout = None;
        }
    }

    /// 展开或收起一条消息。点击的那一行在屏幕上不动：
    /// scroll_up 是从底部数的，下面的内容变长变短会让上面的东西跟着跑，所以记住现在的顶部，
    /// 下次 render 排好版、知道新的总行数以后再换算回去
    fn toggle(&mut self, index: usize) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.expanded = !msg.expanded;
            self.layout = None;
            self.keep_top = Some(self.top());
        }
    }

    /// 屏幕上这个位置是哪一个排好版的行
    fn line_at(&self, pos: Position) -> Option<&VisualLine> {
        let (_, doc) = self.layout.as_ref()?;
        if !self.text_area.contains(pos) {
            return None;
        }
        let row = usize::from(self.top()) + usize::from(pos.y - self.text_area.y);
        doc.lines.get(row)
    }

    /// 屏幕上这个位置是不是一条可以展开/收起的标题行，是的话返回消息的位置
    fn toggle_at(&self, pos: Position) -> Option<usize> {
        let line = self.line_at(pos)?;
        line.toggle.then_some(line.msg)
    }

    /// 滚轮在展开的工具内容上：滚内容自己。返回 false 表示不是在能滚的内容上，
    /// 或者已经滚到头了，交给外面滚整个消息区（这样一路滚下去不会卡在里面）
    pub fn scroll_detail(&mut self, pos: Position, delta: isize) -> bool {
        let Some(line) = self.line_at(pos) else {
            return false;
        };
        let (Some(max), index) = (line.scroll_max, line.msg) else {
            return false;
        };
        let msg = &mut self.messages[index];
        let current = msg.detail_scroll.min(max);
        let next = current.saturating_add_signed(delta).min(max);
        if next == current {
            return false;
        }
        msg.detail_scroll = next;
        self.layout = None;
        true
    }

    /// 鼠标在不在可以点开的标题上（换成手形指针）
    pub fn on_toggle(&self, pos: Position) -> bool {
        self.toggle_at(pos).is_some()
    }

    /// 去掉最后一条（没有文字的回复不用占一行“思考中…”）
    pub fn pop(&mut self) {
        self.messages.pop();
        self.layout = None;
    }

    /// 替换最后一条消息的文字（占位的“思考中…”换成真正的回复）
    pub fn replace_last(&mut self, text: String) {
        if let Some(last) = self.messages.last_mut() {
            last.text = text;
            self.layout = None;
        }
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
                self.pressed_toggle = self.toggle_at(pos);
                // 标题行上快速点两下是展开又收起，不当成双击选词
                let clicks = match self.pressed_toggle {
                    Some(_) => 1,
                    None => self.clicks.click(mouse.column, mouse.row),
                };
                self.selection = match (&self.layout, self.hit(mouse.column, mouse.row)) {
                    (Some((_, doc)), Some(hit)) => Some(Selection::start_unit(doc, hit, clicks)),
                    _ => None,
                };
                self.selecting = self.selection.is_some();
                self.drag_pos = pos;
                self.selecting
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                self.drag_pos = Position::new(mouse.column, mouse.row);
                self.extend_selection();
                // 拖出了文字区的上下边：开始定时自动滚动；拖回来就停
                self.next_autoscroll = match (self.autoscroll_speed(), self.next_autoscroll) {
                    (0, _) => None,
                    (_, Some(next)) => Some(next),
                    (_, None) => Some(Instant::now() + AUTOSCROLL_INTERVAL),
                };
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                self.next_autoscroll = None;
                // 松开就复制（和很多终端的“选中即复制”一样），然后马上取消选中，
                // 高亮消失，恢复原样。只是点了一下没拖动时没有文字：点在标题上就展开/收起
                let text = self.selected_text();
                self.selection = None;
                let pressed = self.pressed_toggle.take();
                match text {
                    Some(text) => return MouseResult::Copy(text),
                    None => {
                        let released = self.toggle_at(Position::new(mouse.column, mouse.row));
                        if let Some(index) = pressed.filter(|&i| released == Some(i)) {
                            self.toggle(index);
                        }
                        true
                    }
                }
            }
            _ => false,
        };
        if handled {
            MouseResult::Handled
        } else {
            MouseResult::Ignored
        }
    }

    /// 选区的另一头跟到鼠标现在的位置
    fn extend_selection(&mut self) {
        if let Some(hit) = self.hit(self.drag_pos.x, self.drag_pos.y)
            && let Some(selection) = &mut self.selection
        {
            selection.extend(hit);
        }
    }

    /// 拖选时鼠标在文字区外面多远：负数 = 在上面，正数 = 在下面，0 = 在里面。
    /// 离得越远滚得越快，最快一次 5 行
    fn autoscroll_speed(&self) -> i32 {
        let area = self.text_area;
        let row = i32::from(self.drag_pos.y);
        let distance = if row < i32::from(area.top()) {
            row - i32::from(area.top())
        } else if row >= i32::from(area.bottom()) {
            row - i32::from(area.bottom()) + 1
        } else {
            0
        };
        distance.clamp(-5, 5)
    }

    /// 离下一次自动滚动还有多久。事件循环靠它知道要在什么时候醒来
    pub fn next_tick(&self) -> Option<Duration> {
        let next = self.next_autoscroll?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// 到点了就自动滚动一次，并让选区跟上。每一轮事件循环都会调用，没到点什么都不做
    pub fn on_tick(&mut self) {
        let Some(next) = self.next_autoscroll else {
            return;
        };
        if Instant::now() < next {
            return;
        }
        let speed = self.autoscroll_speed();
        let lines = speed.unsigned_abs() as u16;
        if speed < 0 {
            // 往上滚，但不能超过顶。这里先夹好，因为马上就要用新位置算选区
            self.scroll_up = self.scroll_up.saturating_add(lines).min(self.max_scroll());
        } else {
            self.scroll_down_by(lines);
        }
        // 内容滚动了，鼠标底下换成了别的字
        self.extend_selection();
        self.next_autoscroll = Some(Instant::now() + AUTOSCROLL_INTERVAL);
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
        // scroll_up 只在 render 时才夹到上限，渲染之前就算位置的话可能超过，所以用 saturating
        self.max_scroll().saturating_sub(self.scroll_up)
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
        if let Some(top) = self.keep_top.take() {
            self.scroll_up = self.max_scroll().saturating_sub(top);
        }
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
