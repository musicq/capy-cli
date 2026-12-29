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
use serde::{Deserialize, Serialize};

use super::header::Header;
use super::tasks::TaskText;
use crate::llm::NoKey;
use crate::session::Diff;
use crate::thread::journal::Changes;
use crate::ui::changes;
use layout::{Document, TextPos, Toggle, VisualLine};
pub use layout::{MessageBuilder, Part, Runs, cut, wrap};
use scrollbar::{MessageScrollbar, ScrollbarAction};
use selection::{ClickCounter, Hit, Selection};

/// When drag-selecting outside the text area, how often to auto-scroll
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Who a message is from
#[derive(Clone)]
pub enum Role {
    User,
    Assistant,
    /// A tool call: what was called and how it went
    Tool,
    /// A command that the user ran themself, by its id. Drawn like a tool call, but its output is open from the start,
    /// and it is never folded away
    Command(String),
    /// The sub-agent with this number, where the model started it: its title and how it is doing. It isn't folded, as
    /// it goes on after its turn
    Agent(u64),
    /// What became of a background task, as tasks::notice says it
    Notice,
    /// What `/undo` or `/redo` did, as undo.rs says it. Gone with the next turn
    Undo,
    /// What the turn above it changed. It has no text: how much is shown depends on the width (ui/changes.rs)
    Changes(Changes),
    /// The page of `/diff`. Boxed, as it is much larger than the others
    Diff(Box<Diff>),
    /// The conversation before it was replaced by a summary for the model. The summary is the detail
    Divider,
    /// The model has no key, and nobody has said anything yet: how to get one. Above everything else
    NoKey(NoKey),
    /// Something didn't work
    Warning,
    /// The conversation can't go on like this. `⚠` and what to do, in red
    Error,
    /// A command palette page about a background task: the text is its output
    Task(TaskText),
    /// The text of a command palette page, alone in a list of its own: no marker in front, and quieter markdown
    Page,
}

#[derive(Clone)]
pub struct Message {
    pub role: Role,
    pub text: String,
    /// Folded-away detail (a tool's full output, the diff of an edit). Messages that have it expand when their title is clicked
    pub detail: Option<String>,
    /// Whether it's expanded now
    pub expanded: bool,
    /// When the expanded content is taller than the maximum, how many rows it's scrolled down
    pub detail_scroll: usize,
    /// A tool call that has its final status (a result came back, or it was cancelled or abandoned).
    /// Until then it's drawn bright, so the call being waited on stands out from the finished ones
    pub done: bool,
    /// Set only on the first message of a folded run of tool calls; see Fold
    pub fold: Option<Fold>,
    /// Only on this screen, not part of the thread: a local command's output, a startup warning. A replay of the
    /// thread won't have it, so a saved view counts messages without these
    pub local: bool,
    /// The background task it says something about
    pub about: Option<u64>,
}

/// A run of consecutive tool calls from a finished turn, shown as one summary line until it's clicked open.
///
/// It lives on the run's first message rather than in a separate list in MessageList: messages are only ever appended,
/// so a run's first index and length never change, and Document::build walks the messages in order and meets the fold
/// exactly where it has to draw it. A side table would need its own lookup and could drift from the messages it points at.
/// Runs are folded only when their turn ends (MessageList::fold_tool_runs), so the turn in progress always shows each call
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fold {
    /// How many messages the run has, counting this one
    pub len: usize,
    /// Opened back up to its individual rows
    pub expanded: bool,
}

impl Message {
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        Message {
            role,
            text: text.into(),
            detail: None,
            expanded: false,
            detail_scroll: 0,
            done: false,
            fold: None,
            local: false,
            about: None,
        }
    }
}

/// Where the message area is scrolled to and which tool rows are open, in terms that hold for the same thread drawn
/// again by another process (ui/restart.rs): local output isn't counted, and lines are relative to their message,
/// so a different width only shifts the view within that message
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    pub scroll: Scroll,
    /// Only the rows that are open
    pub tools: Vec<OpenRow>,
    /// The summaries that are open, counted from the start of the thread
    pub summaries: Vec<usize>,
}

/// What the first visible line is
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scroll {
    /// Following the newest message
    #[default]
    Bottom,
    /// This line of the header above the first message
    Header { line: usize },
    /// This line of the thread's message number `message`
    Message { message: usize, line: usize },
}

/// A tool row that was clicked open
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRow {
    /// Which tool call of the thread, counted from the start
    pub call: usize,
    /// Its own output is shown, scrolled down this far
    pub detail: Option<usize>,
    /// The folded run that starts at this call is open
    pub run: bool,
}

