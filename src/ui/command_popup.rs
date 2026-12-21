//! The slash-command popup: while the input box's first line starts with "/", a small list above the input box offers
//! the matching commands, or a command's arguments after "/name ". Typing stays in the input box; App sends the popup
//! only the keys it takes (↑↓, Ctrl+P / Ctrl+N, Tab, Enter, Esc) and the mouse.
//!
//! The rows themselves come from commands.rs each time (they follow the text); this keeps what has to last between
//! frames: the selection, the scroll position, whether Esc closed it, and where it was drawn

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::commands::Item;
use super::theme::{ACCENT, MODEL_LABEL, MUTED, PICKER};

/// Show at most this many rows; longer lists scroll inside the popup
const MAX_ROWS: usize = 8;
/// Rows the wheel scrolls per notch
const WHEEL_ROWS: isize = 3;
/// Blank cells between the name and its description
const GAP: &str = "  ";
/// The keys, on the bottom border
const KEYS: &str = " Tab complete · Enter run · Esc close ";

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
            // An argument list starts on the value in use, so Enter right away changes nothing
            self.selected = items.iter().position(|item| item.current).unwrap_or(0);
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
    /// same row returns that item (an index into the items) for App to complete or run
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

    /// Draw the open popup just above the input box (`input`), over the bottom of the message area, starting at
    /// the input box's left edge. Call sync first; with no items, or no room for a row, nothing is drawn
    pub fn render(&mut self, items: &[Item], input: Rect, screen: Rect, buf: &mut Buffer) {
        self.area = Rect::default();
        self.list = Rect::default();
        // Room above the input box: the border rows and at least one item, or nothing
        let room = input.y.saturating_sub(screen.y);
        let available = screen.right().saturating_sub(input.x);
        if items.is_empty() || room < 3 || available < 6 {
            return;
        }
        let height = (items.len().min(MAX_ROWS) as u16 + 2).min(room);
        self.visible = usize::from(height - 2);

        // Keep the selection in view
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.visible {
            self.scroll = self.selected + 1 - self.visible;
        }
        self.scroll = self.scroll.min(items.len().saturating_sub(self.visible));

        // The name column fits the longest name of all items, so it doesn't jump while scrolling
        let label_width = items
            .iter()
            .map(|item| item.label.width())
            .max()
            .unwrap_or(0);
        let marks = items.iter().any(|item| item.current);
        let rows: Vec<Line> = (self.scroll..items.len().min(self.scroll + self.visible))
            .map(|entry| row_line(&items[entry], entry == self.selected, label_width, marks))
            .collect();
        // More than fits: where the selection is, at the right of the bottom border
        let position = (items.len() > self.visible)
            .then(|| format!(" {}/{} ", self.selected + 1, items.len()));

        // As wide as the widest row or the bottom border's text, plus border and padding; never off screen
        let content = rows.iter().map(Line::width).max().unwrap_or(0);
        let bottom = KEYS.width() + position.as_ref().map_or(0, |p| p.width());
        let width = ((content + 4).max(bottom + 2) as u16).min(available);
        let area = Rect::new(input.x, input.y - height, width, height);

        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(PICKER))
            .title_bottom(Span::styled(KEYS, Style::new().fg(MUTED)))
            .padding(Padding::horizontal(1));
        if let Some(position) = position {
            block = block.title_bottom(
                Line::from(Span::styled(position, Style::new().fg(MUTED))).right_aligned(),
            );
        }
        self.area = area;
        self.list = block.inner(area);
        // It sits over the message area: wipe what's under it first so no message text shows through
        Clear.render(area, buf);
        // No wrapping: long rows are cut, so every row stays one line and the mouse math holds
        Paragraph::new(rows).block(block).render(area, buf);
    }
}

