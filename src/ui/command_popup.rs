//! The slash-command palette: while the input box's first line starts with "/", a box in the middle of the message area
//! offers the matching commands. Choosing one runs it, so /model and /effort open their own pickers. The text stays in
//! the input box, and the palette's first line mirrors it; App sends the palette only the keys it takes (↑↓,
//! Ctrl+P / Ctrl+N, Tab, Enter, Esc) and the mouse.
//!
//! The rows themselves come from commands.rs each time (they follow the text); this keeps what has to last between
//! frames: the selection, the scroll position, whether Esc closed it, and where it was drawn

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::commands::Item;
use super::theme::{ACCENT, MODEL_LABEL, ON_ACCENT};
use crate::skills::truncate_description;

/// Show at most this many rows; longer lists scroll inside the palette
const MAX_ROWS: u16 = 12;
/// Rows the wheel scrolls per notch
const WHEEL_ROWS: isize = 3;
const TITLE: &str = " Command Palette ";
/// In front of the filter text
const PROMPT: &str = "> ";
/// The widest the palette gets, borders included
const MAX_WIDTH: u16 = 76;
/// Below this width it takes the whole screen's width instead of leaving 2 cells free on each side
const COMFORTABLE_WIDTH: u16 = 32;
/// Nothing is drawn on a screen narrower or shorter than this
const MIN_WIDTH: u16 = 10;
const MIN_HEIGHT: u16 = 5;
/// Rows that are always there: the borders, the filter line and the blank line below it
const FRAME_ROWS: u16 = 4;
/// The description and the blank line above it
const DESCRIPTION_ROWS: u16 = 2;
/// The description goes when it would leave the list fewer rows than this, or have fewer cells than this
const MIN_ROWS_WITH_DESCRIPTION: u16 = 3;
const MIN_DESCRIPTION_WIDTH: u16 = 32;
/// Cells for the right-aligned category, and the gap between it and the name
const CATEGORY_WIDTH: usize = 9;
const CATEGORY_GAP: usize = 2;
/// The category goes when a row has fewer cells than this
const MIN_CATEGORY_WIDTH: u16 = 24;

/// What the open palette shows
pub struct PopupView<'a> {
    pub items: &'a [Item],
    /// How many items there are without a filter. The height goes by it, so the palette doesn't shrink while typing
    pub total: usize,
    /// The input box's cursor: a column in the line given to sync, in characters
    pub cursor: usize,
}

/// Where the palette goes and which parts of it fit
struct Shape {
    area: Rect,
    rows: u16,
    description: bool,
    category: bool,
}

impl Shape {
    /// In the middle of the message area, or of the whole screen when that is too short for all of it. None = no room
    fn new(total: usize, messages: Rect, screen: Rect) -> Option<Self> {
        if screen.width < MIN_WIDTH || screen.height < MIN_HEIGHT {
            return None;
        }
        let width = screen
            .width
            .saturating_sub(4)
            .max(COMFORTABLE_WIDTH)
            .min(screen.width)
            .min(MAX_WIDTH);
        // Without the borders and the padding
        let inner = width - 4;
        let wanted = total.clamp(1, usize::from(MAX_ROWS)) as u16;
        let bounds = if messages.height >= wanted + FRAME_ROWS + DESCRIPTION_ROWS {
            messages
        } else {
            screen
        };
        let room = bounds.height - FRAME_ROWS;
        let description = inner >= MIN_DESCRIPTION_WIDTH
            && room >= DESCRIPTION_ROWS + wanted.min(MIN_ROWS_WITH_DESCRIPTION);
        let below = if description { DESCRIPTION_ROWS } else { 0 };
        let rows = wanted.min(room - below);
        let height = FRAME_ROWS + rows + below;
        Some(Self {
            area: Rect::new(
                screen.x + (screen.width - width) / 2,
                bounds.y + (bounds.height - height) / 2,
                width,
                height,
            ),
            rows,
            description,
            category: inner >= MIN_CATEGORY_WIDTH,
        })
    }
}

