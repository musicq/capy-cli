//! The box in the middle of the screen that the command palette and its pages share: where it goes, its frame and
//! title, the filter line, the bottom line, and how a row is coloured. The command list is command_popup.rs; the
//! pages it opens are here: lists to choose from (picker.rs), drawn in a box of the same size and in the same place, so
//! going from one to the other changes only what's inside, and text to read (text_page.rs), in a larger box with the
//! same centre

mod list;
mod picker;
mod sandbox_page;
mod text_page;

use std::ops::Range;
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::messages::wrap;
use super::pointer::Pointer;
use super::theme::{ACCENT, ERROR, MODEL_LABEL, ON_ACCENT};
use crate::sandbox::Opening;
use crate::skills::truncate_description;
pub use list::List;
pub use picker::{Choice, KeyStatus, ModelRow, Picker, TaskRow, ThreadRow};
pub use sandbox_page::SandboxPage;
pub use text_page::TextPage;

/// Show at most this many rows; longer lists scroll inside the palette
const MAX_ROWS: u16 = 12;
const TITLE: &str = "Command Palette";
/// In front of the filter text
const PROMPT: &str = "> ";
/// The widest the palette gets, borders included
const MAX_WIDTH: u16 = 76;
/// The widest a page of text gets
const MAX_TEXT_WIDTH: u16 = 120;
/// Below this width it takes the whole screen's width instead of leaving 2 cells free on each side
const COMFORTABLE_WIDTH: u16 = 32;
/// Nothing is drawn on a screen narrower or shorter than this
pub const MIN_WIDTH: u16 = 10;
pub const MIN_HEIGHT: u16 = 5;
/// The filter line and the blank line below it
const FILTER_ROWS: u16 = 2;
/// Rows that are always there: the borders and the filter's
const FRAME_ROWS: u16 = 2 + FILTER_ROWS;
/// The bottom line and the blank line above it
const NOTE_ROWS: u16 = 2;
/// The bottom line goes when it would leave the list fewer rows than this, or have fewer cells than this
const MIN_ROWS_WITH_NOTE: u16 = 3;
const MIN_NOTE_WIDTH: u16 = 32;
/// The command list's box at its tallest. A page of text can always get as tall, over the input box if need be
const FULL_HEIGHT: u16 = FRAME_ROWS + MAX_ROWS + NOTE_ROWS;

/// Whether the palette is drawn at all on a screen of this size
pub fn fits(screen: Rect) -> bool {
    screen.width >= MIN_WIDTH && screen.height >= MIN_HEIGHT
}

/// What decides the size and position of the box: the same for the command list and every page
#[derive(Clone, Copy)]
pub struct Place {
    /// How many commands there are without a filter. The height goes by it, so the box keeps its size while typing
    /// and from page to page
    pub total: usize,
    /// How many rows of the screen are above the input box: the box goes in the middle of them
    pub above_input: u16,
    pub screen: Rect,
}

impl Place {
    /// The box, and whether it has a bottom line. In the middle of the space above the input box, or of the whole screen
    /// when that is too short for all of it. None = no room
    fn shape(&self) -> Option<(Rect, bool)> {
        let screen = self.screen;
        if !fits(screen) {
            return None;
        }
        let width = self.width();
        // Without the borders and the padding
        let inner = width - 4;
        let wanted = self.total.clamp(1, usize::from(MAX_ROWS)) as u16;
        let bounds = self.bounds(wanted + FRAME_ROWS + NOTE_ROWS);
        let room = bounds - FRAME_ROWS;
        let note = inner >= MIN_NOTE_WIDTH && room >= NOTE_ROWS + wanted.min(MIN_ROWS_WITH_NOTE);
        let below = if note { NOTE_ROWS } else { 0 };
        let height = FRAME_ROWS + wanted.min(room - below) + below;
        Some((self.centred(width, height, bounds), note))
    }

    /// How many rows from the top of the screen a box of this height goes in the middle of
    fn bounds(&self, height: u16) -> u16 {
        match self.above_input {
            above if above >= height => above.min(self.screen.height),
            _ => self.screen.height,
        }
    }

    fn centred(&self, width: u16, height: u16, bounds: u16) -> Rect {
        let screen = self.screen;
        Rect::new(
            screen.x + (screen.width - width) / 2,
            screen.y + (bounds - height) / 2,
            width,
            height,
        )
    }

