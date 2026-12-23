//! A page of text to read: `/config`, `/skills`, `/mcp` and the output of a background task. The message area's own
//! code lays it out, scrolls it and selects in it; this puts that in the palette's box

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::Widget;

use super::{Modal, PageAction, Place};
use crate::ui::messages::{MessageList, MouseResult};
use crate::ui::tasks::TaskText;

/// Lines per wheel notch, as in the message area
const WHEEL_LINES: u16 = 3;

pub struct TextPage {
    title: String,
    text: MessageList,
    task: Option<Task>,
    /// Where the box was drawn last time
    area: Rect,
    /// The width of the text and its rows, as drawn last time: at the same width the box doesn't get smaller again
    rows: (u16, u16),
}

/// The background task it is about
struct Task {
    id: u64,
    running: bool,
    /// The user pressed S
    stopping: bool,
}

impl TextPage {
    pub fn new(title: &str, markdown: String) -> Self {
        Self {
            title: title.to_string(),
            text: MessageList::page(markdown),
            task: None,
            area: Rect::default(),
            rows: (0, 0),
        }
    }

    pub fn task(id: u64, text: TaskText) -> Self {
        Self {
            title: format!("Tasks › Task {id}"),
            task: Some(Task {
                id,
                running: text.running,
                stopping: false,
            }),
            text: MessageList::task_page(text),
            area: Rect::default(),
            rows: (0, 0),
        }
    }

    /// The task as it is now
    pub fn update_task(&mut self, id: u64, text: TaskText) {
        if let Some(task) = self.task.as_mut().filter(|task| task.id == id) {
            task.running = text.running;
            self.text.update_task_page(text);
        }
    }

    /// It is about this task, which runs
    pub fn running_task(&self) -> Option<u64> {
        let task = self.task.as_ref().filter(|task| task.running);
        task.map(|task| task.id)
    }

    pub fn stopping(&mut self, id: u64) {
        if let Some(task) = self.task.as_mut().filter(|task| task.id == id) {
            task.stopping = true;
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.task.as_ref().is_some_and(|task| task.stopping)
    }

    /// Ctrl+C isn't here: it's a global key and App takes it first
    pub fn handle_key(&mut self, key: KeyEvent) -> PageAction {
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        match key.code {
            KeyCode::Up => self.text.scroll_up_by(1),
            KeyCode::Down => self.text.scroll_down_by(1),
            KeyCode::Char('p') if ctrl => self.text.scroll_up_by(1),
            KeyCode::Char('n') if ctrl => self.text.scroll_down_by(1),
            KeyCode::PageUp => self.text.page_up(),
            KeyCode::PageDown => self.text.page_down(),
            KeyCode::Esc => return PageAction::Close,
            KeyCode::Char('s' | 'S') if !ctrl && !self.is_stopping() => {
                if let Some(id) = self.running_task() {
                    return PageAction::Stop(id);
                }
            }
            _ => {}
        }
        PageAction::None
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> PageAction {
        if let MouseResult::Copy(text) = self.text.handle_mouse(mouse) {
            return PageAction::Copy(text);
        }
        if self.contains(Position::new(mouse.column, mouse.row)) {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.text.scroll_up_by(WHEEL_LINES),
                MouseEventKind::ScrollDown => self.text.scroll_down_by(WHEEL_LINES),
                _ => {}
            }
        }
        PageAction::None
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.text.is_dragging() || self.text.is_selecting()
    }

    /// Whether what the mouse is over (or dragging) is text to select, not the scrollbar or the frame
    pub fn on_text(&self, pos: Position) -> bool {
        self.text.is_selecting() || (!self.text.is_dragging() && self.text.on_text(pos))
    }

    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.text.hide();
    }

    pub fn next_tick(&self) -> Option<Duration> {
        self.text.next_tick()
    }

    pub fn on_tick(&mut self) {
        self.text.on_tick();
    }

