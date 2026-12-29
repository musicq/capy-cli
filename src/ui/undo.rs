//! `/undo` and `/redo` on the screen (docs/design/undo.md, section 7).
//!
//! `/undo` asks the session what taking back the last message would do, and shows that in a panel in place of the input
//! box. Enter does it. The turns then go from the message area, a line says what happened, and the message is in the
//! input box again. All of it is kept until the next message, for `/redo`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::input::{Draft, Submission};
use super::messages::{self, Message, Role};
use super::theme::{ACCENT, TOOL_DIM, WARNING};
use super::toast::ToastKind;
use super::user_command::WAIT_FOR_COMMAND;
use super::{App, Sent};
use crate::attachment::Attachment;
use crate::session::{
    self, Command, CommandResult, ErrorCode, How, ImageIn, Response, UndoPreview,
};
use crate::skills::truncate_description;
use crate::thread::journal::Did;

/// A list that takes longer than this gets a panel that says so. The tests wait for it, however busy the machine is
const QUIET: Duration = Duration::from_millis(if cfg!(test) { 20_000 } else { 200 });
/// The Enter that sent `/undo` must not answer the question too
const SETTLE: Duration = Duration::from_millis(300);
/// The panel lists this many files at a time
const MAX_FILES: usize = 12;
/// `goes away ` and the like
const KIND_WIDTH: usize = 11;

const OLD_CANT_UNDO: &str = "This thread's background process is an older capy that can't undo. It switches to this \
                             version when it is idle";
const NOT_CHECKED: &str = "Not checked: ignored folders, other folders, databases, the network";

/// What the screen knows for `/undo` and `/redo`
#[derive(Default)]
pub struct UndoView {
    /// Each turn on the screen, and which message it begins with
    turns: Vec<(u64, usize)>,
    /// The turn each task was started in
    tasks: HashMap<u64, u64>,
    /// What was taken back since the last turn
    cuts: Vec<Cut>,
    pub panel: Option<Panel>,
}

/// Turns that were taken off the screen
struct Cut {
    /// The seq of its `turns_undone`
    seq: Option<u64>,
    at: usize,
    messages: Vec<Message>,
    turns: Vec<(u64, usize)>,
    /// Where what came after begins
    end: usize,
    put: Option<Put>,
}

/// The message that went back into the input box
struct Put {
    /// What was there without it
    below: Draft,
    /// What was there right before, which may have been the message of the undo before this one
    before: Draft,
    after: Draft,
}

impl UndoView {
    pub fn turn_started(&mut self, turn: u64, messages: &mut messages::MessageList) {
        // `/redo` can't put anything back any more
        self.cuts.clear();
        messages.drop_undone();
        self.turns.push((turn, messages.len()));
        self.panel = None;
    }

    pub fn task_started(&mut self, task: u64) {
        if let Some((turn, _)) = self.turns.last() {
            self.tasks.insert(task, *turn);
        }
    }

    pub fn undone(
        &mut self,
        seq: Option<u64>,
        turn: u64,
        line: String,
        messages: &mut messages::MessageList,
    ) {
        self.panel = None;
        let first = self.turns.iter().position(|(of, _)| *of >= turn);
        let first = first.unwrap_or(self.turns.len());
        let at = self.turns.get(first).map_or(messages.len(), |(_, at)| *at);
        let turns = self.turns.split_off(first);
        let gone = messages.split_off(at);
        // What became of a task from before, and what the user ran themself
        for message in &gone {
            let before = |task: u64| self.tasks.get(&task).is_none_or(|of| *of < turn);
            let is_users = matches!(message.role, Role::Command(_));
            if is_users || message.about.is_some_and(before) {
                messages.append(vec![message.clone()]);
            }
        }
        messages.push(Role::Undo, line);
        self.cuts.push(Cut {
            seq,
            at,
            messages: gone,
            turns,
            end: messages.len(),
            put: None,
        });
    }

    /// The turns are back. Gives back what the undo put into the input box
    fn redone(
        &mut self,
        undone: u64,
        line: String,
        messages: &mut messages::MessageList,
    ) -> Option<Put> {
        self.panel = None;
        let cut = self.cuts.pop_if(|cut| cut.seq == Some(undone))?;
        let since = messages.split_off(cut.end);
        messages.split_off(cut.at);
        // One line of these is enough
        let is_old = |message: &Message| {
            matches!(message.role, Role::Undo) && message.text.starts_with(PUT_BACK)
        };
        for mut some in [cut.messages, since] {
            some.retain(|message| !is_old(message));
            messages.append(some);
        }
        messages.push(Role::Undo, line);
        self.turns.extend(cut.turns);
        cut.put
    }
}

