//! The thread picker: `/resume` (or `capy -r` without an id) opens it in place of the input box, like the model
//! picker, listing this project's threads newest first.
//!
//! ↑↓ (or Ctrl+P / Ctrl+N) move the cursor, typing filters (title, id or model), Enter or a click opens the
//! highlighted thread, Esc closes the panel.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, MODEL_LABEL, MUTED, PICKER};

/// Show at most this many rows; longer lists scroll inside the panel
const MAX_ROWS: usize = 10;
/// Rows the wheel scrolls per notch
const WHEEL_ROWS: isize = 3;
/// Blank cells between columns
const GAP: &str = "  ";
/// Titles are cut to this many cells so the model column stays in view
const MAX_TITLE_WIDTH: usize = 48;

/// One thread, as plain strings. App fills these in from the listing when the picker opens
pub struct ThreadRow {
    /// The id's short form (ThreadId::short)
    pub short: String,
    /// "3h ago"
    pub when: String,
    pub title: String,
    /// provider/id of the thread's model
    pub model: String,
    /// Another process has it: what it is doing ("running", …)
    pub live: Option<&'static str>,
    /// The thread this TUI shows now
    pub current: bool,
}

/// What the user decided. Open carries the index of the row in the list given to new
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadAction {
    Open(usize),
    Cancel,
}

pub struct ThreadPicker {
    rows: Vec<ThreadRow>,
    filter: String,
    /// The rows that pass the filter, in display order (indices into rows)
    matches: Vec<usize>,
    /// The highlighted entry, an index into matches
    cursor: usize,
    /// The first entry of matches shown at the top of the list
    scroll: usize,
    /// How many rows fit when last drawn
    visible: usize,
    /// Press and release must be on the same row to open it
    pressed: Option<usize>,
    when_width: usize,
    title_width: usize,
    /// Where the whole panel and the list inside it were drawn last time, for the mouse
    area: Rect,
    list: Rect,
}

impl ThreadPicker {
    pub fn new(rows: Vec<ThreadRow>) -> Self {
        let when_width = rows.iter().map(|r| r.when.width()).max().unwrap_or(0);
        let title_width = rows
            .iter()
            .map(|r| r.title.width())
            .max()
            .unwrap_or(0)
            .min(MAX_TITLE_WIDTH);
        let mut picker = Self {
            matches: (0..rows.len()).collect(),
            rows,
            filter: String::new(),
            cursor: 0,
            scroll: 0,
            visible: MAX_ROWS,
            pressed: None,
            when_width,
            title_width,
            area: Rect::default(),
            list: Rect::default(),
        };
        picker.refilter();
        picker
    }