/// One row: "› /model   Switch model", or for an argument "› ● anthropic/claude-opus-5-5".
/// The part that matches what was typed is in the accent colour; the selected row is bold
fn row_line(item: &Item, selected: bool, label_width: usize, marks: bool) -> Line<'static> {
    let mut spans = Vec::new();
    let mut label = Style::new();
    if selected {
        spans.push(Span::styled("› ", Style::new().fg(ACCENT).bold()));
        label = label.add_modifier(Modifier::BOLD);
    } else {
        spans.push(Span::raw("  "));
    }
    if marks {
        spans.push(match item.current {
            true => Span::styled("● ", Style::new().fg(ACCENT)),
            false => Span::raw("  "),
        });
    }
    // Split the label at the matched char range
    let chars: Vec<char> = item.label.chars().collect();
    let end = item.matched.end.min(chars.len());
    let start = item.matched.start.min(end);
    let part = |range: std::ops::Range<usize>| chars[range].iter().collect::<String>();
    for (text, style) in [
        (part(0..start), label),
        (part(start..end), label.fg(ACCENT)),
        (part(end..chars.len()), label),
    ] {
        if !text.is_empty() {
            spans.push(Span::styled(text, style));
        }
    }
    if let Some(description) = item.description {
        let pad = label_width.saturating_sub(item.label.width());
        spans.push(Span::raw(format!("{}{GAP}", " ".repeat(pad))));
        spans.push(Span::styled(description, Style::new().fg(MODEL_LABEL)));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, matched: std::ops::Range<usize>, current: bool) -> Item {
        Item {
            label: label.into(),
            description: None,
            matched,
            current,
            completion: format!("/x {label}"),
        }
    }

    fn many(n: usize) -> Vec<Item> {
        (0..n)
            .map(|i| item(&format!("value-{i:02}"), 0..0, false))
            .collect()
    }

    /// Draw above an input box at row 20 of an 80×24 screen, one string per row
    fn draw(popup: &mut CommandPopup, items: &[Item]) -> Vec<String> {
        let screen = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(screen);
        popup.render(items, Rect::new(0, 20, 80, 4), screen, &mut buf);
        (0..24)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn a_new_line_starts_on_the_current_value_and_esc_holds_until_it_changes() {
        let mut popup = CommandPopup::default();
        let items = vec![item("a", 0..0, false), item("b", 0..0, true)];
        assert!(popup.sync("/x ", &items));
        assert_eq!(popup.selected(), 1);
        popup.step(1);
        assert_eq!(popup.selected(), 0);
        popup.step(-1);
        assert_eq!(popup.selected(), 1);
        popup.dismiss();
        assert!(!popup.sync("/x ", &items));
        // Typing reopens it
        assert!(popup.sync("/x b", &items[1..]));
        assert!(!popup.sync("/x bz", &[]));
    }

    #[test]
    fn at_most_eight_rows_and_the_selection_stays_in_view() {
        let mut popup = CommandPopup::default();
        let items = many(12);
        popup.sync("/x ", &items);
        let rows = draw(&mut popup, &items);
        // 8 rows + 2 borders, ending right above the input box
        assert!(rows[10].starts_with("╭─"), "{rows:#?}");
        assert!(rows[11].starts_with("│ › value-00"), "{rows:#?}");
        assert!(rows[18].contains("value-07"));
        assert!(rows[19].starts_with("╰ Tab complete · Enter run · Esc close"));
        assert!(rows[19].contains(" 1/12 "), "{rows:#?}");
        // Up wraps to the last one and the list scrolls to it
        popup.step(-1);
        let rows = draw(&mut popup, &items);
        assert!(rows[18].contains("› value-11"), "{rows:#?}");
        assert!(rows[11].contains("value-04"));
        // The wheel scrolls and pulls the selection along
        let wheel = |kind| MouseEvent {
            kind,
            column: 5,
            row: 12,
            modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
        };
        popup.handle_mouse(wheel(MouseEventKind::ScrollUp));
        assert_eq!(popup.selected(), 8);
    }

    #[test]
    fn the_width_fits_the_content_and_the_screen() {
        let mut popup = CommandPopup::default();
        let items = vec![item(&"x".repeat(100), 0..0, false)];
        popup.sync("/x ", &items);
        let rows = draw(&mut popup, &items);
        assert!(
            rows[17].starts_with("╭") && rows[17].ends_with("╮"),
            "{rows:#?}"
        );
        let items = vec![item("short", 0..0, false)];
        popup.sync("/x s", &items);
        let rows = draw(&mut popup, &items);
        // The keys on the bottom border set the width here
        assert_eq!(rows[19].trim_end(), format!("╰{KEYS}╯"), "{rows:#?}");
    }

    #[test]
    fn the_match_is_highlighted() {
        let mut popup = CommandPopup::default();
        let items = vec![item("anthropic/claude", 10..13, false)];
        popup.sync("/x cla", &items);
        draw(&mut popup, &items);
        let screen = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(screen);
        popup.render(&items, Rect::new(0, 20, 80, 4), screen, &mut buf);
        // "│ › " then the label from column 4: "cla" at 14..17
        assert_ne!(buf[(13, 18)].fg, ACCENT);
        assert_eq!(buf[(14, 18)].fg, ACCENT);
        assert_eq!(buf[(16, 18)].fg, ACCENT);
        assert_ne!(buf[(17, 18)].fg, ACCENT);
    }

    #[test]
    fn no_room_draws_nothing() {
        let mut popup = CommandPopup::default();
        let items = many(3);
        popup.sync("/x ", &items);
        let screen = Rect::new(0, 0, 80, 4);
        let mut buf = Buffer::empty(screen);
        popup.render(&items, Rect::new(0, 2, 80, 2), screen, &mut buf);
        assert!(!popup.contains(Position::new(1, 1)));
    }
}
