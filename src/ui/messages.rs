//! The message area: keeps all messages, handles scrolling and draws the laid-out lines.
//! Layout lives in layout (markdown for assistant messages in markdown), the scrollbar in scrollbar, text selection in selection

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

/// When drag-selecting outside the text area, how often to auto-scroll
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Who a message is from
pub enum Role {
    User,
    Assistant,
    /// A tool call: what was called and how it went
    Tool,
}

pub struct Message {
    pub role: Role,
    pub text: String,
    /// Folded-away detail (a tool's full output, the diff of an edit). Messages that have it expand when their title is clicked
    pub detail: Option<String>,
    /// Whether it's expanded now
    pub expanded: bool,
    /// When the expanded content is taller than the maximum, how many rows it's scrolled down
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

/// Result of the message area handling a mouse event
pub enum MouseResult {
    /// Nothing to do with the message area
    Ignored,
    /// The message area used this event
    Handled,
    /// A selection was finished (mouse released); this is the selected text, for the layer above to copy
    Copy(String),
}

/// The message area: keeps all messages in order, sticks to the newest by default, can scroll back
#[derive(Default)]
pub struct MessageList {
    messages: Vec<Message>,
    /// Cached layout, stored with the width it was made for. Only redone when a message arrives or the width changes;
    /// every mouse move redraws, and without the cache every message would be re-wrapped each time
    layout: Option<(u16, Document)>,
    /// How many lines scrolled up from the bottom. 0 = at the bottom, following the newest message
    scroll_up: u16,
    /// Height of the visible area when last drawn; paging uses it to decide how far a page goes
    page_height: u16,
    /// Total lines of the layout when last drawn; used to convert positions while dragging the scrollbar
    total_lines: u16,
    /// Where the text area was on screen when last drawn; mouse coordinates are converted to line and column with it
    text_area: Rect,
    scrollbar: MessageScrollbar,
    /// The text being drag-selected. Cleared once it's copied on mouse release
    selection: Option<Selection>,
    /// The mouse is held down selecting text
    selecting: bool,
    /// Counts double and triple clicks
    clicks: ClickCounter,
    /// Last mouse position while drag-selecting. Auto-scroll keeps going from it even when the mouse rests outside the text area
    drag_pos: Position,
    /// When the next auto-scroll happens. None = no auto-scroll needed now
    next_autoscroll: Option<Instant>,
    /// Whether the press landed on an expandable title; if nothing was selected on release, expand/collapse it
    pressed_toggle: Option<usize>,
    /// The top position to keep on the next render after expanding/collapsing
    keep_top: Option<u16>,
}

impl MessageList {
    /// Add a message and return its index, so it can be changed later with set_text
    pub fn push(&mut self, role: Role, text: String) -> usize {
        self.messages.push(Message::new(role, text));
        // The content changed, so the layout has to be redone
        self.layout = None;
        // A new message jumps back to the bottom
        self.scroll_up = 0;
        self.messages.len() - 1
    }

    /// Change the text of a message (a tool result came back and goes under its call)
    pub fn set_text(&mut self, index: usize, text: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.text = text;
            self.layout = None;
        }
    }