/// `↩ Took back "…" · 2 files back, 1 gone, 1 stays · /redo`, and below it why each file stays
pub fn undone_line(shown: &str, did: &Did) -> String {
    let mut counts = Vec::new();
    if did.back > 0 {
        counts.push(format!("{} back", files(did.back)));
    }
    if did.gone > 0 {
        let gone = match did.back {
            0 => files(did.gone),
            _ => did.gone.to_string(),
        };
        counts.push(format!("{gone} gone"));
    }
    if !did.stays.is_empty() {
        let n = did.stays.len();
        let stays = if n == 1 { "stays" } else { "stay" };
        let what = match counts.is_empty() {
            true => files(n),
            false => n.to_string(),
        };
        counts.push(format!("{what} {stays}"));
    }
    let counts = match counts.is_empty() {
        true => String::new(),
        false => format!("{} · ", counts.join(", ")),
    };
    let first = format!("↩ Took back {} · {counts}/redo", quoted(shown));
    with_stays(first, did)
}

const PUT_BACK: &str = "↪ Put back";

/// `↪ Put back "…" · 3 files`
pub fn redone_line(shown: &str, did: &Did) -> String {
    let first = match did.back + did.gone {
        0 => format!("{PUT_BACK} {}", quoted(shown)),
        n => format!("{PUT_BACK} {} · {}", quoted(shown), files(n)),
    };
    with_stays(first, did)
}

fn with_stays(first: String, did: &Did) -> String {
    let stays = did.stays.iter().take(MAX_FILES);
    let stays = stays.map(|file| format!("{} stays, {}", file.path, file.why));
    let mut lines: Vec<String> = [first].into_iter().chain(stays).collect();
    if did.stays.len() > MAX_FILES {
        lines.push(format!("and {} more", did.stays.len() - MAX_FILES));
    }
    lines.join("\n")
}

fn files(n: usize) -> String {
    match n {
        1 => "1 file".into(),
        n => format!("{n} files"),
    }
}

/// A message without text has only images
fn quoted(shown: &str) -> String {
    match shown {
        "" => "your last message".into(),
        shown => format!("\"{shown}\""),
    }
}

/// The question
pub struct Panel {
    state: PanelState,
    /// The first file listed
    first: usize,
    /// How many are listed, as drawn last time
    listed: usize,
    area: Rect,
    /// The two answers on the border
    yes: Rect,
    no: Rect,
}