#[derive(Default)]
pub struct CommandPopup {
    /// The first line the selection belongs to. When it changes the selection starts over and Esc no longer holds
    line: String,
    /// The highlighted row, an index into the items
    selected: usize,
    /// The first item shown at the top of the list
    scroll: usize,
    /// How many items there were at the last sync
    len: usize,
    /// Esc closed it for this line; typing anything reopens it
    dismissed: bool,
    /// How many rows fit when last drawn; the wheel goes by it
    visible: usize,
    /// The left button was pressed on this item. Only counts as a click if released on the same one
    pressed: Option<usize>,
    /// Where the whole popup and the list inside it were drawn last time, for the mouse. Empty while closed
    area: Rect,
    list: Rect,
}

impl CommandPopup {
    /// Bring the popup up to date with the input box's first line and the rows for it. Returns whether it's open:
    /// there are rows and Esc hasn't closed it for this line
    pub fn sync(&mut self, line: &str, items: &[Item]) -> bool {
        if line != self.line {
            self.line = line.to_string();
            self.dismissed = false;
            self.selected = 0;
            self.scroll = 0;
            self.pressed = None;
        }
        self.len = items.len();
        self.selected = self.selected.min(self.len.saturating_sub(1));
        let open = self.len > 0 && !self.dismissed;
        if !open {
            // Nothing on screen, so nothing for the mouse either
            self.area = Rect::default();
            self.list = Rect::default();
        }
        open
    }

