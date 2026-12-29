//! The command list of the command palette: while the input box's first line starts with "/", it offers the matching
//! commands. Choosing one runs it; those with a page of their own open it over the list (palette.rs). The text stays
//! in the input box, which shows nothing meanwhile, and the list's filter line mirrors it; App sends the list only the keys it takes (↑↓,
//! Ctrl+P / Ctrl+N, Tab, Enter, Esc) and the mouse.
//!
//! The rows themselves come from commands.rs each time (they follow the text); this keeps what has to last between
//! frames: the selection, the scroll position, whether Esc closed it, and where it was drawn

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::commands::Item;
use super::palette::{Filter, List, Modal, Place, RowStyle, Title};

/// Cells for the right-aligned category, and the gap between it and the name
const CATEGORY_WIDTH: usize = 9;
const CATEGORY_GAP: usize = 2;
/// The category goes when a row has fewer cells than this
const MIN_CATEGORY_WIDTH: u16 = 24;

#[derive(Default)]
pub struct CommandPopup {
    /// The first line the selection belongs to. When it changes the selection starts over and Esc no longer holds
    line: String,
    list: List,
    /// How many items there were at the last sync
    len: usize,
    /// Esc closed it for this line; typing anything reopens it
    dismissed: bool,
    /// Why the last choice didn't work, on the bottom line. Moving or typing clears it
    error: Option<String>,
    /// Where the whole palette was drawn last time, for the mouse. Empty while it isn't on screen
    area: Rect,
}

impl CommandPopup {
    /// Bring the popup up to date with the input box's first line and the rows for it. Returns whether it's open:
    /// there are rows and Esc hasn't closed it for this line
    pub fn sync(&mut self, line: &str, items: &[Item]) -> bool {
        self.len = items.len();
        if line != self.line {
            self.line = line.to_string();
            self.dismissed = false;
            self.error = None;
            self.list.reset(self.len, 0);
        }
        self.list.set_len(self.len);
        let open = self.len > 0 && !self.dismissed;
        if !open {
            self.hide();
        }
        open
    }

    /// It isn't on screen, or a page or the approval panel took its place: nothing for the mouse to hit. The
    /// selection stays, for when it is back
    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.list.hide();
    }

    /// The highlighted item, an index into the items given to sync
    pub fn selected(&self) -> usize {
        self.list.selected()
    }

    /// Whether Esc closed it for this line
    pub fn is_dismissed(&self, line: &str) -> bool {
        self.dismissed && self.line == line
    }

    /// Esc: close it, for text that stays in the input box
    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.error = None;
        self.hide();
    }

    /// Say on the bottom line why the choice didn't work
    pub fn fail(&mut self, error: String) {
        self.error = Some(error);
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// A key that moves the selection. Returns false when it isn't one
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let moved = self.list.handle_key(key);
        if moved {
            self.error = None;
        }
        moved
    }

    /// Mouse: moving over a row highlights it, the wheel over the popup scrolls it, and a press and release on the
    /// same row returns that item (an index into the items) for App to run
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<usize> {
        let before = self.list.selected();
        let clicked = self.list.handle_mouse(mouse, self.area);
        if self.list.selected() != before {
            self.error = None;
        }
        clicked
    }

    /// Whether the mouse is over the popup
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether the mouse is over a row: rows can be clicked, so App shows the hand pointer
    pub fn on_row(&self, pos: Position) -> bool {
        self.list.row_at(pos).is_some()
    }

    /// Draw the open palette. `cursor` is the input box's: a column in the line given to sync, in characters. Call
    /// sync first. Returns where the cursor goes; with no items or no room, nothing is drawn
    pub fn render(
        &mut self,
        items: &[Item],
        cursor: usize,
        place: Place,
        buf: &mut Buffer,
    ) -> Option<Position> {
        self.hide();
        if items.is_empty() {
            return None;
        }
        let filter = Filter {
            text: self.line.strip_prefix('/').unwrap_or(&self.line),
            cursor: cursor.saturating_sub(1),
        };
        let modal = Modal::open(place, Title::Commands, filter, self.error.as_deref(), buf)?;
        self.area = modal.area;
        let category = modal.body.width >= MIN_CATEGORY_WIDTH;
        for entry in self.list.show(modal.body) {
            let line = self.list.line(entry);
            let look = RowStyle::new(entry == self.selected(), line, buf);
            row_line(&items[entry], look, category, line.width).render(line, buf);
        }
        modal.note(&items[self.selected()].description, buf);
        if let Some(position) = self.list.position() {
            modal.position(&position, buf);
        }
        modal.cursor
    }
}