enum PanelState {
    /// The session is looking what changed
    Looking,
    Asking {
        preview: Box<UndoPreview>,
        since: Instant,
        /// This is another list than the one that was answered
        again: bool,
        /// It was answered with yes
        doing: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    TakeBack,
    Leave,
}

impl Panel {
    fn new(state: PanelState) -> Self {
        Self {
            state,
            first: 0,
            listed: MAX_FILES,
            area: Rect::ZERO,
            yes: Rect::ZERO,
            no: Rect::ZERO,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Answer> {
        if self.is_doing() {
            return None;
        }
        match key.code {
            KeyCode::Esc => return Some(Answer::Leave),
            KeyCode::Enter if self.is_settled() => return Some(Answer::TakeBack),
            KeyCode::PageUp => self.first = self.first.saturating_sub(self.listed),
            KeyCode::PageDown => self.first += self.listed,
            KeyCode::Up => self.first = self.first.saturating_sub(1),
            KeyCode::Down => self.first += 1,
            _ => {}
        }
        None
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Answer> {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            _ if self.is_doing() => None,
            MouseEventKind::Down(MouseButton::Left) if self.yes.contains(pos) => {
                self.is_settled().then_some(Answer::TakeBack)
            }
            MouseEventKind::Down(MouseButton::Left) if self.no.contains(pos) => Some(Answer::Leave),
            _ => None,
        }
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn on_answer(&self, pos: Position) -> bool {
        self.yes.contains(pos) || self.no.contains(pos)
    }

    fn is_doing(&self) -> bool {
        matches!(self.state, PanelState::Asking { doing: true, .. })
    }

    /// Whether the list has been there long enough to be answered
    fn is_settled(&self) -> bool {
        matches!(&self.state, PanelState::Asking { since, .. } if since.elapsed() >= SETTLE)
    }

    #[cfg(test)]
    pub fn settle(&mut self) {
        if let PanelState::Asking { since, .. } = &mut self.state {
            *since -= SETTLE;
        }
    }

    /// As if the list had come just now
    #[cfg(test)]
    pub fn unsettle(&mut self) {
        if let PanelState::Asking { since, .. } = &mut self.state {
            *since = Instant::now();
        }
    }

    pub fn height(&mut self, width: u16, max: u16) -> u16 {
        // Borders, and a cell of space on each side
        let lines = self.lines(width.saturating_sub(4).into(), max.saturating_sub(2).into());
        lines.len() as u16 + 2
    }

    /// What the panel says, in at most `rows` rows as far as the list of files can make room
    fn lines(&mut self, width: usize, rows: usize) -> Vec<Line<'static>> {
        let PanelState::Asking { preview, again, .. } = &self.state else {
            return vec![Line::raw("Looking at what changed…")];
        };
        let dim = Style::new().fg(TOOL_DIM);
        let mut head = Vec::new();
        if *again {
            let text = "Something changed in the meantime. This is the new list";
            head.extend(wrapped(text, width, "", Style::new().fg(WARNING)));
        }
        let what = " and what came after it";
        let shown = match preview.shown.is_empty() {
            true => "Your last message".to_string(),
            false => {
                let room = width.saturating_sub(4 + what.width()).max(8);
                quoted(&truncate_description(&preview.shown, room))
            }
        };
        head.push(Line::from(vec![
            Span::styled("◆ ", Style::new().fg(ACCENT)),
            Span::raw(format!("{shown}{what}")),
        ]));
        head.push(Line::default());

        // As a whole if there is room for some files too, else cut to a line each
        let files = file_rows(preview);
        let nothing =
            files.is_empty() && preview.ignored.is_empty() && preview.unrecorded.is_none();
        let some = match files.len() {
            0 => usize::from(nothing),
            // And a row for how many more there are
            n => n.min(3) + usize::from(n > 3),
        };
        // A blank line after the files, unless the tail begins with one
        let gap_before = |tail: &[Line]| {
            usize::from(!files.is_empty() && !tail.is_empty() && tail[0].width() > 0)
        };
        let mut tail = tail_lines(preview, width, true);
        let some = some + gap_before(&tail);
        if head.len() + some + tail.len() > rows {
            tail = tail_lines(preview, width, false);
            let room = rows
                .saturating_sub(head.len() + files.len().min(1) + 2)
                .max(1);
            if tail.len() > room {
                // Tasks that will be stopped are the first of them
                tail.truncate(room - 1);
                tail.push(Line::styled("  … make the window higher for more", dim));
            }
        }

        let mut list = Vec::new();
        if nothing {
            list.push(Line::raw("  No files changed"));
        }
        // As many as there is room for
        // Two files, or one and how many more there are
        let least = head.len() + files.len().min(2) + tail.len();
        let gap = gap_before(&tail).min(rows.saturating_sub(least));
        let room = rows.saturating_sub(head.len() + tail.len() + gap);
        self.listed = match files.len() {
            n if n <= MAX_FILES && n <= room => n.max(1),
            // A row for how many more there are
            _ => room.saturating_sub(1).clamp(1, MAX_FILES),
        };
        self.first = self.first.min(files.len().saturating_sub(self.listed));
        let end = (self.first + self.listed).min(files.len());
        list.extend(rows_of(&files[self.first..end], width));
        let more = files.len() - end;
        if more > 0 {
            list.push(Line::styled(format!("  and {more} more"), dim));
        } else if self.first > 0 {
            list.push(Line::styled(format!("  {} before these", self.first), dim));
        }
        if gap > 0 {
            list.push(Line::default());
        }
        [head, list, tail].concat()
    }

    fn keys(&self, width: usize) -> Vec<(&'static str, Option<Answer>)> {
        let PanelState::Asking { preview, doing, .. } = &self.state else {
            return vec![("Esc leave", Some(Answer::Leave))];
        };
        if *doing {
            return vec![("Taking it back…", None)];
        }
        let yes = match preview.tasks.is_empty() {
            true => "Enter take back",
            false => "Enter stop and take back",
        };
        let mut keys = vec![
            (yes, Some(Answer::TakeBack)),
            ("Esc leave", Some(Answer::Leave)),
        ];
        let files = preview.files.len() + preview.stays.len();
        if files > self.listed {
            keys.insert(1, ("PgUp PgDn scroll", None));
        }
        let used: usize = keys.iter().map(|(key, _)| key.width() + 3).sum();
        if used + 3 > width && keys.len() > 2 {
            keys.remove(1);
        }
        keys
    }
}

/// What is said below the files
fn tail_lines(preview: &UndoPreview, width: usize, whole: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut add = |text: &str, color| {
        let style = Style::new().fg(color);
        if whole {
            lines.extend(wrapped(text, width, "  ", style));
        } else {
            let text = truncate_description(text, width.saturating_sub(2));
            lines.push(Line::styled(format!("  {text}"), style));
        }
    };
    for line in warnings(preview) {
        add(&line, WARNING);
    }
    if preview.unchecked {
        add(NOT_CHECKED, TOOL_DIM);
        let last = lines
            .iter()
            .rposition(|line| line.style.fg == Some(WARNING));
        lines.insert(last.map_or(0, |last| last + 1), Line::default());
    }
    lines
}

/// Everything besides files that will change or can't be taken back
fn warnings(preview: &UndoPreview) -> Vec<String> {
    let mut lines = Vec::new();
    for task in &preview.tasks {
        let what = if task.agent { "agent" } else { "task" };
        lines.push(format!("Stops {what} {}   {}", task.id, task.command));
    }
    for command in &preview.commands {
        lines.push(format!("Can't be taken back: `{command}`"));
    }
    match &preview.commits[..] {
        [] => {}
        [commit] => lines.push(format!(
            "1 commit stays: {} \"{}\"",
            commit.id, commit.title
        )),
        commits => {
            let ids: Vec<&str> = commits.iter().map(|c| c.id.as_str()).take(6).collect();
            let more = if commits.len() > 6 { ", …" } else { "" };
            lines.push(format!(
                "{} commits stay: {}{more}",
                commits.len(),
                ids.join(", ")
            ));
        }
    }
    if let Some((from, to)) = &preview.branch {
        lines.push(match from == to {
            true => format!("capy moved {from} to another commit. That stays"),
            false => format!("capy switched from {from} to {to}. That stays"),
        });
    }
    for file in preview.ignored.iter().take(MAX_FILES) {
        lines.push(format!(
            "{} changed while `{}` ran. capy has no copy of it",
            file.path, file.ran
        ));
    }
    if preview.ignored.len() > MAX_FILES {
        let more = preview.ignored.len() - MAX_FILES;
        lines.push(format!("and {more} more that git ignores"));
    }
    if let Some(unrecorded) = &preview.unrecorded {
        let (commands, they) = match unrecorded.count {
            1 => ("1 command".to_string(), "it"),
            n => (format!("{n} commands"), "they"),
        };
        lines.push(format!(
            "{commands} ran, and what {they} changed stays: {}",
            unrecorded.why
        ));
    }
    lines
}

struct FileRow {
    kind: &'static str,
    path: String,
    why: String,
    stays: bool,
}

fn file_rows(preview: &UndoPreview) -> Vec<FileRow> {
    let mut rows: Vec<FileRow> = preview
        .stays
        .iter()
        .map(|file| FileRow {
            kind: "stays",
            path: file.path.clone(),
            why: file.why.clone(),
            stays: true,
        })
        .collect();
    for wanted in [How::Gone, How::Back, How::Returns] {
        for file in preview.files.iter().filter(|file| file.how == wanted) {
            let ran = |what: &str| {
                let ran = file.ran.as_ref();
                ran.map(|ran| format!("{what} while `{ran}` ran"))
            };
            let (kind, why) = match file.how {
                How::Gone => ("goes away", ran("made").or(Some("new".into()))),
                How::Back => ("goes back", ran("changed")),
                How::Returns => ("comes back", ran("deleted").or(Some("deleted".into()))),
            };
            rows.push(FileRow {
                kind,
                path: file.path.clone(),
                why: why.unwrap_or_default(),
                stays: false,
            });
        }
    }
    rows
}

/// In columns. A long name is cut in the middle, but the reason goes first
fn rows_of(files: &[FileRow], width: usize) -> Vec<Line<'static>> {
    let room = width.saturating_sub(2 + KIND_WIDTH);
    let longest = files.iter().map(|file| file.path.width()).max();
    let names = longest.unwrap_or(0).min(room);
    let row = |file: &FileRow| {
        let kind = match file.stays {
            true => Style::new().fg(WARNING),
            false => Style::new(),
        };
        let name = cut_middle(&file.path, names);
        let pad = " ".repeat(names - name.width());
        let left = room.saturating_sub(names + 2);
        let why = truncate_description(&file.why, left);
        Line::from(vec![
            Span::styled(format!("  {:KIND_WIDTH$}", file.kind), kind),
            Span::raw(name),
            Span::raw(format!("{pad}  ")),
            Span::styled(why, Style::new().fg(TOOL_DIM)),
        ])
    };
    files.iter().map(row).collect()
}

/// `src/very/long/name.rs` as `src/ve…name.rs`
fn cut_middle(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let Some(room) = width.checked_sub(1) else {
        return String::new();
    };
    // The end says more
    let take = |chars: &mut dyn Iterator<Item = char>, room: usize| {
        let mut used = 0;
        let fits = |c: &char| {
            used += c.width().unwrap_or(0);
            used <= room
        };
        chars.take_while(fits).collect::<Vec<char>>()
    };
    let start: String = take(&mut text.chars(), room / 2).into_iter().collect();
    let end = take(&mut text.chars().rev(), room - start.width());
    let end: String = end.into_iter().rev().collect();
    format!("{start}…{end}")
}

fn wrapped(text: &str, width: usize, indent: &str, style: Style) -> Vec<Line<'static>> {
    let rows = messages::wrap(text, width.saturating_sub(indent.width()));
    rows.into_iter()
        .map(|row| Line::styled(format!("{indent}{}", text[row].trim_end()), style))
        .collect()
}

/// &mut: drawing also records where the answers are, for the mouse
impl Widget for &mut Panel {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let width = usize::from(area.width);
        let lines = self.lines(
            width.saturating_sub(4),
            area.height.saturating_sub(2).into(),
        );
        let dim = Style::new().fg(TOOL_DIM);
        let keys = self.keys(width);
        let mut border = vec![Span::raw(" ")];
        let mut x = area.x + 2;
        let y = area.bottom().saturating_sub(1);
        (self.yes, self.no, self.area) = (Rect::ZERO, Rect::ZERO, area);
        for (i, (key, answer)) in keys.iter().enumerate() {
            if i > 0 {
                border.push(Span::styled(" · ", dim));
                x += 3;
            }
            let place = Rect::new(x, y, key.width() as u16, 1).intersection(area);
            match answer {
                Some(Answer::TakeBack) => self.yes = place,
                Some(Answer::Leave) => self.no = place,
                None => {}
            }
            border.push(Span::styled(*key, dim));
            x += key.width() as u16;
        }
        border.push(Span::raw(" "));
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(ACCENT))
            .title(Span::styled(" Take back ", Style::new().fg(ACCENT).bold()))
            .title_bottom(Line::from(border))
            .padding(Padding::horizontal(1));
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

impl App {
    /// `/undo`
    pub(super) fn open_undo(&mut self) -> Result<(), String> {
        if !self.can("undo") {
            return Err(OLD_CANT_UNDO.to_string());
        }
        self.look(false);
        Ok(())
    }