    fn width(&self) -> u16 {
        let screen = self.screen.width;
        let width = screen.saturating_sub(4).max(COMFORTABLE_WIDTH);
        width.min(screen).min(MAX_WIDTH)
    }

    /// How wide the box of a page of text is: 3 cells stay free on each side, but it's never narrower than the others
    fn text_width(&self) -> u16 {
        let screen = self.screen.width;
        screen
            .saturating_sub(6)
            .min(MAX_TEXT_WIDTH)
            .max(self.width())
    }

    /// The cells between the borders and their padding, on a page of text
    pub fn text_columns(&self) -> u16 {
        self.text_width().saturating_sub(4)
    }

    /// The same as shape for a page of text of so many rows. At its tallest it leaves a row free at the top of the
    /// screen and one above the input box. Where that is less than FULL_HEIGHT it can get as tall as that, over the
    /// input box if need be
    fn text_shape(&self, rows: u16) -> Option<(Rect, bool)> {
        let screen = self.screen;
        if !fits(screen) {
            return None;
        }
        let width = self.text_width();
        let above = self.above_input.min(screen.height);
        let tallest = above.saturating_sub(2).max(FULL_HEIGHT.min(screen.height));
        // Without the borders
        let room = tallest - 2;
        let note = width - 4 >= MIN_NOTE_WIDTH && room >= NOTE_ROWS + MIN_ROWS_WITH_NOTE;
        let below = if note { NOTE_ROWS } else { 0 };
        let height = 2 + rows.clamp(1, room - below) + below;
        Some((self.centred(width, height, self.bounds(height)), note))
    }
}

/// What the title says
#[derive(Clone, Copy)]
pub enum Title<'a> {
    /// The command list
    Commands,
    /// One of its pages
    Page(&'a str),
    /// A list that has nothing to do with commands
    Own(&'a str),
}

/// What the filter line shows
pub struct Filter<'a> {
    pub text: &'a str,
    /// The cursor is before this character
    pub cursor: usize,
}

/// The box as drawn this time
pub struct Modal {
    pub area: Rect,
    /// Where the rows or the text go
    pub body: Rect,
    /// Where the cursor goes, if there is a filter line
    pub cursor: Option<Position>,
    /// The bottom line, unless an error is there or it doesn't fit
    note: Option<Rect>,
}

impl Modal {
    /// Draw the empty box over everything already in `buf`, which is dimmed. An error goes to the bottom, over as many rows as it needs: the body gives them up, the box stays
    /// as it is. None if there's no room, and then nothing is drawn
    pub fn open(
        place: Place,
        title: Title,
        filter: Filter,
        error: Option<&str>,
        buf: &mut Buffer,
    ) -> Option<Self> {
        let (area, has_note) = place.shape()?;
        let mut modal = Self::frame(area, place.screen, title, buf);
        let inner = modal.body;
        let room = usize::from(inner.width).saturating_sub(PROMPT.width());
        let (shown, column) = scrolled(filter.text, filter.cursor, room);
        Line::styled(format!("{PROMPT}{shown}"), Style::new().bold())
            .render(Rect { height: 1, ..inner }, buf);
        let x = inner.x + (PROMPT.width() + column) as u16;
        modal.cursor = Some(Position::new(x, inner.y));
        modal.body.y += FILTER_ROWS;
        modal.body.height -= FILTER_ROWS;
        match error {
            Some(error) => modal.error(error, has_note, buf),
            None if has_note => modal.keep_note(),
            None => {}
        }
        Some(modal)
    }

    /// The same for a page of text with so many rows: larger if they need it, and without a filter line
    pub fn open_text(place: Place, page: &str, rows: u16, buf: &mut Buffer) -> Option<Self> {
        let (area, has_note) = place.text_shape(rows)?;
        let mut modal = Self::frame(area, place.screen, Title::Page(page), buf);
        if has_note {
            modal.keep_note();
        }
        Some(modal)
    }

    /// The frame and title, over the dimmed screen
    fn frame(area: Rect, screen: Rect, heading: Title, buf: &mut Buffer) -> Self {
        let quiet = Style::new().fg(MODEL_LABEL);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(quiet)
            .title(title(heading, area.width))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);

        buf.set_style(screen, Style::new().add_modifier(Modifier::DIM));
        // A wide character that starts just left of the box would cover its border
        if area.x > screen.x {
            for y in area.top()..area.bottom() {
                let cell = &mut buf[(area.x - 1, y)];
                if cell.symbol().width() > 1 {
                    cell.set_symbol(" ");
                }
            }
        }
        // Wipe what's under it, so no message text shows through
        Clear.render(area, buf);
        block.render(area, buf);