/// Result of the message area handling a mouse event
pub enum MouseResult {
    /// Nothing to do with the message area
    Ignored,
    /// The message area used this event
    Handled,
    /// A selection was finished (mouse released); this is the selected text, for the layer above to copy
    Copy(String),
    /// The row of this sub-agent was clicked
    OpenAgent(u64),
    /// The row under a turn was clicked: `/diff`
    OpenDiff,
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
    /// Where the mouse is, for the row under it
    mouse: Position,
    /// When the next auto-scroll happens. None = no auto-scroll needed now
    next_autoscroll: Option<Instant>,
    /// Whether the press landed on an expandable title; if nothing was selected on release, expand/collapse it
    pressed_toggle: Option<(usize, Toggle)>,
    /// The top position to keep on the next render after expanding/collapsing
    keep_top: Option<u16>,
    /// A summary was just opened: the next render scrolls so that all of it shows, or its beginning
    reveal: Option<usize>,
    /// A restored scroll position, applied on the next render, once there is a layout to find it in
    restore_scroll: Option<Scroll>,
    /// The capy header, drawn above the first message and scrolling away with the conversation
    header: Option<Header>,
    /// It's text to read from the top: what is at the top stays there when the size changes, rather than the bottom
    keeps_top: bool,
    /// The text was brought up to date and scroll_up is right already: don't look for what was at the top
    settled: bool,
}

impl MessageList {
    /// A page of the command palette: one text, shown from its top
    pub fn page(markdown: String) -> Self {
        let mut list = Self {
            keeps_top: true,
            restore_scroll: Some(Scroll::Header { line: 0 }),
            ..Self::default()
        };
        list.messages.push(Message::new(Role::Page, markdown));
        list
    }

    /// A page about a background task, from its top
    pub fn task_page(text: TaskText) -> Self {
        let mut list = Self::page(String::new());
        list.messages[0].role = Role::Task(text);
        list
    }

    /// The page of `/diff`
    pub fn diff_page(diff: Box<Diff>) -> Self {
        let mut list = Self::page(String::new());
        list.messages[0].role = Role::Diff(diff);
        list
    }

    /// The same page with what is known now. The view stays where it is, or at the end if it is scrolled there
    pub fn update_task_page(&mut self, new: TaskText) {
        // The mouse holds on to places in this text
        if self.selecting || self.is_dragging() {
            return;
        }
        let at_end = self.scroll_up == 0 && self.max_scroll() > 0;
        let Some(Role::Task(text)) = self.messages.first_mut().map(|page| &mut page.role) else {
            return;
        };
        // The beginning of a long output is cut, and moves with every line that is added. Who reads in the middle of
        // it would lose their place
        let slides = new.is_cut() && self.scroll_up > 0 && new.running;
        let old = std::mem::replace(text, new);
        if slides {
            text.keep_output_of(old);
        }
        self.layout = None;
        if !at_end {
            self.keep_top = Some(self.top());
        }
        self.settled = self.page_height > 0;
    }

    /// Set what the header shows (a splash frame, the model after /model). Returns whether it changed;
    /// only then is the layout redone
    pub fn set_header(&mut self, header: Header) -> bool {
        if self.header.as_ref() == Some(&header) {
            return false;
        }
        self.header = Some(header);
        self.layout = None;
        true
    }