    /// The highlighted item, an index into the items given to sync
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Esc: close it, leaving the text as it is
    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.area = Rect::default();
        self.list = Rect::default();
    }

    /// Move the selection one row, wrapping around at both ends
    pub fn step(&mut self, delta: isize) {
        let len = self.len as isize;
        if len > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        }
    }

    /// Mouse: moving over a row highlights it, the wheel over the popup scrolls it, and a press and release on the
    /// same row returns that item (an index into the items) for App to run
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<usize> {
        let pos = Position::new(mouse.column, mouse.row);
        let entry = self.entry_at(pos);
        match mouse.kind {
            MouseEventKind::Moved => {
                if let Some(entry) = entry {
                    self.selected = entry;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => self.pressed = entry,
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pressed.take();
                if entry.is_some() && pressed == entry {
                    return entry;
                }
            }
            MouseEventKind::ScrollUp if self.area.contains(pos) => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown if self.area.contains(pos) => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
        None
    }

    /// Whether the mouse is over the popup
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether the mouse is over a row: rows can be clicked, so App shows the hand pointer
    pub fn on_row(&self, pos: Position) -> bool {
        self.entry_at(pos).is_some()
    }

    /// The item drawn at pos, if any
    fn entry_at(&self, pos: Position) -> Option<usize> {
        if !self.list.contains(pos) {
            return None;
        }
        let entry = self.scroll + usize::from(pos.y - self.list.y);
        (entry < self.len).then_some(entry)
    }

    /// Scroll without moving the view off the ends; the selection is pulled along so it stays in view
    fn scroll_by(&mut self, delta: isize) {
        let max = self.len.saturating_sub(self.visible) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as usize;
        if self.len > 0 {
            let bottom = (self.scroll + self.visible).min(self.len) - 1;
            self.selected = self.selected.clamp(self.scroll, bottom);
        }
    }

    /// Draw the open palette in the middle of the message area (`messages`), over everything already in `buf`, which
    /// is dimmed. Call sync first. Returns where the cursor goes; with no items or no room, nothing is drawn
    pub fn render(
        &mut self,
        view: &PopupView,
        messages: Rect,
        screen: Rect,
        buf: &mut Buffer,
    ) -> Option<Position> {
        self.area = Rect::default();
        self.list = Rect::default();
        let items = view.items;
        if items.is_empty() {
            return None;
        }
        let shape = Shape::new(view.total.max(items.len()), messages, screen)?;
        let area = shape.area;
        self.visible = usize::from(shape.rows);

        // Keep the selection in view
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.visible {
            self.scroll = self.selected + 1 - self.visible;
        }
        self.scroll = self.scroll.min(items.len().saturating_sub(self.visible));

        let quiet = Style::new().fg(MODEL_LABEL);
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(quiet)
            .title(Line::from(vec![
                Span::styled("─", quiet),
                Span::styled(TITLE, Style::new().fg(ACCENT).bold()),
            ]))
            .padding(Padding::horizontal(1));
        // More than fits: where the selection is, at the right of the bottom border
        if items.len() > self.visible {
            let position = format!(" {}/{} ─", self.selected + 1, items.len());
            block = block.title_bottom(Line::styled(position, quiet).right_aligned());
        }
        let inner = block.inner(area);

        buf.set_style(screen, Style::new().add_modifier(Modifier::DIM));
        // A wide character that starts just left of the palette would cover its border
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

        let row = |y: u16| Rect::new(inner.x, y, inner.width, 1);
        let filter = self.line.strip_prefix('/').unwrap_or(&self.line);
        let room = usize::from(inner.width).saturating_sub(PROMPT.width());
        let (shown, column) = scrolled(filter, view.cursor.saturating_sub(1), room);
        Line::styled(format!("{PROMPT}{shown}"), Style::new().bold()).render(row(inner.y), buf);

        self.area = area;
        self.list = Rect::new(inner.x, inner.y + 2, inner.width, shape.rows);
        // One line per item, cut rather than wrapped, so the mouse math holds
        let shown_items = items.iter().enumerate().skip(self.scroll);
        for (y, (entry, item)) in (self.list.top()..self.list.bottom()).zip(shown_items) {
            let selected = entry == self.selected;
            if selected {
                buf.set_style(row(y), Style::new().bg(ACCENT));
            }
            row_line(item, selected, shape.category, inner.width).render(row(y), buf);
        }
        if shape.description {
            let text = &items[self.selected].description;
            // Lined up with the title, one cell in
            let text = truncate_description(text, usize::from(inner.width) - 2);
            Paragraph::new(format!(" {text}"))
                .style(quiet)
                .render(row(inner.bottom() - 1), buf);
        }
        Some(Position::new(
            inner.x + (PROMPT.width() + column) as u16,
            inner.y,
        ))
    }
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

/// One row: "   agent  model". What matches the filter is underlined and in the accent colour; on the selected row's
/// accent bar everything is in the text colour made for it
fn row_line(item: &Item, selected: bool, category: bool, width: u16) -> Line<'static> {
    let on_bar = |style: Style| if selected { style.fg(ON_ACCENT) } else { style };
    let matched = |style: Style| on_bar(style.fg(ACCENT)).underlined();
    let quiet = on_bar(Style::new().fg(MODEL_LABEL));
    let bold = on_bar(Style::new().bold());

    let mut spans = Vec::new();
    let mut used = 1;
    if category {
        let (hit, rest) = item.category.split_at(item.category_matched);
        let pad = CATEGORY_WIDTH.saturating_sub(item.category.width());
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(hit, matched(quiet)));
        spans.push(Span::styled(rest, quiet));
        spans.push(Span::raw(" ".repeat(CATEGORY_GAP)));
        used += CATEGORY_WIDTH + CATEGORY_GAP;
    } else {
        spans.push(Span::raw(" "));
        used += 1;
    }
    // A cell stays free at the end of the bar
    let name = truncate_description(item.name(), usize::from(width).saturating_sub(used));
    // Names are ASCII, so bytes are cells: a cut name keeps what's left of the match, without the "…"
    let kept = name.strip_suffix('…').unwrap_or(&name).len();
    let end = item.matched.end.min(kept);
    let start = item.matched.start.min(end);
    for (text, style) in [
        (&name[..start], bold),
        (&name[start..end], matched(bold)),
        (&name[end..], bold),
    ] {
        if !text.is_empty() {
            spans.push(Span::styled(text.to_string(), style));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect::new(0, 0, 80, 24);
    /// The message area above a 5-row input box
    const MESSAGES: Rect = Rect::new(0, 0, 80, 19);

    fn item(name: &str) -> Item {
        Item {
            label: format!("/{name}"),
            category: "skill",
            description: format!("About {name}"),
            matched: 0..0,
            category_matched: 0,
        }
    }

    fn many(n: usize) -> Vec<Item> {
        (0..n).map(|i| item(&format!("value-{i:02}"))).collect()
    }

    fn view(items: &[Item]) -> PopupView<'_> {
        PopupView {
            items,
            total: items.len(),
            cursor: 1,
        }
    }

    fn text(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn draw(popup: &mut CommandPopup, items: &[Item]) -> Vec<String> {
        let mut buf = Buffer::empty(SCREEN);
        popup.render(&view(items), MESSAGES, SCREEN, &mut buf);
        text(&buf)
    }

    /// Draw on a screen of this size, with the message area above a 5-row input box
    fn draw_sized(items: &[Item], width: u16, height: u16) -> (CommandPopup, Vec<String>) {
        let mut popup = CommandPopup::default();
        popup.sync("/", items);
        let screen = Rect::new(0, 0, width, height);
        let messages = Rect::new(0, 0, width, height.saturating_sub(5));
        let mut buf = Buffer::empty(screen);
        popup.render(&view(items), messages, screen, &mut buf);
        (popup, text(&buf))
    }

    #[test]
    fn a_new_line_starts_on_the_first_row_and_esc_holds_until_it_changes() {
        let mut popup = CommandPopup::default();
        let items = many(2);
        assert!(popup.sync("/x", &items));
        assert_eq!(popup.selected(), 0);
        popup.step(1);
        assert_eq!(popup.selected(), 1);
        popup.step(1);
        assert_eq!(popup.selected(), 0);
        popup.step(-1);
        assert_eq!(popup.selected(), 1);
        popup.dismiss();
        assert!(!popup.sync("/x", &items));
        // Typing reopens it
        assert!(popup.sync("/xb", &items[1..]));
        assert!(!popup.sync("/xbz", &[]));
    }

    #[test]
    fn at_most_twelve_rows_and_the_selection_stays_in_view() {
        let mut popup = CommandPopup::default();
        let items = many(26);
        popup.sync("/", &items);
        let rows = draw(&mut popup, &items);
        // 18 rows in the middle of the 19-row message area, 76 cells in the middle of 80
        assert!(rows[0].starts_with("  ╭─ Command Palette ─"), "{rows:#?}");
        assert_eq!(rows[1].trim_end(), format!("  │ > {}│", " ".repeat(71)));
        assert!(rows[3].starts_with("  │     skill  value-00 "), "{rows:#?}");
        assert!(rows[14].contains("value-11"));
        assert!(rows[16].starts_with("  │  About value-00 "), "{rows:#?}");
        assert!(rows[17].trim_end().ends_with("─ 1/26 ─╯"), "{rows:#?}");
        // Up wraps to the last one and the list scrolls to it
        popup.step(-1);
        let rows = draw(&mut popup, &items);
        assert!(rows[14].contains("value-25") && rows[3].contains("value-14"));
        assert!(rows[16].contains("About value-25"));
        // The wheel scrolls and pulls the selection along
        popup.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 12,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(popup.selected(), 22);
    }

    #[test]
    fn it_keeps_its_size_while_the_list_shrinks() {
        let mut popup = CommandPopup::default();
        let items = many(26);
        popup.sync("/", &items);
        draw(&mut popup, &items);
        let area = popup.area;
        popup.sync("/v", &items[..2]);
        let mut buf = Buffer::empty(SCREEN);
        let filtered = PopupView {
            total: 26,
            cursor: 2,
            ..view(&items[..2])
        };
        popup.render(&filtered, MESSAGES, SCREEN, &mut buf);
        assert_eq!(popup.area, area);
        // All of them fit: no position. Below them there's nothing to click
        let rows = text(&buf);
        assert!(!rows[17].contains('/'), "{rows:#?}");
        assert!(popup.on_row(Position::new(10, 4)) && !popup.on_row(Position::new(10, 5)));
    }

    #[test]
    fn it_is_centred_over_the_messages_or_the_screen_when_they_are_short() {
        let items = many(26);
        let (popup, _) = draw_sized(&items, 120, 45);
        assert_eq!(popup.area, Rect::new(22, 11, 76, 18));
        // The message area has 15 rows here, too few for all of it
        let (popup, _) = draw_sized(&items, 60, 20);
        assert_eq!(popup.area, Rect::new(2, 1, 56, 18));
    }

    #[test]
    fn small_screens_lose_the_description_then_the_category_then_the_end_of_names() {
        let mut items = many(26);
        items[0] = item("a-rather-long-name");
        let (_, rows) = draw_sized(&items, 40, 20);
        assert!(rows.iter().any(|row| row.contains("About a-rather")));
        let (_, rows) = draw_sized(&items, 34, 20);
        assert!(!rows.iter().any(|row| row.contains("About")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.contains("skill  a-rather")));
        let (_, rows) = draw_sized(&items, 26, 20);
        assert!(!rows.iter().any(|row| row.contains("skill")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.contains("a-rather-long-name")));
        let (_, rows) = draw_sized(&items, 16, 20);
        assert!(
            rows.iter().any(|row| row.contains(" a-rather-…")),
            "{rows:#?}"
        );
        // Short: the list shrinks, then the description goes, down to one row
        let (popup, rows) = draw_sized(&items, 80, 9);
        assert_eq!(popup.visible, 3);
        assert!(rows.iter().any(|row| row.contains("About")));
        let (popup, rows) = draw_sized(&items, 80, 8);
        assert_eq!(popup.visible, 4);
        assert!(!rows.iter().any(|row| row.contains("About")));
        assert_eq!(draw_sized(&items, 80, 5).0.visible, 1);
        // Every size draws without panicking, inside the screen
        for width in 1..90 {
            for height in 1..30 {
                let (popup, _) = draw_sized(&items, width, height);
                let screen = Rect::new(0, 0, width, height);
                assert_eq!(popup.area.intersection(screen), popup.area);
                let drawn = width >= MIN_WIDTH && height >= MIN_HEIGHT;
                assert_eq!(!popup.area.is_empty(), drawn, "{width}x{height}");
            }
        }
    }

    #[test]
    fn a_wide_character_cut_by_the_left_edge_is_blanked() {
        let mut popup = CommandPopup::default();
        let items = many(3);
        popup.sync("/", &items);
        // In column 1 the second half of 中 is where the palette's border goes
        let mut buf = Buffer::empty(SCREEN);
        for y in 0..SCREEN.height {
            buf.set_string(1, y, "中文".repeat(19), Style::new());
        }
        popup.render(&view(&items), MESSAGES, SCREEN, &mut buf);
        let area = popup.area;
        assert_eq!(area.x, 2);
        for y in area.top()..area.bottom() {
            assert_eq!(buf[(1, y)].symbol(), " ", "row {y}");
        }
        assert_eq!(buf[(1, area.bottom())].symbol(), "中");
        // What reaches the terminal has the whole border
        let mut backend = ratatui::backend::TestBackend::new(80, 24);
        let blank = Buffer::empty(SCREEN);
        ratatui::backend::Backend::draw(&mut backend, blank.diff_iter(&buf)).unwrap();
        assert_eq!(backend.buffer()[(2, area.y + 1)].symbol(), "│");
    }

    #[test]
    fn wide_descriptions_are_cut_by_width() {
        let mut popup = CommandPopup::default();
        let mut items = many(1);
        items[0].description = "读取群聊和单聊里的反馈\n任务".repeat(10);
        popup.sync("/", &items);
        let mut buf = Buffer::empty(SCREEN);
        popup.render(&view(&items), MESSAGES, SCREEN, &mut buf);
        let y = popup.area.bottom() - 2;
        assert_eq!(buf[(5, y)].symbol(), "读");
        let end = (0..80).rfind(|&x| buf[(x, y)].symbol() == "…").unwrap();
        assert!((71..=74).contains(&end), "{end}");
        assert_eq!(buf[(77, y)].symbol(), "│");
    }

    #[test]
    fn the_match_is_underlined_and_the_selected_row_is_a_bar() {
        let mut popup = CommandPopup::default();
        let mut items = vec![item("cloud"), item("a-cloud"), item("other")];
        items[0].matched = 0..3;
        items[1].matched = 2..5;
        items[2].category_matched = 2;
        popup.sync("/clo", &items);
        let mut buf = Buffer::empty(SCREEN);
        buf.set_string(0, 23, "behind", Style::new());
        popup.render(&view(&items), MESSAGES, SCREEN, &mut buf);
        let (left, top) = (popup.list.x, popup.list.y);
        // The bar is as wide as the list, on the first row only
        for x in popup.list.left()..popup.list.right() {
            assert_eq!(buf[(x, top)].bg, ACCENT);
            assert_ne!(buf[(x, top + 1)].bg, ACCENT);
        }
        let name = left + 11;
        let underlined = |x, y| buf[(x, y)].modifier.contains(Modifier::UNDERLINED);
        assert_eq!(buf[(name, top)].fg, ON_ACCENT);
        assert!(underlined(name, top) && !underlined(name + 3, top));
        assert_eq!(buf[(name + 2, top + 1)].fg, ACCENT);
        assert!(underlined(name + 2, top + 1) && !underlined(name + 1, top + 1));
        // "sk" of "skill"
        assert!(underlined(left + 4, top + 2) && !underlined(left + 6, top + 2));
        // What's behind is dimmed, the palette isn't
        assert!(buf[(0, 23)].modifier.contains(Modifier::DIM));
        assert!(!buf[(name, top)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn the_filter_line_mirrors_the_text_and_keeps_the_cursor_in_view() {
        let items = many(1);
        let cursor = |line: &str, cursor, width| {
            let mut popup = CommandPopup::default();
            popup.sync(line, &items);
            let screen = Rect::new(0, 0, width, 24);
            let mut buf = Buffer::empty(screen);
            let view = PopupView {
                cursor,
                ..view(&items)
            };
            let pos = popup.render(&view, screen, screen, &mut buf).unwrap();
            let left = popup.area.x + 2;
            (text(&buf)[usize::from(pos.y)].clone(), pos.x - left)
        };
        // "> " takes two cells
        let (row, x) = cursor("/clo", 4, 80);
        assert!(row.contains("│ > clo "), "{row}");
        assert_eq!(x, 5);
        assert_eq!(cursor("/clo", 2, 80).1, 3);
        // Before the slash there's nothing to mirror
        assert_eq!(cursor("/clo", 0, 80).1, 2);
        // Longer than the line: its end, with a cell for the cursor
        let (row, x) = cursor("/abcdefghijklmnop", 17, 16);
        assert!(row.contains("> hijklmnop "), "{row}");
        assert_eq!(x, 11);
    }

    #[test]
    fn no_room_draws_nothing() {
        let (popup, _) = draw_sized(&many(3), 80, 4);
        assert!(!popup.contains(Position::new(3, 1)));
    }
}