    pub fn render(&mut self, place: Place, esc: &str, buf: &mut Buffer) {
        // Output that grows moves the bottom border down. Output that shrinks (its beginning is cut, a progress line is
        // gone) doesn't move it up, so it isn't there and back every second
        let width = place.text_columns();
        let rows = self.text.rows(width);
        self.rows = match self.rows {
            (same, tallest) if same == width => (width, rows.max(tallest)),
            _ => (width, rows),
        };
        let Some(modal) = Modal::open_text(place, &self.title, self.rows.1, buf) else {
            return self.hide();
        };
        self.area = modal.area;
        let stop = match self.running_task() {
            Some(_) if !self.is_stopping() => " · S stop task",
            _ => "",
        };
        modal.note(&format!("↑↓ scroll · drag to copy{stop} · Esc {esc}"), buf);
        self.text.render(modal.body, buf);
        if let Some(percent) = self.text.percent() {
            modal.position(&format!("{percent}%"), buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{PLACE, place, text};
    use super::*;
    use ratatui::crossterm::event::MouseButton;

    fn page(paragraphs: usize) -> TextPage {
        let text: Vec<String> = (0..paragraphs)
            .map(|i| format!("**`name-{i:02}`**  \n`about {i:02}`"))
            .collect();
        TextPage::new("Skills", text.join("\n\n"))
    }

    fn draw(page: &mut TextPage, place: Place) -> Vec<String> {
        let mut buf = Buffer::empty(place.screen);
        page.render(place, "back", &mut buf);
        text(&buf)
    }

    fn press(page: &mut TextPage, code: KeyCode) {
        page.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn mouse(page: &mut TextPage, kind: MouseEventKind, column: u16, row: u16) -> PageAction {
        page.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn it_starts_at_the_top_and_keys_and_the_wheel_scroll_it() {
        let mut page = page(20);
        let rows = draw(&mut page, PLACE);
        assert!(rows[0].starts_with("  ╭─ Command Palette › Skills ─"));
        // 14 rows of text: no filter line. 59 lines in all, without an empty one at the end
        assert!(rows[1].starts_with("  │  name-00 "), "{rows:#?}");
        assert!(rows[14].starts_with("  │  about 04 "), "{rows:#?}");
        assert!(rows[16].contains("↑↓ scroll · drag to copy · Esc back"));
        assert!(rows[17].trim_end().ends_with("─ 0% ─╯"), "{rows:#?}");
        press(&mut page, KeyCode::Up);
        draw(&mut page, PLACE);
        press(&mut page, KeyCode::Down);
        assert!(draw(&mut page, PLACE)[1].contains("about 00"));
        press(&mut page, KeyCode::Up);
        press(&mut page, KeyCode::PageDown);
        assert!(draw(&mut page, PLACE)[1].contains("about 04"));
        mouse(&mut page, MouseEventKind::ScrollUp, 10, 5);
        assert!(draw(&mut page, PLACE)[1].contains("about 03"));
        // Not outside the box
        mouse(&mut page, MouseEventKind::ScrollUp, 10, 22);
        assert!(draw(&mut page, PLACE)[1].contains("about 03"));
        for _ in 0..9 {
            press(&mut page, KeyCode::PageDown);
        }
        let rows = draw(&mut page, PLACE);
        assert!(rows[14].contains("about 19"), "{rows:#?}");
        assert!(rows[17].trim_end().ends_with("─ 100% ─╯"), "{rows:#?}");
    }

    #[test]
    fn an_empty_line_at_the_top_stays_there() {
        let mut page = page(20);
        let top = |page: &mut TextPage, code| {
            press(page, code);
            draw(page, PLACE)[1].clone()
        };
        draw(&mut page, PLACE);
        assert!(top(&mut page, KeyCode::Down).contains("about 00"));
        let empty = top(&mut page, KeyCode::Down);
        assert!(!empty.contains(char::is_alphanumeric), "{empty}");
        assert!(top(&mut page, KeyCode::Down).contains("name-01"));
        assert_eq!(top(&mut page, KeyCode::Up), empty);
        assert!(top(&mut page, KeyCode::Up).contains("about 00"));
    }

    #[test]
    fn text_that_fits_has_no_scrollbar_and_no_position() {
        let mut page = page(5);
        let rows = draw(&mut page, PLACE);
        assert!(!rows.concat().contains(['█', '%']), "{rows:#?}");
    }

    #[test]
    fn resizing_keeps_what_was_at_the_top() {
        let words = "words of a long line that wraps ".repeat(20);
        let mut page = TextPage::new(
            "MCP",
            format!("`{words}`\n\n`HERE`{}", format!("\n\n`{words}`").repeat(9)),
        );
        draw(&mut page, PLACE);
        // At the top it stays at the top, whatever the size
        for (width, height) in [(40, 24), (120, 40), (80, 12)] {
            let rows = draw(&mut page, place(width, height));
            let first = rows.iter().position(|r| r.contains('╭')).unwrap() + 1;
            assert!(rows[first].contains("│  words of a"), "{rows:#?}");
        }
        while !draw(&mut page, PLACE)[1].contains("HERE") {
            press(&mut page, KeyCode::Down);
        }
        for (width, height) in [(60, 24), (120, 40), (80, 24)] {
            let rows = draw(&mut page, place(width, height));
            let first = rows.iter().position(|r| r.contains('╭')).unwrap() + 1;
            assert!(rows[first].contains("HERE"), "{rows:#?}");
        }
    }

    #[test]
    fn dragging_selects_and_the_scrollbar_drags() {
        let mut page = page(20);
        draw(&mut page, PLACE);
        let left = MouseButton::Left;
        mouse(&mut page, MouseEventKind::Down(left), 5, 1);
        // Outside the box it's still the page's
        mouse(&mut page, MouseEventKind::Drag(left), 79, 2);
        assert!(page.is_dragging());
        let PageAction::Copy(text) = mouse(&mut page, MouseEventKind::Up(left), 79, 2) else {
            panic!("nothing copied");
        };
        assert_eq!(text, "name-00\nabout 00");
        assert!(!page.is_dragging());
        // The scrollbar is in the last column inside the border
        assert!(page.on_text(Position::new(10, 5)) && !page.on_text(Position::new(75, 5)));
        mouse(&mut page, MouseEventKind::Down(left), 75, 14);
        assert!(page.is_dragging());
        assert!(draw(&mut page, PLACE)[14].contains("about 19"));
        page.hide();
        assert!(!page.is_dragging() && !page.contains(Position::new(10, 5)));
    }

    /// The box, for so many rows of text
    fn area(rows: usize, place: Place) -> Rect {
        let mut page = TextPage::new("Skills", format!("```\n{}```", "x\n".repeat(rows)));
        draw(&mut page, place);
        page.area
    }

    #[test]
    fn it_is_as_tall_as_its_text_down_to_the_input_box() {
        // 3 cells on each side, up to 120
        assert_eq!(area(5, place(100, 40)), Rect::new(3, 1, 94, 9));
        assert_eq!(area(5, place(200, 60)), Rect::new(40, 1, 120, 9));
        // The input box begins in row 35
        assert_eq!(area(29, place(100, 40)).bottom(), 34);
        assert_eq!(area(30, place(100, 40)).bottom(), 34);
        assert_eq!(area(99, place(100, 40)).bottom(), 34);
        // No smaller than the command list
        assert_eq!(area(99, PLACE), Rect::new(2, 0, 76, 18));
        assert_eq!(area(5, PLACE), Rect::new(2, 0, 76, 9));
        // A tall input box: over it, but only when the text needs the room
        let tall = Place {
            above_input: 10,
            ..place(100, 40)
        };
        assert_eq!(area(5, tall), Rect::new(3, 0, 94, 9));
        assert_eq!(area(99, tall), Rect::new(3, 0, 94, 18));
    }

    #[test]
    fn output_that_changes_only_moves_the_bottom_border_down() {
        let text = |lines: usize| TaskText {
            command: "make".into(),
            state: ("running".into(), String::new()),
            running: true,
            saved: false,
            output: vec!["行 line"; lines].join("\n"),
        };
        let mut page = TextPage::task(1, text(2));
        let mut area = |lines, place| {
            page.update_task(1, text(lines));
            draw(&mut page, place);
            page.area
        };
        let large = place(100, 40);
        let first = area(2, large);
        let more = area(8, large);
        assert_eq!(more.height, first.height + 6);
        assert_eq!(
            (more.x, more.y, more.width),
            (first.x, first.y, first.width)
        );
        // Less of it: no change
        assert_eq!(area(3, large), more);
        assert_eq!(area(500, large).bottom(), 34);
        // Another width lays it out anew
        assert_eq!(area(2, place(90, 40)).height, first.height);
    }

    #[test]
    fn any_size_draws_inside_the_screen() {
        for width in 1..90 {
            for height in 1..30 {
                let mut page = page(20);
                draw(&mut page, place(width, height));
                let screen = Rect::new(0, 0, width, height);
                assert_eq!(page.area.intersection(screen), page.area);
            }
        }
    }
}