/// One row: "   agent  model"
fn row_line(item: &Item, look: RowStyle, category: bool, width: u16) -> Line<'static> {
    let mut spans = Vec::new();
    // A cell stays free at the end of the bar
    let mut used = 1;
    if category {
        let pad = CATEGORY_WIDTH.saturating_sub(item.category.width());
        spans.push(Span::raw(" ".repeat(pad)));
        let hit = 0..item.category_matched;
        spans.extend(look.text(item.category, CATEGORY_WIDTH, look.quiet(), hit));
        spans.push(Span::raw(" ".repeat(CATEGORY_GAP)));
        used += CATEGORY_WIDTH + CATEGORY_GAP;
    } else {
        spans.push(Span::raw(" "));
        used += 1;
    }
    let room = usize::from(width).saturating_sub(used);
    spans.extend(look.text(item.name(), room, look.name(), item.matched.clone()));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::tests::{PLACE, SCREEN, place, text};
    use crate::ui::palette::{MIN_HEIGHT, MIN_WIDTH};
    use crate::ui::theme::{ACCENT, ERROR, ON_ACCENT};
    use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEventKind};
    use ratatui::style::{Modifier, Style};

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

    fn step(popup: &mut CommandPopup, code: KeyCode) {
        assert!(popup.handle_key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// How many rows of the list are on screen
    fn visible(popup: &CommandPopup) -> usize {
        let area = popup.area;
        (area.top()..area.bottom())
            .filter(|&y| popup.on_row(Position::new(area.x + 3, y)))
            .count()
    }

    fn of(total: usize) -> Place {
        Place { total, ..PLACE }
    }

    fn draw(popup: &mut CommandPopup, items: &[Item]) -> Vec<String> {
        let mut buf = Buffer::empty(SCREEN);
        popup.render(items, 1, of(items.len()), &mut buf);
        text(&buf)
    }

    /// Draw on a screen of this size, with the message area above a 5-row input box
    fn draw_sized(items: &[Item], width: u16, height: u16) -> (CommandPopup, Vec<String>) {
        let mut popup = CommandPopup::default();
        popup.sync("/", items);
        let total = items.len();
        let place = Place {
            total,
            ..place(width, height)
        };
        let mut buf = Buffer::empty(place.screen);
        popup.render(items, 1, place, &mut buf);
        (popup, text(&buf))
    }

    #[test]
    fn a_new_line_starts_on_the_first_row_and_esc_holds_until_it_changes() {
        let mut popup = CommandPopup::default();
        let items = many(2);
        assert!(popup.sync("/x", &items));
        assert_eq!(popup.selected(), 0);
        step(&mut popup, KeyCode::Down);
        assert_eq!(popup.selected(), 1);
        step(&mut popup, KeyCode::Down);
        assert_eq!(popup.selected(), 0);
        step(&mut popup, KeyCode::Up);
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
        step(&mut popup, KeyCode::Up);
        let rows = draw(&mut popup, &items);
        assert!(rows[14].contains("value-25") && rows[3].contains("value-14"));
        assert!(rows[16].contains("About value-25"));
        // The wheel scrolls and pulls the selection along
        popup.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 12,
            modifiers: KeyModifiers::NONE,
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
        popup.render(&items[..2], 2, PLACE, &mut buf);
        assert_eq!(popup.area, area);
        // All of them fit: no position. Below them there's nothing to click
        let rows = text(&buf);
        assert!(!rows[17].contains('/'), "{rows:#?}");
        assert!(popup.on_row(Position::new(10, 4)) && !popup.on_row(Position::new(10, 5)));
    }

    #[test]
    fn it_is_centred_above_the_input_box_or_on_the_screen_when_that_is_short() {
        let items = many(26);
        let (popup, _) = draw_sized(&items, 120, 45);
        assert_eq!(popup.area, Rect::new(22, 11, 76, 18));
        let (popup, _) = draw_sized(&items, 190, 65);
        assert_eq!(popup.area, Rect::new(57, 21, 76, 18));
        // 15 rows are above the input box here, too few for all of it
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
        assert_eq!(visible(&popup), 3);
        assert!(rows.iter().any(|row| row.contains("About")));
        let (popup, rows) = draw_sized(&items, 80, 8);
        assert_eq!(visible(&popup), 4);
        assert!(!rows.iter().any(|row| row.contains("About")));
        assert_eq!(visible(&draw_sized(&items, 80, 5).0), 1);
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
        popup.render(&items, 1, of(items.len()), &mut buf);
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
        popup.render(&items, 1, of(items.len()), &mut buf);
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
        popup.render(&items, 1, of(items.len()), &mut buf);
        let (left, top) = (popup.list.line(0).x, popup.list.line(0).y);
        // The bar is as wide as the list, on the first row only
        for x in left..popup.list.line(0).right() {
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
            let place = Place {
                total: 1,
                above_input: 24,
                screen,
            };
            let pos = popup.render(&items, cursor, place, &mut buf).unwrap();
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

    #[test]
    fn an_error_takes_the_descriptions_place_until_the_selection_moves() {
        let mut popup = CommandPopup::default();
        let items = many(26);
        popup.sync("/", &items);
        popup.fail("Wait until this reply finishes".into());
        // Drawing again and a sync with the same line keep it
        popup.sync("/", &items);
        let mut buf = Buffer::empty(SCREEN);
        popup.render(&items, 1, PLACE, &mut buf);
        let rows = text(&buf);
        assert!(
            rows[16].starts_with("  │  ✗ Wait until this reply finishes "),
            "{rows:#?}"
        );
        assert_eq!(buf[(5, 16)].fg, ERROR);
        step(&mut popup, KeyCode::Down);
        let rows = draw(&mut popup, &items);
        assert!(rows[16].starts_with("  │  About value-01 "), "{rows:#?}");
        popup.fail("no".into());
        popup.sync("/v", &items);
        assert_eq!(popup.error(), None);
    }
}