    /// Every message as text (role, text, detail, state), for tests that compare two message areas
    #[cfg(test)]
    pub fn dump(&self) -> Vec<String> {
        self.messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::Command(_) => "command",
                    Role::Agent(_) => "agent",
                    Role::Notice => "notice",
                    Role::Undo => "undo",
                    Role::Changes(_) => "changes",
                    Role::Diff(_) => "diff",
                    Role::Divider => "divider",
                    Role::NoKey(_) => "no key",
                    Role::Warning => "warning",
                    Role::Error => "error",
                    Role::Task(_) | Role::Page => "page",
                };
                format!(
                    "{role} done={} fold={:?}: {}\n{}",
                    m.done,
                    m.fold,
                    m.text,
                    m.detail.as_deref().unwrap_or("")
                )
            })
            .collect()
    }

    /// Add a message and return its index, so it can be changed later with set_text
    pub fn push(&mut self, role: Role, text: String) -> usize {
        self.messages.push(Message::new(role, text));
        // The content changed, so the layout has to be redone
        self.layout = None;
        // A new message jumps back to the bottom
        self.scroll_up = 0;
        self.messages.len() - 1
    }

    /// What the turn above changed. Whoever reads further up stays there
    pub fn push_changes(&mut self, changes: Changes) {
        let top = (self.scroll_up > 0).then(|| self.top());
        self.push(Role::Changes(changes), String::new());
        self.keep_top = top;
    }

    /// What became of a background task
    pub fn push_notice(&mut self, task: u64, text: String) {
        let index = self.push(Role::Notice, text);
        self.messages[index].about = Some(task);
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Take off the messages from this one on
    pub fn split_off(&mut self, at: usize) -> Vec<Message> {
        self.changed();
        self.messages.split_off(at.min(self.messages.len()))
    }

    pub fn append(&mut self, messages: Vec<Message>) {
        self.changed();
        self.messages.extend(messages);
    }

    /// Whether the thread has messages, not only this screen
    pub fn has_conversation(&self) -> bool {
        self.messages.iter().any(|msg| !msg.local)
    }

    /// Help for a model without a key, above the other messages, or None when it is no use any more. Only while there is
    /// no conversation: it moves the messages. Returns whether it changed
    pub fn set_no_key(&mut self, no_key: Option<NoKey>) -> bool {
        let shown = match self.messages.first().map(|msg| &msg.role) {
            Some(Role::NoKey(shown)) => Some(shown),
            _ => None,
        };
        if shown == no_key.as_ref() {
            return false;
        }
        if shown.is_some() {
            self.messages.remove(0);
        }
        self.changed();
        if let Some(no_key) = no_key {
            let mut msg = Message::new(Role::NoKey(no_key), "");
            msg.local = true;
            self.messages.insert(0, msg);
            // Its beginning, on a screen that is too small for all of it
            self.keep_top = Some(0);
            self.reveal = Some(0);
        }
        true
    }

    /// The lines about undos go with the next turn, and so does the help for the first one
    pub fn drop_undone(&mut self) {
        let before = self.messages.len();
        let stays = |msg: &Message| !matches!(msg.role, Role::Undo | Role::NoKey(_));
        self.messages.retain(stays);
        if self.messages.len() != before {
            self.changed();
        }
    }

    /// Messages went or came back: nothing may point into the old ones
    fn changed(&mut self) {
        self.layout = None;
        self.scroll_up = 0;
        self.selection = None;
        self.selecting = false;
        self.pressed_toggle = None;
        self.next_autoscroll = None;
        self.keep_top = None;
        self.reveal = None;
    }

    /// Add a message that is not part of the thread (see Message::local)
    pub fn push_local(&mut self, role: Role, text: String) {
        let index = self.push(role, text);
        self.messages[index].local = true;
    }

    /// The scroll position and the open tool rows, to restore in another process. Uses the last layout drawn
    pub fn view(&self) -> View {
        let tools = self
            .messages
            .iter()
            .filter(|msg| matches!(msg.role, Role::Tool))
            .enumerate()
            .map(|(call, msg)| OpenRow {
                call,
                detail: msg.expanded.then_some(msg.detail_scroll),
                run: msg.fold.is_some_and(|fold| fold.expanded),
            })
            .filter(|row| row.detail.is_some() || row.run)
            .collect();
        let dividers = self
            .messages
            .iter()
            .filter(|msg| matches!(msg.role, Role::Divider));
        let open = dividers.enumerate().filter(|(_, msg)| msg.expanded);
        View {
            scroll: self.scroll(),
            tools,
            summaries: open.map(|(i, _)| i).collect(),
        }
    }

    fn scroll(&self) -> Scroll {
        let Some((_, doc)) = self.layout.as_ref().filter(|_| self.scroll_up > 0) else {
            return Scroll::Bottom;
        };
        let top = usize::from(self.top());
        let header = doc.header_rows();
        if top < header {
            return Scroll::Header { line: top };
        }
        let Some(line) = doc.lines.get(top) else {
            return Scroll::Bottom;
        };
        // Local output at the top won't be there: start at the next message of the thread instead
        let Some(shown) = (line.msg..self.messages.len()).find(|&i| !self.messages[i].local) else {
            return Scroll::Bottom;
        };
        let line = match doc.rows_of(shown) {
            Some(rows) if shown == line.msg => top - rows.start,
            _ => 0,
        };
        let message = self.messages[..shown].iter().filter(|m| !m.local).count();
        Scroll::Message { message, line }
    }

    /// Put a saved view back, after the thread was replayed. Rows that no longer exist are skipped
    pub fn restore_view(&mut self, view: &View) {
        let mut calls: Vec<&mut Message> = self
            .messages
            .iter_mut()
            .filter(|msg| matches!(msg.role, Role::Tool))
            .collect();
        for row in &view.tools {
            let Some(msg) = calls.get_mut(row.call) else {
                continue;
            };
            if let Some(scroll) = row.detail.filter(|_| msg.detail.is_some()) {
                msg.expanded = true;
                msg.detail_scroll = scroll;
            }
            if row.run
                && let Some(fold) = &mut msg.fold
            {
                fold.expanded = true;
            }
        }
        let dividers = self
            .messages
            .iter_mut()
            .filter(|msg| matches!(msg.role, Role::Divider));
        for (i, msg) in dividers.enumerate() {
            msg.expanded |= view.summaries.contains(&i);
        }
        self.layout = None;
        self.restore_scroll = Some(view.scroll);
    }

    /// The line a saved scroll position means in this layout. None: the bottom
    fn find_scroll(&self, doc: &Document, scroll: Scroll) -> Option<usize> {
        match scroll {
            Scroll::Bottom => None,
            Scroll::Header { line } => Some(line.min(doc.header_rows())),
            Scroll::Message { message, line } => {
                let index = (0..self.messages.len())
                    .filter(|&i| !self.messages[i].local)
                    .nth(message)?;
                let rows = doc.rows_of(index)?;
                Some((rows.start + line).min(rows.end - 1))
            }
        }
    }

    /// Change the text of a message (a tool result came back and goes under its call)
    pub fn set_text(&mut self, index: usize, text: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.text = text;
            self.layout = None;
        }
    }

    /// The row of a command that the user ran themself: its title and state, and what it printed. A new one goes to the
    /// end
    pub fn set_command(&mut self, id: &str, text: String, output: String, done: bool) {
        let mut rows = self.messages.iter().rev();
        let is_it = |msg: &Message| matches!(&msg.role, Role::Command(known) if known == id);
        let index = match rows.position(is_it) {
            Some(from_end) => self.messages.len() - 1 - from_end,
            None => {
                let index = self.push(Role::Command(id.to_string()), String::new());
                let msg = &mut self.messages[index];
                msg.expanded = true;
                // At the end of the output, where the errors are
                msg.detail_scroll = usize::MAX;
                index
            }
        };
        let msg = &mut self.messages[index];
        msg.text = text;
        msg.detail = Some(output).filter(|output| !output.trim().is_empty());
        msg.done = done;
        self.layout = None;
    }

    /// The call in this message started a sub-agent: from now on it is that one's row
    pub fn set_agent(&mut self, index: usize, id: u64, title: &str) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.role = Role::Agent(id);
            msg.text = title.to_string();
            self.layout = None;
        }
    }

    /// Bring a sub-agent's row up to date. Returns whether it changed
    pub fn update_agent(&mut self, id: u64, title: &str, state: &str) -> bool {
        let mut rows = self.messages.iter_mut().rev();
        let Some(msg) = rows.find(|msg| matches!(msg.role, Role::Agent(agent) if agent == id))
        else {
            return false;
        };
        let text = format!("{title}\n{state}");
        if msg.text == text {
            return false;
        }
        msg.text = text;
        self.layout = None;
        true
    }

    /// Give a message expandable detail
    pub fn set_detail(&mut self, index: usize, detail: String) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.detail = Some(detail);
            self.layout = None;
        }
    }

    /// A tool call got its final status: draw it as finished from now on
    pub fn finish(&mut self, index: usize) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.done = true;
            self.layout = None;
        }
    }

    /// A turn ended: fold every run of two or more consecutive tool calls that isn't folded yet into one summary line.
    /// Runs from earlier turns already have their fold and keep its open/closed state; a turn always starts with a user
    /// message, so an old run can't grow. A single call isn't folded: a summary line would save nothing
    pub fn fold_tool_runs(&mut self) {
        let mut i = 0;
        while i < self.messages.len() {
            let len = self.messages[i..]
                .iter()
                .take_while(|m| matches!(m.role, Role::Tool))
                .count();
            if len >= 2 && self.messages[i].fold.is_none() {
                self.messages[i].fold = Some(Fold {
                    len,
                    expanded: false,
                });
                self.layout = None;
            }
            i += len.max(1);
        }
    }

    /// Expand or collapse a message's detail, or a folded run of tool calls. The clicked line stays put on screen:
    /// scroll_up counts from the bottom, so content below growing or shrinking would move everything above it; remember the current top,
    /// and convert back on the next render, once the layout is done and the new total is known
    fn toggle(&mut self, index: usize, what: Toggle) {
        let Some(msg) = self.messages.get_mut(index) else {
            return;
        };
        match what {
            Toggle::Detail => msg.expanded = !msg.expanded,
            Toggle::Fold => match &mut msg.fold {
                Some(fold) => fold.expanded = !fold.expanded,
                None => return,
            },
            Toggle::Page => return,
        }
        // After a compaction the line is the last thing on screen, and the summary would open below the edge
        let opened = matches!(msg.role, Role::Divider) && msg.expanded;
        self.reveal = opened.then_some(index);
        self.layout = None;
        self.keep_top = Some(self.top());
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

    /// Whether this screen position is a title (or a run's summary line) that can be expanded/collapsed;
    /// if so, return the message index and what clicking it toggles
    fn toggle_at(&self, pos: Position) -> Option<(usize, Toggle)> {
        let line = self.line_at(pos)?;
        Some((line.msg, line.toggle?))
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
        self.mouse = Position::new(mouse.column, mouse.row);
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
                        if let Some((index, what)) = pressed.filter(|&p| released == Some(p)) {
                            match self.messages[index].role {
                                Role::Agent(id) => return MouseResult::OpenAgent(id),
                                Role::Changes(_) => return MouseResult::OpenDiff,
                                _ => {}
                            }
                            self.toggle(index, what);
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

    /// Whether text is being selected with the mouse button down
    pub fn is_selecting(&self) -> bool {
        self.selecting
    }

    /// Whether the mouse is over the text
    pub fn on_text(&self, pos: Position) -> bool {
        self.text_area.contains(pos)
    }

    /// It isn't on screen any more: nothing for the mouse to hit, and a drag that was going on is over
    pub fn hide(&mut self) {
        self.text_area = Rect::default();
        self.scrollbar = MessageScrollbar::default();
        self.selection = None;
        self.selecting = false;
        self.next_autoscroll = None;
    }

    /// How many rows all of it takes in an area of this width
    pub fn rows(&self, width: u16) -> u16 {
        // What render leaves for the text: without the scrollbar and a cell on each side
        let width = width.saturating_sub(3);
        let rows = match &self.layout {
            Some((same, doc)) if *same == width => doc.lines.len(),
            _ => Document::build(&self.messages, width).lines.len(),
        };
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    /// How far down it is scrolled. None when all of it fits
    pub fn percent(&self) -> Option<u32> {
        let max = u32::from(self.max_scroll());
        (max > 0).then(|| u32::from(self.top()) * 100 / max)
    }

    /// The first text at or below the top of the screen
    fn top_text(&self) -> Option<TextPos> {
        let (_, doc) = self.layout.as_ref()?;
        let lines = doc.lines.iter().skip(usize::from(self.top()));
        lines.filter_map(VisualLine::text_start).next()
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
        // The header is laid out for the whole width, scrollbar column included (see VisualLine::bleed)
        let full = area;
        // The rightmost column is for the scrollbar. Kept even without a scrollbar, so text doesn't re-wrap and jump when one appears
        let [text_area, scrollbar_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        // 1 cell on each side, roughly lined up with the text in the input box
        let area = text_area.inner(Margin::new(1, 0));
        self.text_area = area;
        // Only a new width moves the lines. Otherwise the top stays, also when it's an empty line
        let rewraps = |(width, _): &(u16, Document)| *width != area.width;
        let anchor = (self.keeps_top && self.page_height > 0 && !std::mem::take(&mut self.settled))
            .then(|| {
                let text = self.layout.as_ref().is_some_and(rewraps);
                (self.top(), text.then(|| self.top_text()).flatten())
            });

        // Width changed (or never laid out): redo the layout
        // The text width follows from the full width, so it's enough as the cache key for the header too
        if self.layout.as_ref().is_none_or(|(w, _)| *w != area.width) {
            let mut doc = Document::build(&self.messages, area.width);
            if let Some(header) = &self.header {
                doc.prepend_header(header.lines(full.width));
            }
            self.layout = Some((area.width, doc));
        }
        let Some((_, doc)) = &self.layout else {
            return;
        };

        // Width and height are only known now: record them, then fix a scroll_up that went too far
        self.total_lines = doc.lines.len() as u16;
        self.page_height = area.height;
        if let Some((top, text)) = anchor {
            // The line that has this text now; the very top stays the very top
            let line = text.filter(|_| top > 0).and_then(|text| {
                let starts = |line: &VisualLine| line.text_start().is_some_and(|at| at <= text);
                doc.lines.iter().rposition(starts)
            });
            self.keep_top = Some(line.map_or(top, |line| line as u16));
        }
        if let Some(top) = self.keep_top.take() {
            self.scroll_up = self.max_scroll().saturating_sub(top);
        }
        if let Some(index) = self.reveal.take()
            && let Some(rows) = doc.rows_of(index)
        {
            // The empty line after it doesn't have to show
            let end = (rows.end - 1).saturating_sub(area.height.into());
            let top = usize::from(self.top()).max(end.min(rows.start)) as u16;
            self.scroll_up = self.max_scroll().saturating_sub(top);
        }
        if let Some(scroll) = self.restore_scroll.take() {
            let top = self
                .find_scroll(doc, scroll)
                .map_or(self.max_scroll(), |line| line as u16);
            self.scroll_up = self.max_scroll().saturating_sub(top);
        }
        self.scroll_up = self.scroll_up.min(self.max_scroll());
        let top = self.top();

        let hovered = match self.selecting {
            true => None,
            false => self.toggle_at(self.mouse),
        };
        // Draw line by line starting at line top; set_line clips whatever is wider than the area.
        // The selected part gets its highlight in to_line
        for (y, line) in (area.y..area.bottom()).zip(doc.lines.iter().skip(usize::from(top))) {
            let selected = self.selection.as_ref().and_then(|s| s.range_in(line.msg));
            let (x, width) = if line.bleed {
                (full.x, full.width)
            } else {
                (area.x, area.width)
            };
            let mut shown = line.to_line(selected);
            // A click opens its page
            if line.toggle == Some(Toggle::Page) && hovered == Some((line.msg, Toggle::Page)) {
                for span in &mut shown.spans {
                    if span.style == layout::AGENT_TITLE || span.content == changes::OPENS {
                        span.style = span.style.underlined();
                    }
                }
            }
            buf.set_line(x, y, &shown, width);
        }

        self.scrollbar
            .render(scrollbar_area, buf, self.total_lines, top, self.page_height);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::ERROR;

    fn lines(list: &MessageList) -> Vec<String> {
        layout::tests::text(&Document::build(&list.messages, 60))
    }

    /// A user message, then a turn with three tool calls (one still running) and nothing else yet
    fn running_turn() -> MessageList {
        let mut list = MessageList::default();
        list.push(Role::User, "tidy up".to_string());
        for (text, detail) in [
            ("bash  ls -la\n9 lines", Some("a\nb")),
            ("read_file  src/main.rs\n120 lines", Some("1\tfn main() {}")),
            ("bash  cargo test\nrunning…", None),
        ] {
            let i = list.push(Role::Tool, text.to_string());
            if let Some(detail) = detail {
                list.set_detail(i, detail.to_string());
                list.finish(i);
            }
        }
        list
    }

    /// The same turn after the last call came back and the model answered
    fn finished_turn() -> MessageList {
        let mut list = running_turn();
        list.set_text(3, "bash  cargo test\n4 lines".to_string());
        list.set_detail(3, "ok".to_string());
        list.finish(3);
        list.push(Role::Assistant, "All tidy.".to_string());
        list
    }

    /// The message area on 8 rows, as text
    fn draw_at(list: &mut MessageList, width: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, 8);
        let mut buf = Buffer::empty(area);
        list.render(area, &mut buf);
        (0..area.height)
            // Not the scrollbar in the last column: it depends on everything else in the list
            .map(|y| (0..width - 1).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn a_view_round_trips_without_the_local_output() {
        let long = |i: usize| format!("message {i}: {}", "words and ".repeat(12));
        let thread = |list: &mut MessageList| {
            for i in 0..3 {
                list.push(Role::User, long(i));
            }
            let start = running_turn();
            list.messages.extend(start.messages);
            list.fold_tool_runs();
            for i in 3..8 {
                list.push(Role::User, long(i));
            }
        };
        let mut old = MessageList::default();
        old.push_local(Role::Assistant, "⚠ a startup warning".into());
        thread(&mut old);
        old.push_local(Role::User, "/config".into());
        old.push_local(Role::Assistant, "a\n\nlong\n\nlist".into());
        // Tool calls 0..3 are messages 5..8 here
        old.messages[5].fold.as_mut().unwrap().expanded = true;
        old.messages[6].expanded = true;
        old.messages[6].detail_scroll = 1;

        // The bottom is the bottom, whatever is there
        draw_at(&mut old, 40);
        assert_eq!(old.view().scroll, Scroll::Bottom);

        // Every position that starts inside the thread looks the same after the round trip
        let mut compared = 0;
        for up in 1..60 {
            old.scroll_up = up;
            let before = draw_at(&mut old, 40);
            let view = old.view();
            let json = serde_json::to_string(&view).unwrap();
            let mut new = MessageList::default();
            thread(&mut new);
            new.restore_view(&serde_json::from_str(&json).unwrap());
            let after = draw_at(&mut new, 40);
            // Starting inside the warning, the new list starts at the message after it
            let (_, doc) = old.layout.as_ref().unwrap();
            let in_warning = usize::from(old.top()) < doc.rows_of(0).unwrap().end;
            let local = in_warning
                || before.iter().any(|row| {
                    ["warning", "/config", "long", "list", " a "]
                        .iter()
                        .any(|t| row.contains(t))
                });
            if !local && new.scroll_up > 0 {
                assert_eq!(after, before, "{up}");
                compared += 1;
            }
            assert_eq!(new.view().tools, view.tools);
        }
        assert!(compared > 20, "{compared}");
        assert_eq!(
            old.view().tools,
            [
                OpenRow {
                    call: 0,
                    detail: None,
                    run: true
                },
                OpenRow {
                    call: 1,
                    detail: Some(1),
                    run: false
                }
            ]
        );
        // At another width the same message is still at the top
        old.scroll_up = 25;
        draw_at(&mut old, 40);
        let Scroll::Message { message, .. } = old.view().scroll else {
            panic!()
        };
        let mut new = MessageList::default();
        thread(&mut new);
        new.restore_view(&old.view());
        draw_at(&mut new, 60);
        assert!(matches!(new.view().scroll, Scroll::Message { message: m, .. } if m == message));
        // A view of some other thread: no panic
        let mut empty = MessageList::default();
        empty.restore_view(&old.view());
        draw_at(&mut empty, 40);
        assert_eq!(empty.view(), View::default());
    }

    #[test]
    fn running_turn_is_not_folded() {
        let list = running_turn();
        let shown = lines(&list);
        println!("running turn:\n{}\n", shown.join("\n"));
        assert_eq!(
            shown,
            [
                "▎ tidy up",
                "",
                "▸ bash  ls -la  · 9 lines",
                "",
                "▸ read_file  src/main.rs  · 120 lines",
                "",
                "◆ bash  cargo test  · running…",
                "",
            ]
        );
    }

    #[test]
    fn finished_run_folds_and_expands() {
        let mut list = finished_turn();
        list.fold_tool_runs();
        let shown = lines(&list);
        println!("finished (folded):\n{}\n", shown.join("\n"));
        assert_eq!(
            shown,
            [
                "▎ tidy up",
                "",
                "▸ 3 tool calls · bash ×2, read_file",
                "",
                "● All tidy.",
                "",
            ]
        );
        let doc = Document::build(&list.messages, 60);
        assert_eq!(doc.lines[2].toggle, Some(Toggle::Fold));
        // Hidden rows have no copyable text; the summary is the first call's text
        assert_eq!(doc.texts[1], "3 tool calls · bash ×2, read_file");
        assert_eq!((doc.texts[2].as_str(), doc.texts[3].as_str()), ("", ""));

        // Click the summary: the three rows come back indented under it, each still expandable on its own
        list.toggle(1, Toggle::Fold);
        let shown = lines(&list);
        println!("folded run expanded:\n{}\n", shown.join("\n"));
        assert_eq!(
            shown,
            [
                "▎ tidy up",
                "",
                "▾ 3 tool calls · bash ×2, read_file",
                "",
                "  ▸ bash  ls -la  · 9 lines",
                "",
                "  ▸ read_file  src/main.rs  · 120 lines",
                "",
                "  ▸ bash  cargo test  · 4 lines",
                "",
                "● All tidy.",
                "",
            ]
        );
        let doc = Document::build(&list.messages, 60);
        let toggles: Vec<_> = [2, 4, 6, 8]
            .iter()
            .map(|&i| (doc.lines[i].msg, doc.lines[i].toggle))
            .collect();
        assert_eq!(
            toggles,
            [
                (1, Some(Toggle::Fold)),
                (1, Some(Toggle::Detail)),
                (2, Some(Toggle::Detail)),
                (3, Some(Toggle::Detail)),
            ]
        );
        // The indented marker is decoration: the copy holds the summary, then the first call's title
        assert_eq!(
            doc.texts[1],
            "3 tool calls · bash ×2, read_file\nbash  ls -la  · 9 lines"
        );

        // Open one call's detail: group → call → output are three indent levels
        list.toggle(2, Toggle::Detail);
        let shown = lines(&list);
        println!(
            "folded run expanded, read_file detail open:\n{}\n",
            shown.join("\n")
        );
        assert_eq!(
            shown[2..10],
            [
                "▾ 3 tool calls · bash ×2, read_file",
                "",
                "  ▸ bash  ls -la  · 9 lines",
                "",
                "  ▾ read_file  src/main.rs  · 120 lines",
                "      └ 1  fn main() {}",
                "",
                "  ▸ bash  cargo test  · 4 lines",
            ]
        );
        // The first row shares its message with the summary line; expanding it still opens its own detail
        list.toggle(2, Toggle::Detail);
        list.toggle(1, Toggle::Detail);
        assert_eq!(lines(&list)[5], "      └ a");

        // Click the summary again: folded back up
        list.toggle(1, Toggle::Fold);
        assert_eq!(lines(&list)[2], "▸ 3 tool calls · bash ×2, read_file");
    }

    #[test]
    fn earlier_runs_stay_folded() {
        let mut list = finished_turn();
        list.fold_tool_runs();
        list.toggle(1, Toggle::Fold);
        // The next turn: its own run folds at its end, the first keeps the state the user left it in
        list.push(Role::User, "again".to_string());
        for _ in 0..2 {
            let i = list.push(Role::Tool, "ls  .\n2 entries".to_string());
            list.finish(i);
        }
        list.fold_tool_runs();
        assert_eq!(
            list.messages[1].fold,
            Some(Fold {
                len: 3,
                expanded: true
            })
        );
        assert_eq!(
            list.messages[6].fold,
            Some(Fold {
                len: 2,
                expanded: false
            })
        );
    }

    #[test]
    fn single_call_is_not_folded() {
        let mut list = MessageList::default();
        list.push(Role::User, "look".to_string());
        let i = list.push(Role::Tool, "ls  .\n2 entries".to_string());
        list.finish(i);
        list.push(Role::Assistant, "Two files.".to_string());
        list.fold_tool_runs();
        assert!(list.messages[i].fold.is_none());
        assert_eq!(lines(&list)[2], "◆ ls  .  · 2 entries");
    }

    #[test]
    fn failed_calls_are_counted() {
        let mut list = MessageList::default();
        list.push(Role::User, "build".to_string());
        for text in [
            "bash  cargo build\n✗ exit status 101",
            "read_file  src/lib.rs\n40 lines",
        ] {
            let i = list.push(Role::Tool, text.to_string());
            list.finish(i);
        }
        list.push(Role::Assistant, "It failed.".to_string());
        list.fold_tool_runs();
        let shown = lines(&list);
        println!("run with a failed call:\n{}\n", shown.join("\n"));
        assert_eq!(shown[2], "▸ 2 tool calls · bash, read_file · 1 failed");
        let doc = Document::build(&list.messages, 60);
        let failed = doc.lines[2].pieces.last().unwrap();
        assert_eq!(
            (failed.text.as_str(), failed.style.fg),
            ("1 failed", Some(ERROR))
        );
        list.toggle(1, Toggle::Fold);
        let shown = lines(&list);
        println!("run with a failed call, expanded:\n{}\n", shown.join("\n"));
        assert_eq!(shown[4], "  ◆ bash  cargo build  · ✗ exit status 101");
    }

    fn draw(list: &mut MessageList, height: u16) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, height));
        list.render(buf.area, &mut buf);
        (0..height)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        }
    }

    #[test]
    fn header_scrolls_away_and_is_not_copyable() {
        let mut list = MessageList::default();
        let header = Header {
            model: "claude-opus-5-5".to_string(),
            dir: "~/p".to_string(),
            thread: None,
            frame: crate::ui::header::LAST_FRAME,
        };
        assert!(list.set_header(header.clone()));
        assert!(!list.set_header(header));
        list.push(Role::User, "hi".to_string());
        let rows = draw(&mut list, 30);
        // The header comes first, across the full width; then an empty line, then the conversation
        assert!(rows[1].starts_with("              ╭─╮         capy  v0.1.0"));
        assert!(rows[4].starts_with("┄╌─╯"));
        assert_eq!(rows[7].trim_end(), " ▎ hi");

        // Drag from inside the drawing down past the message: only the message's text is copied
        list.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 2));
        list.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 70, 7));
        match list.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 70, 7)) {
            MouseResult::Copy(text) => assert_eq!(text, "hi"),
            _ => panic!("expected a copy"),
        }

        // A long conversation pushes the header off the top; scrolling back up brings it back
        for i in 0..30 {
            list.push(Role::User, format!("message {i}"));
        }
        let rows = draw(&mut list, 20);
        assert!(!rows.iter().any(|row| row.contains("capy")));
        list.scroll_up_by(1000);
        assert!(draw(&mut list, 20)[1].contains("capy  v0.1.0"));
    }
}