        Self {
            area,
            body: inner,
            cursor: None,
            note: None,
        }
    }

    /// The body gives up the rows for the bottom line
    fn keep_note(&mut self) {
        let body = self.body;
        self.note = Some(Rect::new(body.x, body.bottom() - 1, body.width, 1));
        self.body.height -= NOTE_ROWS;
    }

    /// Lined up with the title, one cell in. A body of one row keeps it: the error then goes to the blank line above
    fn error(&mut self, error: &str, has_note: bool, buf: &mut Buffer) {
        let body = self.body;
        let width = usize::from(body.width).saturating_sub(2);
        let text = format!("✗ {}", truncate_description(error, usize::MAX));
        let lines = wrap(&text, width);
        let rows = lines.len().min(usize::from(body.height - 1)) as u16;
        let top = if rows == 0 {
            body.y - 1
        } else {
            self.body.height -= rows;
            if has_note && self.body.height > 1 {
                self.body.height -= 1;
            }
            body.bottom() - rows
        };
        let rows = usize::from(rows.max(1));
        for (i, line) in lines.iter().take(rows).enumerate() {
            let shown = if i + 1 == rows {
                truncate_description(&text[line.start..], width)
            } else {
                text[line.clone()].to_string()
            };
            let y = top + i as u16;
            buf.set_stringn(body.x + 1, y, shown, width, Style::new().fg(ERROR));
        }
    }

    /// The quiet bottom line, cut if it's too long
    pub fn note(&self, text: &str, buf: &mut Buffer) {
        if let Some(row) = self.note {
            let width = usize::from(row.width) - 2;
            let text = truncate_description(text, width);
            buf.set_stringn(row.x + 1, row.y, text, width, Style::new().fg(MODEL_LABEL));
        }
    }

    /// How far down it is ("3/26", "40%"), at the right of the bottom border
    pub fn position(&self, text: &str, buf: &mut Buffer) {
        let text = format!(" {text} ");
        let width = text.width() as u16;
        if width + 4 <= self.area.width {
            let x = self.area.right() - 2 - width;
            let quiet = Style::new().fg(MODEL_LABEL);
            buf.set_string(x, self.area.bottom() - 1, text, quiet);
        }
    }
}

/// "Command Palette", or "Command Palette › Model" with the page's name standing out. A page of a page ("Tasks › Task
/// 1") has the way to it in the quiet part. Only the page's name when the box is too narrow for all of it
fn title(title: Title, width: u16) -> Line<'static> {
    let quiet = Style::new().fg(MODEL_LABEL);
    let name = Style::new().fg(ACCENT).bold();
    let mut spans = vec![Span::styled("─ ", quiet)];
    match title {
        Title::Commands => spans.push(Span::styled(TITLE, name)),
        Title::Own(own) => spans.push(Span::styled(own.to_string(), name)),
        Title::Page(page) => {
            let (way, page) = match page.rsplit_once(" › ") {
                Some((way, page)) => (format!("{way} › "), page),
                None => (String::new(), page),
            };
            let path = format!("{TITLE} › {way}");
            // The corners, "─ " and the blank after it
            if path.width() + page.width() + 5 <= usize::from(width) {
                spans.push(Span::styled(path, quiet));
            }
            spans.push(Span::styled(page.to_string(), name));
        }
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// The part of text to show in `room` cells so that the cursor, before character `cursor`, stays in view, and the
/// cursor's column in it. The cursor needs a cell of its own after the text
fn scrolled(text: &str, cursor: usize, room: usize) -> (String, usize) {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let width = |part: &[char]| -> usize { part.iter().map(|c| c.width().unwrap_or(0)).sum() };
    let mut start = 0;
    while start < cursor && width(&chars[start..cursor]) >= room {
        start += 1;
    }
    (
        chars[start..].iter().collect(),
        width(&chars[start..cursor]),
    )
}

/// The colours of one row. On the selected row's accent bar everything is in the text colour made for it
#[derive(Clone, Copy)]
pub struct RowStyle {
    selected: bool,
}

impl RowStyle {
    /// Starts a row: the selected one gets its bar, as wide as the list
    pub fn new(selected: bool, row: Rect, buf: &mut Buffer) -> Self {
        if selected {
            buf.set_style(row, Style::new().bg(ACCENT));
        }
        Self { selected }
    }

    fn on_bar(self, style: Style) -> Style {
        if self.selected {
            style.fg(ON_ACCENT)
        } else {
            style
        }
    }

    /// For the name of what the row is about
    pub fn name(self) -> Style {
        self.on_bar(Style::new().bold())
    }

    /// For everything said about it
    pub fn quiet(self) -> Style {
        self.on_bar(Style::new().fg(MODEL_LABEL))
    }

    /// The same for a part of it that matches the filter
    pub fn matched(self, style: Style) -> Style {
        self.on_bar(style.fg(ACCENT)).underlined()
    }

    /// `text` cut to `width` cells, with the part that matches the filter (`hit`, in bytes) underlined and in the
    /// accent colour
    pub fn text(
        self,
        text: &str,
        width: usize,
        style: Style,
        hit: Range<usize>,
    ) -> Vec<Span<'static>> {
        let shown = truncate_description(text, width);
        // What's left of the match in a cut text, without the "…"
        let kept = match shown.strip_suffix('…') {
            Some(cut) if shown != text => cut.len(),
            _ => shown.len(),
        };
        let end = hit.end.min(kept);
        let start = hit.start.min(end);
        let matched = self.matched(style);
        [
            (&shown[..start], style),
            (&shown[start..end], matched),
            (&shown[end..], style),
        ]
        .into_iter()
        .filter(|(part, _)| !part.is_empty())
        .map(|(part, style)| Span::styled(part.to_string(), style))
        .collect()
    }
}

