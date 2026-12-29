//! A page of text to read: `/config`, `/skills`, `/mcp`, `/diff` and the output of a background task. The message area's
//! own code lays it out, scrolls it and selects in it; this puts that in the palette's box

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::Widget;

use super::{Modal, PageAction, Place};
use crate::session::Diff;
use crate::ui::messages::{MessageList, MouseResult};
use crate::ui::tasks::TaskText;

/// Lines per wheel notch, as in the message area
const WHEEL_LINES: u16 = 3;

pub struct TextPage {
    title: String,
    /// Boxed, as it is much larger than what the other pages hold
    text: Box<MessageList>,
    task: Option<Task>,
    /// Where the box was drawn last time
    area: Rect,
    /// The box is as tall as there is room for, whatever the text. For a task that ran when the page was opened: neither
    /// its output nor its end moves the box
    full: bool,
}

/// The background task it is about
struct Task {
    id: u64,
    is_agent: bool,
    running: bool,
    /// The user pressed S
    stopping: bool,
}

impl TextPage {
    pub fn new(title: &str, markdown: String) -> Self {
        Self {
            title: title.to_string(),
            text: Box::new(MessageList::page(markdown)),
            task: None,
            area: Rect::default(),
            full: false,
        }
    }

    pub fn task(id: u64, text: TaskText) -> Self {
        let full = text.running;
        Self {
            title: match text.agent {
                Some(_) => format!("Tasks › Agent {id}"),
                None => format!("Tasks › Task {id}"),
            },
            task: Some(Task {
                id,
                is_agent: text.agent.is_some(),
                running: text.running,
                stopping: false,
            }),
            text: Box::new(MessageList::task_page(text)),
            area: Rect::default(),
            full,
        }
    }

    pub fn diff(diff: Box<Diff>) -> Self {
        Self {
            text: Box::new(MessageList::diff_page(diff)),
            ..Self::new("Changes", String::new())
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
        let rows = match self.full {
            true => u16::MAX,
            false => self.text.rows(place.text_columns()),
        };
        let Some(modal) = Modal::open_text(place, &self.title, rows, buf) else {
            return self.hide();
        };
        self.area = modal.area;
        let is_agent = self.task.as_ref().is_some_and(|task| task.is_agent);
        let what = match (self.running_task(), is_agent) {
            (Some(_), true) if !self.is_stopping() => " · S stop agent",
            (Some(_), false) if !self.is_stopping() => " · drag to copy · S stop task",
            _ => " · drag to copy",
        };
        modal.note(&format!("↑↓ scroll{what} · Esc {esc}"), buf);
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
    fn it_is_as_tall_as_its_text_and_centred_above_the_input_box() {
        // 3 cells on each side, up to 120
        assert_eq!(area(5, place(100, 40)), Rect::new(3, 13, 94, 9));
        // The input box begins in row 60: 25 or 26 rows on each side
        assert_eq!(area(5, place(190, 65)), Rect::new(35, 25, 120, 9));
        // At its tallest from the second row to one above the input box
        let full = Rect::new(3, 1, 94, 33);
        assert_eq!(area(29, place(100, 40)), full);
        assert_eq!(area(99, place(100, 40)), full);
        assert_eq!(area(99, place(190, 65)), Rect::new(35, 1, 120, 58));
        // No smaller than the command list
        assert_eq!(area(99, PLACE), Rect::new(2, 0, 76, 18));
        assert_eq!(area(5, PLACE), Rect::new(2, 5, 76, 9));
        // A tall input box: over it, but only when the text needs the room
        let tall = Place {
            above_input: 10,
            ..place(100, 40)
        };
        assert_eq!(area(5, tall), Rect::new(3, 0, 94, 9));
        assert_eq!(area(99, tall), Rect::new(3, 11, 94, 18));
        // The same page in a terminal of another size
        let mut page = page(3);
        for (width, height) in [(190, 65), (100, 35), (190, 65)] {
            draw(&mut page, place(width, height));
            let above = page.area.y;
            let below = height - 5 - page.area.bottom();
            assert!(below - above <= 1 && above > 5, "{:?}", page.area);
        }
    }

    #[test]
    fn a_running_tasks_box_never_moves() {
        let text = |lines: usize, running| TaskText {
            command: "make".into(),
            state: ("running".into(), String::new()),
            running,
            saved: false,
            output: vec!["行 line"; lines].join("\n"),
            agent: None,
        };
        let large = place(190, 65);
        let mut page = TextPage::task(1, text(0, true));
        // As tall as there is room for from the start, while it runs and after it
        for (lines, running) in [(0, true), (8, true), (500, true), (3, true), (4, false)] {
            page.update_task(1, text(lines, running));
            draw(&mut page, large);
            assert_eq!(page.area, Rect::new(35, 1, 120, 58), "{lines} lines");
        }
        draw(&mut page, place(100, 40));
        assert_eq!(page.area, Rect::new(3, 1, 94, 33));
        // Opened after its end it is like any other text
        let mut page = TextPage::task(1, text(4, false));
        draw(&mut page, large);
        assert!(page.area.height < 20 && page.area.y > 19, "{:?}", page.area);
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