    fn look(&mut self, again: bool) {
        self.undo.panel = Some(Panel::new(PanelState::Looking));
        self.ask_soon(
            &Command::UndoPreview { turn: None },
            Sent::UndoPreview { again },
        );
    }

    /// Send a request that may take a while. The screen goes on if it does
    fn ask_soon(&mut self, command: &Command, sent: Sent) {
        let mut reply = match self.client.start(command) {
            Ok(reply) => reply,
            Err(e) => return self.settle(sent, Err(e)),
        };
        let result = self.runtime.block_on(self.client.wait(&mut reply, QUIET));
        self.receive_events();
        match result {
            Some(result) => self.settle(sent, result),
            None => self.waiting.push((sent, reply)),
        }
    }

    /// The session's answer to `undo.preview`
    pub(super) fn show_preview(&mut self, result: CommandResult, again: bool) {
        // Esc was pressed meanwhile, or a turn started
        let looking = |panel: &Panel| matches!(panel.state, PanelState::Looking);
        if !self.undo.panel.as_ref().is_some_and(looking) {
            return;
        }
        self.undo.panel = match result {
            Ok(Response::Undo(preview)) => Some(Panel::new(PanelState::Asking {
                preview,
                since: Instant::now(),
                again,
                doing: false,
            })),
            Ok(_) => None,
            Err(e) => {
                self.toast.show(ToastKind::Error, e.message);
                None
            }
        };
    }