    /// Keys. Returns Some(action) when the user opens a thread or cancels.
    /// Ctrl+C isn't here: it's a global key and App takes it first
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<ThreadAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Char('p') if ctrl => self.step(-1),
            KeyCode::Char('n') if ctrl => self.step(1),
            KeyCode::PageUp => self.page(-1),
            KeyCode::PageDown => self.page(1),
            KeyCode::Enter => return self.selected().map(ThreadAction::Open),
            KeyCode::Esc => return Some(ThreadAction::Cancel),
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.refilter();
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
        None
    }

    /// Pasted text goes into the filter, on one line
    pub fn paste(&mut self, text: &str) {
        self.filter.extend(text.chars().filter(|c| !c.is_control()));
        self.refilter();
    }

    /// Moving over a row highlights it, press and release on the same row opens it, the wheel scrolls
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<ThreadAction> {
        let pos = Position::new(mouse.column, mouse.row);
        let row = self.entry_at(pos);
        match mouse.kind {
            MouseEventKind::Moved => {
                if let Some(entry) = row {
                    self.cursor = entry;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => self.pressed = row,
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(entry) = row
                    && self.pressed.take() == Some(entry)
                {
                    self.cursor = entry;
                    return self.selected().map(ThreadAction::Open);
                }
            }
            MouseEventKind::ScrollUp if self.area.contains(pos) => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown if self.area.contains(pos) => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
        None
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn on_row(&self, pos: Position) -> bool {
        self.entry_at(pos).is_some()
    }

    /// 2 border rows and one per thread, at most MAX_ROWS. It goes by all rows, so it doesn't jump while filtering
    pub fn height(&self) -> u16 {
        2 + self.rows.len().clamp(1, MAX_ROWS) as u16
    }

    /// The highlighted row (an index into rows); None when nothing matches
    fn selected(&self) -> Option<usize> {
        self.matches.get(self.cursor).copied()
    }

    fn entry_at(&self, pos: Position) -> Option<usize> {
        if !self.list.contains(pos) {
            return None;
        }
        let entry = self.scroll + usize::from(pos.y - self.list.y);
        (entry < self.matches.len()).then_some(entry)
    }

    fn step(&mut self, delta: isize) {
        let len = self.matches.len() as isize;
        if len > 0 {
            self.cursor = (self.cursor as isize + delta).rem_euclid(len) as usize;
        }
    }

    fn page(&mut self, direction: isize) {
        let last = self.matches.len().saturating_sub(1) as isize;
        let target = self.cursor as isize + direction * self.visible as isize;
        self.cursor = target.clamp(0, last) as usize;
    }

    fn scroll_by(&mut self, delta: isize) {
        let len = self.matches.len();
        let max = len.saturating_sub(self.visible) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as usize;
        if len > 0 {
            let bottom = (self.scroll + self.visible).min(len) - 1;
            self.cursor = self.cursor.clamp(self.scroll, bottom);
        }
    }

    /// Match the filter against title, id and model. The cursor stays on its row if that still matches
    fn refilter(&mut self) {
        let before = self.selected();
        let needle = self.filter.to_lowercase();
        self.matches = (0..self.rows.len())
            .filter(|&i| {
                let row = &self.rows[i];
                [&row.title, &row.short, &row.model]
                    .iter()
                    .any(|text| text.to_lowercase().contains(&needle))
            })
            .collect();
        self.cursor = before
            .and_then(|row| self.matches.iter().position(|&i| i == row))
            .unwrap_or(0);
        self.scroll = 0;
    }

    fn row_line(&self, entry: usize) -> Line<'static> {
        let row = &self.rows[self.matches[entry]];
        let mut spans = Vec::new();
        let title_style = if entry == self.cursor {
            spans.push(Span::styled("› ", Style::new().fg(ACCENT).bold()));
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            spans.push(Span::raw("  "));
            Style::new()
        };
        if row.current {
            spans.push(Span::styled("● ", Style::new().fg(ACCENT)));
        } else {
            spans.push(Span::raw("  "));
        }
        let quiet = Style::new().fg(MODEL_LABEL);
        spans.push(Span::styled(row.short.clone(), quiet));
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            pad(&row.when, self.when_width),
            quiet.add_modifier(Modifier::DIM),
        ));
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            pad(&fit(&row.title, self.title_width), self.title_width),
            title_style,
        ));
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(row.model.clone(), quiet));
        if let Some(live) = row.live {
            spans.push(Span::raw(GAP));
            spans.push(Span::styled(live, Style::new().fg(PICKER)));
        }
        Line::from(spans)
    }
}