/// Where `needle` (lowercased) is in `text`, whatever its case, in bytes of `text`
pub fn find(text: &str, needle: &str) -> Option<Range<usize>> {
    if needle.is_empty() {
        return Some(0..0);
    }
    // Lowercasing can change how long a character is: remember which one every byte came from
    let mut lower = String::new();
    let mut from = Vec::new();
    for (at, c) in text.char_indices() {
        for l in c.to_lowercase() {
            lower.push(l);
            from.resize(lower.len(), at..at + c.len_utf8());
        }
    }
    let at = lower.find(needle)?;
    Some(from[at].start..from[at + needle.len() - 1].end)
}

/// A page of the command palette
pub enum Page {
    Picker(Picker),
    Text(TextPage),
    Sandbox(SandboxPage),
}

/// What a key or the mouse did to a page
pub enum PageAction {
    /// Handled inside the page
    None,
    /// Esc
    Close,
    /// A row was chosen
    Choose(Choice),
    /// Text was selected; it goes to the clipboard
    Copy(String),
    /// S on the page of this task
    Stop(u64),
    /// D on what is open besides the project
    CloseAccess(Opening),
    /// Switch the sandbox on or off
    Sandbox(bool),
}

impl Page {
    pub fn handle_key(&mut self, key: KeyEvent) -> PageAction {
        match self {
            Page::Picker(picker) => picker.handle_key(key),
            Page::Text(text) => text.handle_key(key),
            Page::Sandbox(page) => page.handle_key(key),
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> PageAction {
        match self {
            Page::Picker(picker) => picker.handle_mouse(mouse),
            Page::Text(text) => text.handle_mouse(mouse),
            Page::Sandbox(page) => page.handle_mouse(mouse),
        }
    }

    /// Pasted text goes into the filter
    pub fn paste(&mut self, text: &str) {
        if let Page::Picker(picker) = self {
            picker.paste(text);
        }
    }

    /// Say on the bottom line why it didn't work
    pub fn fail(&mut self, error: String) {
        if let Page::Picker(picker) = self {
            picker.fail(error);
        }
    }

    /// Whether the mouse is the page's: it's over the box, or a drag that began on the page is going on
    pub fn has_mouse(&self, pos: Position) -> bool {
        match self {
            Page::Picker(picker) => picker.contains(pos),
            Page::Text(text) => text.contains(pos) || text.is_dragging(),
            Page::Sandbox(page) => page.contains(pos),
        }
    }

    /// The pointer's shape while the mouse is the page's
    pub fn pointer(&self, pos: Position) -> Pointer {
        match self {
            Page::Picker(picker) if picker.on_row(pos) => Pointer::Hand,
            Page::Text(text) if text.on_text(pos) => Pointer::Text,
            _ => Pointer::Arrow,
        }
    }

    /// It's covered: nothing for the mouse to hit, and a drag that was going on is over
    pub fn hide(&mut self) {
        match self {
            Page::Picker(picker) => picker.hide(),
            Page::Text(text) => text.hide(),
            Page::Sandbox(page) => page.hide(),
        }
    }

    /// See MessageList
    pub fn next_tick(&self) -> Option<Duration> {
        match self {
            Page::Text(text) => text.next_tick(),
            _ => None,
        }
    }

    pub fn on_tick(&mut self) {
        if let Page::Text(text) = self {
            text.on_tick();
        }
    }

    /// `esc`: what Esc does here, "back" to the command list or "close". Returns where the cursor goes
    pub fn render(&mut self, place: Place, esc: &str, buf: &mut Buffer) -> Option<Position> {
        match self {
            Page::Picker(picker) => picker.render(place, esc, buf),
            Page::Text(text) => {
                text.render(place, esc, buf);
                None
            }
            Page::Sandbox(page) => {
                page.render(place, esc, buf);
                None
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const SCREEN: Rect = Rect::new(0, 0, 80, 24);
    /// 26 commands over the message area above a 5-row input box: a box of 76 x 18 at 2,0
    pub const PLACE: Place = Place {
        total: 26,
        above_input: 19,
        screen: SCREEN,
    };

    /// The same on a screen of another size
    pub fn place(width: u16, height: u16) -> Place {
        Place {
            total: 26,
            above_input: height.saturating_sub(5),
            screen: Rect::new(0, 0, width, height),
        }
    }

    pub fn text(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn open(place: Place, title: Title, error: Option<&str>) -> (Modal, Vec<String>) {
        let mut buf = Buffer::empty(place.screen);
        let filter = Filter {
            text: "",
            cursor: 0,
        };
        let modal = Modal::open(place, title, filter, error, &mut buf).unwrap();
        modal.note("the note", &mut buf);
        (modal, text(&buf))
    }

    #[test]
    fn the_title_names_the_page_and_gives_up_the_rest_when_narrow() {
        let (list, rows) = open(PLACE, Title::Commands, None);
        assert!(rows[0].starts_with("  ╭─ Command Palette ─"), "{rows:#?}");
        let (page, rows) = open(PLACE, Title::Page("Model"), None);
        assert!(
            rows[0].starts_with("  ╭─ Command Palette › Model ─"),
            "{rows:#?}"
        );
        assert_eq!((page.area, page.body), (list.area, list.body));
        let (_, rows) = open(place(20, 24), Title::Page("Model"), None);
        assert!(rows.iter().any(|r| r.contains("╭─ Model ─")), "{rows:#?}");
    }

    #[test]
    fn an_error_takes_the_rows_it_needs_and_the_box_keeps_its_size() {
        let (plain, rows) = open(PLACE, Title::Commands, None);
        assert!(rows[16].starts_with("  │  the note "), "{rows:#?}");
        let (modal, rows) = open(PLACE, Title::Commands, Some("it failed"));
        assert!(rows[16].starts_with("  │  ✗ it failed "), "{rows:#?}");
        assert_eq!((modal.area, modal.body), (plain.area, plain.body));
        // Long: every word is there, and the list is shorter
        let long = "a long reason ".repeat(20);
        let (modal, rows) = open(PLACE, Title::Commands, Some(&long));
        assert_eq!(modal.area, plain.area);
        assert!(modal.body.height < plain.body.height);
        let shown: String = rows.concat();
        assert_eq!(shown.matches("reason").count(), 20, "{rows:#?}");
        // Any size draws it without panicking, and leaves the list a row
        for width in MIN_WIDTH..90 {
            for height in MIN_HEIGHT..30 {
                let (modal, rows) = open(place(width, height), Title::Page("Model"), Some(&long));
                assert!(modal.body.height > 0);
                assert!(rows.iter().any(|r| r.contains('✗')), "{width}x{height}");
            }
        }
    }

    #[test]
    fn find_ignores_case_and_gives_the_bytes_of_the_original() {
        assert_eq!(find("Fix the Test", "test"), Some(8..12));
        assert_eq!(find("修复 Test", "复 t"), Some(3..8));
        // İ is two characters in lower case
        assert_eq!(find("İstanbul", "stan"), Some(2..6));
        assert_eq!(find("abc", ""), Some(0..0));
        assert_eq!(find("abc", "x"), None);
    }
}