    /// The panel with this answer, without a session
    #[cfg(test)]
    pub(super) fn show_again(&mut self, preview: UndoPreview) {
        self.undo.panel = Some(Panel::new(PanelState::Looking));
        self.show_preview(Ok(Response::Undo(Box::new(preview))), false);
    }

    pub(super) fn answer_undo(&mut self, answer: Answer) {
        let Some(panel) = &mut self.undo.panel else {
            return;
        };
        match (answer, &mut panel.state) {
            (Answer::Leave, _) => self.undo.panel = None,
            (Answer::TakeBack, PanelState::Asking { preview, doing, .. }) => {
                *doing = true;
                let command = Command::UndoApply {
                    turn: preview.turn,
                    token: preview.token.clone(),
                };
                self.ask_soon(&command, Sent::Undo);
            }
            (Answer::TakeBack, PanelState::Looking) => {}
        }
    }

    /// The session's answer to `undo.apply`. What it did came as an event
    pub(super) fn took_back(&mut self, result: CommandResult) {
        match result {
            Ok(Response::Taken { text, images }) => self.put_in_box(text, images),
            Err(e) if e.code == ErrorCode::Stale => self.look(true),
            Err(e) => {
                self.undo.panel = None;
                self.toast.show(ToastKind::Error, e.message);
            }
            Ok(_) => self.undo.panel = None,
        }
    }