impl Widget for &mut ThreadPicker {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let keys = " ↑↓ choose · Enter open · Esc cancel · type to filter ";
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(PICKER))
            .title(Span::styled(
                " Resume a thread ",
                Style::new().fg(PICKER).bold(),
            ))
            .title_bottom(Span::styled(keys, Style::new().fg(MUTED)))
            .padding(Padding::horizontal(1));
        if !self.filter.is_empty() {
            block = block.title_top(
                Line::from(vec![
                    Span::styled(" filter ", Style::new().fg(MUTED)),
                    Span::styled(format!("{} ", self.filter), Style::new().fg(PICKER).bold()),
                ])
                .right_aligned(),
            );
        }
        let inner = block.inner(area);
        self.area = area;
        self.list = inner;

        let len = self.matches.len();
        self.visible = usize::from(inner.height).max(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + self.visible {
            self.scroll = self.cursor + 1 - self.visible;
        }
        self.scroll = self.scroll.min(len.saturating_sub(self.visible));
        if len > self.visible {
            block = block.title_bottom(
                Line::from(Span::styled(
                    format!(" {}/{len} ", self.cursor + 1),
                    Style::new().fg(MUTED),
                ))
                .right_aligned(),
            );
        }
        let lines: Vec<Line> = if len == 0 {
            let empty = if self.rows.is_empty() {
                "    no threads in this project yet"
            } else {
                "    no matching thread"
            };
            vec![Line::from(Span::styled(
                empty,
                Style::new().fg(MUTED).italic(),
            ))]
        } else {
            (self.scroll..len.min(self.scroll + self.visible))
                .map(|entry| self.row_line(entry))
                .collect()
        };
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

/// Cut to at most width cells, ending with "…" when cut
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut cut = String::new();
    for ch in text.chars() {
        if cut.width() + ch.to_string().width() + 1 > width {
            break;
        }
        cut.push(ch);
    }
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(short: &str, title: &str, model: &str) -> ThreadRow {
        ThreadRow {
            short: short.into(),
            when: "2h ago".into(),
            title: title.into(),
            model: model.into(),
            live: None,
            current: false,
        }
    }

    fn rows() -> Vec<ThreadRow> {
        vec![
            row(
                "0193a5b2",
                "fix the failing test",
                "anthropic/claude-opus-5-5",
            ),
            row("0193a5a0", "explain the parser", "deepseek/deepseek-flash"),
            row(
                "01939f00",
                "write the changelog",
                "anthropic/claude-haiku-5-5",
            ),
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn draw(p: &mut ThreadPicker) -> Vec<String> {
        let area = Rect::new(0, 10, 90, p.height());
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf);
        (area.y..area.bottom())
            .map(|y| (0..90).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn rows_show_id_time_title_model_and_marks() {
        let mut rows = rows();
        rows[0].current = true;
        rows[2].live = Some("running");
        let mut p = ThreadPicker::new(rows);
        let screen = draw(&mut p);
        assert!(screen[0].contains("Resume a thread"), "{screen:?}");
        assert!(
            screen[1].contains("› ● 0193a5b2  2h ago  fix the failing test"),
            "{screen:?}"
        );
        assert!(screen[1].contains("anthropic/claude-opus-5-5"));
        assert!(screen[3].contains("write the changelog") && screen[3].contains("running"));
        assert!(screen[4].contains("Enter open · Esc cancel"));
    }

    #[test]
    fn arrows_wrap_typing_filters_and_enter_opens() {
        let mut p = ThreadPicker::new(rows());
        assert_eq!(p.handle_key(key(KeyCode::Up)), None);
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            Some(ThreadAction::Open(2))
        );
        assert_eq!(p.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            Some(ThreadAction::Open(0))
        );
        for c in "deepseek".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            Some(ThreadAction::Open(1))
        );
        // The id matches too
        p.paste("x");
        assert_eq!(p.handle_key(key(KeyCode::Enter)), None);
        assert!(draw(&mut p)[1].contains("no matching thread"));
        for _ in 0.."deepseekx".len() {
            p.handle_key(key(KeyCode::Backspace));
        }
        for c in "01939f".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            Some(ThreadAction::Open(2))
        );
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(ThreadAction::Cancel));
    }

    #[test]
    fn a_click_opens_and_an_empty_list_says_so() {
        let mut p = ThreadPicker::new(rows());
        draw(&mut p);
        let at = |kind, row| MouseEvent {
            kind,
            column: 20,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert!(p.on_row(Position::new(20, 12)));
        assert_eq!(
            p.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), 12)),
            None
        );
        assert_eq!(
            p.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), 12)),
            Some(ThreadAction::Open(1))
        );
        let mut empty = ThreadPicker::new(Vec::new());
        assert!(draw(&mut empty)[1].contains("no threads in this project yet"));
        assert_eq!(empty.handle_key(key(KeyCode::Enter)), None);
    }
}
