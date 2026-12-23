//! What every list in the palette has in common: the highlighted row, scrolling, and the mouse. The rows themselves
//! belong to whoever draws them; a row is an index into them

use std::ops::Range;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

/// Rows the wheel scrolls per notch
const WHEEL_ROWS: isize = 3;

#[derive(Default)]
pub struct List {
    /// The highlighted row
    selected: usize,
    /// The first row shown
    scroll: usize,
    len: usize,
    /// How many rows fit when last drawn; page keys and the wheel go by it
    visible: usize,
    /// The left button was pressed on this row. Only counts as a click if released on the same one
    pressed: Option<usize>,
    /// Where it was drawn last time, for the mouse. Empty while hidden
    area: Rect,
}

impl List {
    /// Other rows are shown: start over with this one highlighted
    pub fn reset(&mut self, len: usize, selected: usize) {
        self.scroll = 0;
        self.pressed = None;
        self.selected = selected;
        self.set_len(len);
    }

    /// The rows were brought up to date; this one is highlighted now. The view stays where it is
    pub fn update(&mut self, len: usize, selected: usize) {
        self.selected = selected;
        self.set_len(len);
    }

    pub fn set_len(&mut self, len: usize) {
        self.len = len;
        self.selected = self.selected.min(len.saturating_sub(1));
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Nothing on screen, so nothing for the mouse either
    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.pressed = None;
    }

    /// ↑↓, Ctrl+P / Ctrl+N: one row, wrapping around at both ends. Returns whether the key was one of these
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let plain = key.modifiers.is_empty();
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        match key.code {
            KeyCode::Up if plain => self.step(-1),
            KeyCode::Down if plain => self.step(1),
            KeyCode::Char('p') if ctrl => self.step(-1),
            KeyCode::Char('n') if ctrl => self.step(1),
            _ => return false,
        }
        true
    }

    pub fn step(&mut self, delta: isize) {
        let len = self.len as isize;
        if len > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        }
    }

    /// A page (the rows that fit) up or down, stopping at the ends rather than wrapping
    pub fn page(&mut self, direction: isize) {
        let last = self.len.saturating_sub(1) as isize;
        let target = self.selected as isize + direction * self.visible as isize;
        self.selected = target.clamp(0, last) as usize;
    }

    /// Mouse: moving over a row highlights it, the wheel over the palette (`area`) scrolls, and a press and release on
    /// the same row returns that row
    pub fn handle_mouse(&mut self, mouse: MouseEvent, area: Rect) -> Option<usize> {
        let pos = Position::new(mouse.column, mouse.row);
        let row = self.row_at(pos);
        match mouse.kind {
            MouseEventKind::Moved => {
                if let Some(row) = row {
                    self.selected = row;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => self.pressed = row,
            // Pressing, dragging to another row and releasing means the user changed their mind
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pressed.take();
                if row.is_some() && pressed == row {
                    self.selected = row?;
                    return row;
                }
            }
            MouseEventKind::ScrollUp if area.contains(pos) => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown if area.contains(pos) => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
        None
    }

    /// The row drawn at pos, if any
    pub fn row_at(&self, pos: Position) -> Option<usize> {
        if !self.area.contains(pos) {
            return None;
        }
        let row = self.scroll + usize::from(pos.y - self.area.y);
        (row < self.len).then_some(row)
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

    /// It's being drawn in `area`: which rows to show, one per line, with the highlighted one in view and no blank
    /// lines the list could fill
    pub fn show(&mut self, area: Rect) -> Range<usize> {
        self.area = area;
        self.visible = usize::from(area.height);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.visible {
            self.scroll = self.selected + 1 - self.visible;
        }
        self.scroll = self.scroll.min(self.len.saturating_sub(self.visible));
        self.scroll..self.len.min(self.scroll + self.visible)
    }

    /// The line of `area` that `row` is drawn on. Only for the rows `show` returned
    pub fn line(&self, row: usize) -> Rect {
        Rect {
            y: self.area.y + (row - self.scroll) as u16,
            height: 1,
            ..self.area
        }
    }

    /// Which row it's on, "3/26", when not all of them fit
    pub fn position(&self) -> Option<String> {
        (self.len > self.visible).then(|| format!("{}/{}", self.selected + 1, self.len))
    }
}