    /// The message goes above what is in the box, or in the place of the one that the undo before this one put there
    fn put_in_box(&mut self, text: String, images: Vec<ImageIn>) {
        self.undo.panel = None;
        if self.filtering() {
            return self.taken(text, images);
        }
        let images = images.into_iter().filter_map(Attachment::from_wire);
        let submission = Submission {
            text,
            images: images.collect(),
        };
        let before = self.input.draft();
        let cuts = self.undo.cuts.iter().rev().skip(1);
        let last = cuts.filter_map(|cut| cut.put.as_ref()).next();
        let below = match last {
            Some(put) if same(&put.after, &before) => put.below.clone(),
            _ => before.clone(),
        };
        self.input.set_draft(below.clone());
        self.input.restore(submission);
        let after = self.input.draft();
        if let Some(cut) = self.undo.cuts.last_mut() {
            cut.put = Some(Put {
                below,
                before,
                after,
            });
        }
    }

    /// `/redo`
    pub(super) fn redo(&mut self) -> Result<(), String> {
        if !self.can("undo") {
            return Err(OLD_CANT_UNDO.to_string());
        }
        let undone = self.undo.cuts.last().and_then(|cut| cut.seq);
        self.ask_soon(&Command::UndoRedo { undone }, Sent::Redo);
        Ok(())
    }

    /// `turns_redone`
    pub(super) fn on_redone(&mut self, undone: u64, shown: &str, did: &Did) {
        let line = redone_line(shown, did);
        let put = self.undo.redone(undone, line, &mut self.messages);
        // Unless the user went on with it
        if let Some(put) = put
            && !self.filtering()
            && same(&put.after, &self.input.draft())
        {
            self.input.set_draft(put.before);
        }
    }

    /// Why `/undo` and `/redo` have to wait
    pub(super) fn cannot_undo_yet(&self) -> Option<&'static str> {
        let command = self.own_command.as_ref().map(|_| WAIT_FOR_COMMAND);
        command.or(self.running.is_some().then_some(session::STILL_WORKING))
    }
}

fn same(a: &Draft, b: &Draft) -> bool {
    a.text == b.text && a.shell == b.shell && a.images.len() == b.images.len()
}