    /// Give a message expandable detail
    pub fn set_detail(&mut self, index: usize, detail: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.detail = Some(detail);
            self.layout = None;
        }
    }

    /// Expand or collapse a message. The clicked line stays put on screen:
    /// scroll_up counts from the bottom, so content below growing or shrinking would move everything above it; remember the current top,
    /// and convert back on the next render, once the layout is done and the new total is known
    fn toggle(&mut self, index: usize) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.expanded = !msg.expanded;
            self.layout = None;
            self.keep_top = Some(self.top());
        }
    }

    /// Which laid-out line is at this screen position
    fn line_at(&self, pos: Position) -> Option<&VisualLine> {
        let (_, doc) = self.layout.as_ref()?;
        if !self.text_area.contains(pos) {
            return None;
        }
        let row = usize::from(self.top()) + usize::from(pos.y - self.text_area.y);
        doc.lines.get(row)
    }

    /// Whether this screen position is a title that can be expanded/collapsed; if so, return the message index
    fn toggle_at(&self, pos: Position) -> Option<usize> {
        let line = self.line_at(pos)?;
        line.toggle.then_some(line.msg)
    }

    /// Mouse wheel over expanded tool content: scroll the content itself. Returns false when it's not over scrollable content,
    /// or the content is already at its end, so the whole message area scrolls instead (scrolling on never gets stuck inside)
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

    /// Whether the mouse is over a clickable title (switch to the hand pointer)
    pub fn on_toggle(&self, pos: Position) -> bool {
        self.toggle_at(pos).is_some()
    }

    /// Replace the text of the last message
    pub fn replace_last(&mut self, text: String) {
        if let Some(last) = self.messages.last_mut() {
            last.text = text;
            self.layout = None;
        }
    }

    /// Scroll up n lines. No upper limit here; only render knows how far it can go
    pub fn scroll_up_by(&mut self, n: u16) {
        self.scroll_up = self.scroll_up.saturating_add(n);
    }

    pub fn scroll_down_by(&mut self, n: u16) {
        self.scroll_up = self.scroll_up.saturating_sub(n);
    }

    /// Page up. Keeps 1 line of overlap, so the last line of the previous page is still visible and you don't lose your place
    pub fn page_up(&mut self) {
        self.scroll_up_by(self.page_step());
    }

    pub fn page_down(&mut self) {
        self.scroll_down_by(self.page_step());
    }

    fn page_step(&self) -> u16 {
        self.page_height.saturating_sub(1).max(1)
    }

    /// Handle a mouse event
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> MouseResult {
        // The scrollbar comes first; events it doesn't want may be text selection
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

    /// Press starts a selection, drag extends it, release ends it and hands the selected text over to be copied
    fn handle_selection_mouse(&mut self, mouse: MouseEvent) -> MouseResult {
        let handled = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let pos = Position::new(mouse.column, mouse.row);
                // Wherever the click is, the old selection goes away; only a click inside the text area starts a new one
                self.selection = None;
                if !self.text_area.contains(pos) {
                    return MouseResult::Ignored;
                }
                self.pressed_toggle = self.toggle_at(pos);
                // Two quick clicks on a title expand and collapse it, not a double-click word selection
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
                // Dragged past the top or bottom of the text area: start timed auto-scrolling; stop when dragged back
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
                // Copy on release (like many terminals' "copy on select"), then clear the selection right away,
                // so the highlight disappears. A plain click without dragging has no text: on a title it expands/collapses it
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

    /// Move the other end of the selection to where the mouse is now
    fn extend_selection(&mut self) {
        if let Some(hit) = self.hit(self.drag_pos.x, self.drag_pos.y)
            && let Some(selection) = &mut self.selection
        {
            selection.extend(hit);
        }
    }

    /// How far outside the text area the mouse is while drag-selecting: negative = above, positive = below, 0 = inside.
    /// The farther away, the faster it scrolls, at most 5 lines at a time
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

    /// How long until the next auto-scroll. The event loop uses it to know when to wake up
    pub fn next_tick(&self) -> Option<Duration> {
        let next = self.next_autoscroll?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// Auto-scroll once when it's time, and keep the selection following. Called on every event loop iteration; does nothing before it's time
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
            // Scroll up, but not past the top. Clamp it here because the selection is about to use the new position
            self.scroll_up = self.scroll_up.saturating_add(lines).min(self.max_scroll());
        } else {
            self.scroll_down_by(lines);
        }
        // The content scrolled, so there's a different character under the mouse now
        self.extend_selection();
        self.next_autoscroll = Some(Instant::now() + AUTOSCROLL_INTERVAL);
    }

    fn selected_text(&self) -> Option<String> {
        let (_, doc) = self.layout.as_ref()?;
        self.selection.as_ref()?.text(doc)
    }

    /// Screen coordinates -> source position. Dragged outside the text area clamps to the edge: above means the first line, left means the start of the line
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

    /// Whether the mouse is over the scrollbar
    pub fn on_scrollbar(&self, pos: Position) -> bool {
        self.scrollbar.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.scrollbar.is_dragging()
    }

    /// How far it can scroll up = total lines - visible lines
    fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.page_height)
    }

    /// Which line is the first visible one (counted from the top)
    fn top(&self) -> u16 {
        // scroll_up is only clamped in render; computing a position before rendering may overshoot, hence saturating
        self.max_scroll().saturating_sub(self.scroll_up)
    }
}

/// Implemented for &mut: render updates the layout cache, fixes scroll_up and records the visible height
impl Widget for &mut MessageList {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // The rightmost column is for the scrollbar. Kept even without a scrollbar, so text doesn't re-wrap and jump when one appears
        let [text_area, scrollbar_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        // 1 cell on each side, roughly lined up with the text in the input box
        let area = text_area.inner(Margin::new(1, 0));
        self.text_area = area;

        // Width changed (or never laid out): redo the layout
        if self.layout.as_ref().is_none_or(|(w, _)| *w != area.width) {
            self.layout = Some((area.width, Document::build(&self.messages, area.width)));
        }
        let Some((_, doc)) = &self.layout else {
            return;
        };

        // Width and height are only known now: record them, then fix a scroll_up that went too far
        self.total_lines = doc.lines.len() as u16;
        self.page_height = area.height;
        if let Some(top) = self.keep_top.take() {
            self.scroll_up = self.max_scroll().saturating_sub(top);
        }
        self.scroll_up = self.scroll_up.min(self.max_scroll());
        let top = self.top();

        // Draw line by line starting at line top; set_line clips whatever is wider than the area.
        // The selected part gets its highlight in to_line
        for (y, line) in (area.y..area.bottom()).zip(doc.lines.iter().skip(usize::from(top))) {
            let selected = self.selection.as_ref().and_then(|s| s.range_in(line.msg));
            buf.set_line(area.x, y, &line.to_line(selected), area.width);
        }

        self.scrollbar
            .render(scrollbar_area, buf, self.total_lines, top, self.page_height);
    }
}
