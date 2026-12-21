//! The model picker: `/model` (or a click on the model label) opens it in place of the input box, like the approval panel.
//!
//! ↑↓ (or Ctrl+P / Ctrl+N) move the cursor, typing filters, and Enter or a click chooses a row.
//! For adjustable models, ←→ preview the effort and choosing a row opens a second step to confirm it.
//! Esc goes back one step. Standalone `/effort` uses the same effort list without a model step.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, MODEL_LABEL, MUTED, PICKER, PICKER_NO_KEY};

/// Show at most this many model rows; longer lists scroll inside the panel
const MAX_ROWS: usize = 12;
/// Longer ids (custom models can have long routed names) are cut with "…", so the other columns stay in view
const MAX_ID_WIDTH: usize = 36;
/// Rows the wheel scrolls per notch
const WHEEL_ROWS: isize = 3;
/// Blank cells between columns
const GAP: &str = "  ";

/// Whether a model has a key, as the row shows it
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyStatus {
    /// A key was found (config, env var): nothing to show
    Found,
    /// No key anywhere: "no key"
    Missing,
    /// No key, but Anthropic can still try the signed-in account: "ant login"
    AntLogin,
}

/// One model, as plain strings. App fills these in from the registry when the picker opens
pub struct PickerRow {
    /// The vendor, e.g. "anthropic"; rows are grouped by it
    pub provider: String,
    /// The model name, e.g. "claude-opus-5-5"
    pub id: String,
    /// Thinking effort, e.g. "high". None = not shown
    pub effort: Option<&'static str>,
    pub efforts: &'static [&'static str],
    /// Whether the model can see images
    pub vision: bool,
    pub key: KeyStatus,
}

impl PickerRow {
    /// provider/id, the name `/model` takes and the filter matches
    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

/// What the user decided. Switch carries the index of the row in the list given to new
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PickerAction {
    Switch(usize, Option<&'static str>),
    Effort(&'static str),
    Cancel,
}

enum Rows {
    Models(Vec<PickerRow>),
    Efforts(&'static [&'static str]),
}

pub struct ModelPicker {
    rows: Rows,
    /// Retain the whole model list during the effort step so Esc restores its filter, scroll and previews.
    back: Option<Box<ModelPicker>>,
    /// The active model or effort level gets the "●" mark and the cursor starts on it
    current: usize,
    /// Indices into rows grouped by provider: providers in the order they first appear, models in registry order
    order: Vec<usize>,
    /// What the user typed to filter, matched against provider/id or effort
    filter: String,
    /// The rows that pass the filter, in display order (indices into rows)
    matches: Vec<usize>,
    /// The highlighted entry, an index into matches
    cursor: usize,
    /// The first entry of matches shown at the top of the list
    scroll: usize,
    /// How many rows fit when last drawn; page keys and the wheel go by it
    visible: usize,
    /// Press and release must agree on both the row and arrow direction (zero for the row itself).
    pressed: Option<(usize, isize)>,
    /// Column widths, worked out once from all rows so the columns don't jump while filtering
    provider_width: usize,
    id_width: usize,
    effort_width: usize,
    /// Where the whole panel and the list inside it were drawn last time, for the mouse
    area: Rect,
    list: Rect,
}

impl ModelPicker {
    pub fn new(rows: Vec<PickerRow>, current: usize) -> Self {
        // Stable grouping: each provider's rows follow its first one, everything else keeps registry order
        let mut order: Vec<usize> = Vec::with_capacity(rows.len());
        for i in 0..rows.len() {
            if order.contains(&i) {
                continue;
            }
            let provider = &rows[i].provider;
            order.extend((i..rows.len()).filter(|&j| rows[j].provider == *provider));
        }
        Self::panel(Rows::Models(rows), current, order)
    }

    pub fn efforts(levels: &'static [&'static str], current: &'static str) -> Self {
        let index = levels
            .iter()
            .position(|&level| level == current)
            .expect("supported effort");
        Self::panel(Rows::Efforts(levels), index, (0..levels.len()).collect())
    }

    fn panel(rows: Rows, current: usize, order: Vec<usize>) -> Self {
        let models: &[PickerRow] = match &rows {
            Rows::Models(models) => models,
            Rows::Efforts(_) => &[],
        };
        let provider_width = models.iter().map(|r| r.provider.width()).max().unwrap_or(0);
        let id_width = models
            .iter()
            .map(|r| r.id.width())
            .max()
            .unwrap_or(0)
            .min(MAX_ID_WIDTH);
        // Reserve both arrow slots even on plain rows so the vision and key columns stay put.
        let effort_width = models
            .iter()
            .flat_map(|r| r.efforts)
            .map(|level| level.width() + 4)
            .max()
            .unwrap_or(0);
        let mut picker = ModelPicker {
            rows,
            back: None,
            current,
            order,
            filter: String::new(),
            matches: Vec::new(),
            cursor: 0,
            scroll: 0,
            visible: MAX_ROWS,
            pressed: None,
            provider_width,
            id_width,
            effort_width,
            area: Rect::default(),
            list: Rect::default(),
        };
        picker.refilter();
        picker
    }

    /// Keys. Returns Some(action) when the user switches or cancels.
    /// Ctrl+C isn't here: it's a global key and App takes it first
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<PickerAction> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left => self.cycle(-1),
            KeyCode::Right => self.cycle(1),
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Char('p') if ctrl => self.step(-1),
            KeyCode::Char('n') if ctrl => self.step(1),
            KeyCode::PageUp => self.page(-1),
            KeyCode::PageDown => self.page(1),
            KeyCode::Enter => return self.choose(),
            KeyCode::Esc => match self.back.take() {
                Some(models) => *self = *models,
                None => return Some(PickerAction::Cancel),
            },
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.refilter();
                }
            }
            // Other Ctrl / Alt combinations aren't text; Shift is (capitals)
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

    /// Pasted text goes into the filter too, on one line
    pub fn paste(&mut self, text: &str) {
        self.filter.extend(text.chars().filter(|c| !c.is_control()));
        self.refilter();
    }

    /// Mouse: moving over a row highlights it, press and release on the same row chooses it,
    /// the wheel over the panel scrolls the list
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<PickerAction> {
        let pos = Position::new(mouse.column, mouse.row);
        let row = self.entry_at(pos);
        match mouse.kind {
            MouseEventKind::Moved => {
                if let Some(entry) = row {
                    self.cursor = entry;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = row.map(|entry| self.target(entry, pos));
            }
            // Pressing, dragging to another row and releasing means the user changed their mind
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pressed.take();
                if let Some(entry) = row
                    && let Some((index, direction)) = pressed
                    && self.target(entry, pos) == (index, direction)
                {
                    if direction == 0 {
                        self.cursor = entry;
                        return self.choose();
                    }
                    self.cycle(direction);
                }
            }
            MouseEventKind::ScrollUp if self.area.contains(pos) => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown if self.area.contains(pos) => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
        None
    }

    /// Whether the mouse is over the panel
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether the mouse is over a model row: a row can be clicked, so App shows the hand pointer
    pub fn on_row(&self, pos: Position) -> bool {
        self.entry_at(pos).is_some()
    }

    /// Height of the panel: 2 border rows (title on top, keys at the bottom) + one row per model, at most MAX_ROWS.
    /// It goes by all models, not just the matching ones, so the panel doesn't jump while typing a filter
    pub fn height(&self) -> u16 {
        2 + self.order.len().clamp(1, MAX_ROWS) as u16
    }

    /// The highlighted row (an index into rows); None when nothing matches
    fn selected(&self) -> Option<usize> {
        self.matches.get(self.cursor).copied()
    }

    /// Only return a decision after the last step. A filter with no matches leaves the panel open.
    fn choose(&mut self) -> Option<PickerAction> {
        let index = self.selected()?;
        match &self.rows {
            Rows::Models(rows) => {
                let row = &rows[index];
                let Some(level) = row.effort.filter(|_| !row.efforts.is_empty()) else {
                    return Some(PickerAction::Switch(index, row.effort));
                };
                let next = Self::efforts(row.efforts, level);
                let models = std::mem::replace(self, next);
                self.back = Some(Box::new(models));
                None
            }
            Rows::Efforts(levels) => {
                let level = levels[index];
                Some(match &self.back {
                    Some(models) => PickerAction::Switch(models.selected()?, Some(level)),
                    None => PickerAction::Effort(level),
                })
            }
        }
    }

    fn adjustable(&self) -> Option<&PickerRow> {
        let Rows::Models(rows) = &self.rows else {
            return None;
        };
        let row = &rows[self.selected()?];
        (!row.efforts.is_empty()).then_some(row)
    }

    fn cycle(&mut self, direction: isize) {
        let Some(i) = self.selected() else { return };
        let Rows::Models(rows) = &mut self.rows else {
            return;
        };
        let row = &mut rows[i];
        if let Some(current) = row
            .efforts
            .iter()
            .position(|&level| Some(level) == row.effort)
        {
            let next = (current as isize + direction).rem_euclid(row.efforts.len() as isize);
            row.effort = Some(row.efforts[next as usize]);
        }
    }

    fn target(&self, entry: usize, pos: Position) -> (usize, isize) {
        let index = self.matches[entry];
        if entry == self.cursor
            && let Some(level) = self.adjustable().and_then(|r| r.effort)
        {
            // Cursor and current marks, provider, id, and two column gaps precede "‹ level ›".
            let left = 4 + self.provider_width + self.id_width + 2 * GAP.width();
            let x = usize::from(pos.x - self.list.x);
            if x == left {
                return (index, -1);
            }
            if x == left + level.width() + 3 {
                return (index, 1);
            }
        }
        (index, 0)
    }

    /// The entry of matches drawn at pos, if any
    fn entry_at(&self, pos: Position) -> Option<usize> {
        if !self.list.contains(pos) {
            return None;
        }
        let entry = self.scroll + usize::from(pos.y - self.list.y);
        (entry < self.matches.len()).then_some(entry)
    }

    /// Move the cursor one entry, wrapping around at both ends
    fn step(&mut self, delta: isize) {
        let len = self.matches.len() as isize;
        if len > 0 {
            self.cursor = (self.cursor as isize + delta).rem_euclid(len) as usize;
        }
    }

    /// Move the cursor a page (the rows that fit), stopping at the ends rather than wrapping
    fn page(&mut self, direction: isize) {
        let last = self.matches.len().saturating_sub(1) as isize;
        let target = self.cursor as isize + direction * self.visible as isize;
        self.cursor = target.clamp(0, last) as usize;
    }

    /// Scroll the list without moving the view off the ends; the cursor is pulled along so it stays in view
    fn scroll_by(&mut self, delta: isize) {
        let len = self.matches.len();
        let max = len.saturating_sub(self.visible) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as usize;
        if len > 0 {
            let bottom = (self.scroll + self.visible).min(len) - 1;
            self.cursor = self.cursor.clamp(self.scroll, bottom);
        }
    }

    /// Work out the matches again after the filter changed. The cursor stays on its row if that still matches,
    /// otherwise it goes to the current model, otherwise to the top
    fn refilter(&mut self) {
        let before = self.selected();
        let needle = self.filter.to_lowercase();
        self.matches = self
            .order
            .iter()
            .copied()
            .filter(|&i| match &self.rows {
                Rows::Models(rows) => rows[i].name().to_lowercase().contains(&needle),
                Rows::Efforts(levels) => levels[i].contains(&needle),
            })
            .collect();
        let at = |row: usize| self.matches.iter().position(|&i| i == row);
        self.cursor = before
            .and_then(at)
            .or_else(|| at(self.current))
            .unwrap_or(0);
        self.scroll = 0;
    }

    /// One row. In the model list the provider is only written on the first row of its group (and the first one shown),
    /// so the groups stand apart
    fn row_line(&self, entry: usize, first_shown: bool) -> Line<'static> {
        let i = self.matches[entry];
        let mut spans = Vec::new();
        let id_style = if entry == self.cursor {
            spans.push(Span::styled("› ", Style::new().fg(ACCENT).bold()));
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            spans.push(Span::raw("  "));
            Style::new()
        };
        if i == self.current {
            spans.push(Span::styled("● ", Style::new().fg(ACCENT)));
        } else {
            spans.push(Span::raw("  "));
        }
        let rows = match &self.rows {
            Rows::Efforts(levels) => {
                spans.push(Span::styled(levels[i], id_style));
                return Line::from(spans);
            }
            Rows::Models(rows) => rows,
        };
        let row = &rows[i];
        let quiet = Style::new().fg(MODEL_LABEL);
        let group_start =
            first_shown || entry == 0 || rows[self.matches[entry - 1]].provider != row.provider;

        let provider = if group_start {
            row.provider.as_str()
        } else {
            ""
        };
        spans.push(Span::styled(
            pad(provider, self.provider_width),
            quiet.add_modifier(Modifier::DIM),
        ));
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            pad(&fit(&row.id, self.id_width), self.id_width),
            id_style,
        ));
        if self.effort_width > 0 {
            spans.push(Span::raw(GAP));
            let level = row.effort.unwrap_or("");
            let (effort, style) = if entry == self.cursor && !row.efforts.is_empty() {
                (format!("‹ {level} ›"), id_style)
            } else {
                (format!("  {level}"), quiet.add_modifier(Modifier::DIM))
            };
            spans.push(Span::styled(pad(&effort, self.effort_width), style));
        }
        spans.push(Span::raw(GAP));
        spans.push(Span::styled(
            if row.vision { "vision" } else { "      " },
            quiet,
        ));
        match row.key {
            KeyStatus::Found => {}
            KeyStatus::Missing => {
                spans.push(Span::raw(GAP));
                spans.push(Span::styled("no key", Style::new().fg(PICKER_NO_KEY)));
            }
            KeyStatus::AntLogin => {
                spans.push(Span::raw(GAP));
                spans.push(Span::styled("ant login", quiet));
            }
        }
        Line::from(spans)
    }
}

/// &mut: drawing also fixes the scroll position and records where the rows are, for the mouse
impl Widget for &mut ModelPicker {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let (title, empty) = match &self.rows {
            Rows::Models(_) => (" Switch model ".to_owned(), "    no matching model"),
            Rows::Efforts(_) => {
                let title = match self.back.as_ref().and_then(|models| models.adjustable()) {
                    Some(row) => format!(" Effort for {} ", row.id),
                    None => " Thinking effort ".to_owned(),
                };
                (title, "    no matching effort")
            }
        };
        let keys = if self.back.is_some() {
            " ↑↓ choose · Enter switch · Esc back · type to filter "
        } else if self.adjustable().is_some() {
            " ↑↓ choose · ←→ effort · Enter next · Esc cancel · type to filter "
        } else {
            " ↑↓ choose · Enter switch · Esc cancel · type to filter "
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(PICKER))
            .title(Span::styled(title, Style::new().fg(PICKER).bold()))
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

        // Keep the cursor in view, and don't leave blank rows at the bottom when the list could fill them
        let len = self.matches.len();
        self.visible = usize::from(inner.height).max(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + self.visible {
            self.scroll = self.cursor + 1 - self.visible;
        }
        self.scroll = self.scroll.min(len.saturating_sub(self.visible));

        // More than fits: where the cursor is, at the right of the bottom border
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
            vec![Line::from(Span::styled(
                empty,
                Style::new().fg(MUTED).italic(),
            ))]
        } else {
            (self.scroll..len.min(self.scroll + self.visible))
                .map(|entry| self.row_line(entry, entry == self.scroll))
                .collect()
        };
        // No wrapping: long rows are cut, so every row stays one line and the mouse math holds
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

/// Pad with blanks to width cells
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

    fn row(
        provider: &str,
        id: &str,
        effort: Option<&'static str>,
        vision: bool,
        key: KeyStatus,
    ) -> PickerRow {
        PickerRow {
            provider: provider.into(),
            id: id.into(),
            effort,
            efforts: if effort.is_some() {
                &["low", "medium", "high", "xhigh", "max"]
            } else {
                &[]
            },
            vision,
            key,
        }
    }

    /// The built-in table, in registry order
    fn builtins() -> Vec<PickerRow> {
        vec![
            row("deepseek", "deepseek-flash", None, true, KeyStatus::Found),
            row("deepseek", "deepseek-v4-pro", None, false, KeyStatus::Found),
            row(
                "anthropic",
                "claude-fable-5-2",
                Some("high"),
                true,
                KeyStatus::AntLogin,
            ),
            row(
                "anthropic",
                "claude-opus-5-5",
                Some("high"),
                true,
                KeyStatus::AntLogin,
            ),
            row(
                "anthropic",
                "claude-sonnet-5-5",
                Some("high"),
                true,
                KeyStatus::AntLogin,
            ),
            row(
                "anthropic",
                "claude-haiku-5-5",
                Some("medium"),
                true,
                KeyStatus::AntLogin,
            ),
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(p: &mut ModelPicker, text: &str) {
        for c in text.chars() {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), None);
        }
    }

    /// Draw at 80 columns starting at row 10, one string per row
    fn draw(p: &mut ModelPicker, height: u16) -> Vec<String> {
        let area = Rect::new(0, 10, 80, height);
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf);
        (area.y..area.bottom())
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    /// Draw at the height the picker asks for
    fn draw_full(p: &mut ModelPicker) -> Vec<String> {
        let height = p.height();
        draw(p, height)
    }

    fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: 10,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn cursor_starts_on_the_current_model_and_wraps() {
        let mut p = ModelPicker::new(builtins(), 3);
        assert_eq!(p.selected(), Some(3));
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.selected(), Some(5));
        // Past the last one: back to the first
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.selected(), Some(0));
        // And Up from the first goes to the last
        p.handle_key(key(KeyCode::Up));
        assert_eq!(p.selected(), Some(5));
        p.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(p.selected(), Some(0));
        p.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(p.selected(), Some(5));
        // Ctrl+P / Ctrl+N are keys, not filter text
        assert!(p.filter.is_empty());
        assert_eq!(p.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(p.selected(), Some(1)); // Haiku starts at medium
        assert_eq!(p.handle_key(key(KeyCode::Esc)), None);
        assert_eq!(p.selected(), Some(5));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(PickerAction::Cancel));
    }

    #[test]
    fn rows_show_id_effort_vision_and_key() {
        let mut p = ModelPicker::new(builtins(), 0);
        let rows = draw_full(&mut p);
        assert_eq!(rows.len(), 8);
        assert!(rows[0].starts_with("╭ Switch model ─"), "{rows:#?}");
        assert!(
            rows[1].starts_with("│ › ● deepseek   deepseek-flash                 vision"),
            "{rows:#?}"
        );
        // The provider only on the first row of its group
        assert!(
            rows[2].starts_with("│                deepseek-v4-pro"),
            "{rows:#?}"
        );
        assert!(!rows[2].contains("vision"));
        assert!(
            rows[3].contains("anthropic  claude-fable-5-2     high      vision  ant login"),
            "{rows:#?}"
        );
        assert!(
            rows[6].contains("claude-haiku-5-5     medium    vision"),
            "{rows:#?}"
        );
        assert!(rows[7].contains("↑↓ choose · Enter switch · Esc cancel · type to filter"));
        // Everything fits: no position on the border
        assert!(!rows[7].contains("/6"));
    }

    #[test]
    fn rows_are_grouped_by_provider_in_registry_order() {
        let mut rows = builtins();
        rows.push(row(
            "deepseek",
            "deepseek-extra",
            None,
            false,
            KeyStatus::Missing,
        ));
        let mut p = ModelPicker::new(rows, 0);
        assert_eq!(p.matches, [0, 1, 6, 2, 3, 4, 5]);
        let text = draw_full(&mut p);
        assert!(
            text[3].contains("deepseek-extra") && text[3].contains("no key"),
            "{text:#?}"
        );
        // Down from deepseek-v4-pro goes to the extra deepseek model, not to Anthropic
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.selected(), Some(6));
    }

    #[test]
    fn typing_filters_and_backspace_edits_it() {
        let mut p = ModelPicker::new(builtins(), 0);
        typed(&mut p, "ClAuDe-");
        assert_eq!(p.matches, [2, 3, 4, 5]);
        // The current model is filtered out: the cursor goes to the top
        assert_eq!(p.selected(), Some(2));
        typed(&mut p, "s");
        assert_eq!(p.matches, [4]);
        let rows = draw_full(&mut p);
        assert!(rows[0].ends_with("filter ClAuDe-s ╮"), "{rows:#?}");
        // The first match shows its provider even though it isn't the group's first model
        assert!(
            rows[1].contains("anthropic  claude-sonnet-5-5"),
            "{rows:#?}"
        );
        p.handle_key(key(KeyCode::Backspace));
        typed(&mut p, "ha");
        assert_eq!(p.matches, [5]);
        for _ in 0.."claude-ha".len() {
            p.handle_key(key(KeyCode::Backspace));
        }
        // provider/id is matched, so the slash works too
        typed(&mut p, "anthropic/claude-o");
        assert_eq!(p.matches, [3]);
        // Backspace on an empty filter is harmless
        let mut p = ModelPicker::new(builtins(), 0);
        p.handle_key(key(KeyCode::Backspace));
        assert_eq!(p.matches.len(), 6);
    }

    #[test]
    fn the_cursor_stays_on_its_row_while_filtering() {
        let mut p = ModelPicker::new(builtins(), 0);
        // Down to deepseek-v4-pro, then filter on something it still matches
        p.handle_key(key(KeyCode::Down));
        typed(&mut p, "deep");
        assert_eq!(p.selected(), Some(1));
    }

    #[test]
    fn no_match_says_so_and_enter_does_nothing() {
        let mut p = ModelPicker::new(builtins(), 0);
        typed(&mut p, "gpt");
        assert!(p.matches.is_empty());
        let rows = draw_full(&mut p);
        assert!(rows[1].contains("no matching model"), "{rows:#?}");
        assert_eq!(p.handle_key(key(KeyCode::Enter)), None);
        // Up/Down and the page keys don't panic on an empty list
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            assert_eq!(p.handle_key(key(code)), None);
        }
        assert!(!p.on_row(Position::new(10, 11)));
        // Esc still closes it
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(PickerAction::Cancel));
        // Backspace brings the models back
        for _ in 0..3 {
            p.handle_key(key(KeyCode::Backspace));
        }
        assert_eq!(p.selected(), Some(0));
    }

    #[test]
    fn hover_highlights_and_a_click_switches() {
        let mut p = ModelPicker::new(builtins(), 0);
        draw_full(&mut p);
        // Rows start at 11 (10 is the top border)
        assert!(p.on_row(Position::new(10, 14)));
        assert!(!p.on_row(Position::new(10, 10)));
        assert!(!p.on_row(Position::new(10, 17)));
        assert!(p.contains(Position::new(10, 17)));
        assert_eq!(p.handle_mouse(mouse(MouseEventKind::Moved, 14)), None);
        assert_eq!(p.selected(), Some(3));
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 14)),
            None
        );
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 14)),
            None
        );
        assert!(draw_full(&mut p)[0].contains("Effort for claude-opus-5-5"));
        p.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 13));
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 13)),
            Some(PickerAction::Switch(3, Some("high")))
        );
        // Press on one row, release on another: not a click
        p.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 14));
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 15)),
            None
        );
        // Releasing without a press doesn't count either
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 15)),
            None
        );
    }

    fn many(n: usize) -> Vec<PickerRow> {
        (0..n)
            .map(|i| {
                row(
                    "custom",
                    &format!("model-{i:02}"),
                    None,
                    false,
                    KeyStatus::Found,
                )
            })
            .collect()
    }

    #[test]
    fn a_long_list_scrolls_and_keeps_the_cursor_in_view() {
        let mut p = ModelPicker::new(many(20), 0);
        // At most 12 model rows
        assert_eq!(p.height(), 14);
        let rows = draw_full(&mut p);
        assert!(rows[12].contains("model-11") && !rows.iter().any(|r| r.contains("model-12")));
        assert!(rows[13].contains(" 1/20 "), "{rows:#?}");
        // Up from the first wraps to the last, and the list scrolls to it
        p.handle_key(key(KeyCode::Up));
        let rows = draw_full(&mut p);
        assert!(
            rows[12].contains("› ") && rows[12].contains("model-19"),
            "{rows:#?}"
        );
        assert!(rows[1].contains("model-08"));
        assert!(rows[13].contains(" 20/20 "));
        // PageUp moves a page and stops at the top
        p.handle_key(key(KeyCode::PageUp));
        assert_eq!(p.selected(), Some(7));
        p.handle_key(key(KeyCode::PageUp));
        assert_eq!(p.selected(), Some(0));
        draw_full(&mut p);
        assert_eq!(p.scroll, 0);
        p.handle_key(key(KeyCode::PageDown));
        assert_eq!(p.selected(), Some(12));
        draw_full(&mut p);
        assert_eq!(p.scroll, 1);
        // The wheel scrolls the view and pulls the cursor along so it stays in view
        p.handle_mouse(mouse(MouseEventKind::ScrollUp, 12));
        assert_eq!(p.scroll, 0);
        assert_eq!(p.selected(), Some(11));
        for _ in 0..5 {
            p.handle_mouse(mouse(MouseEventKind::ScrollDown, 12));
        }
        // Never past the end
        assert_eq!(p.scroll, 8);
        assert_eq!(p.selected(), Some(11));
        let rows = draw_full(&mut p);
        assert!(rows[12].contains("model-19"), "{rows:#?}");
        // The wheel outside the panel does nothing
        p.handle_mouse(mouse(MouseEventKind::ScrollUp, 2));
        assert_eq!(p.scroll, 8);
        // A click lands on the row drawn there, scrolled or not
        p.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 11));
        assert_eq!(
            p.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 11)),
            Some(PickerAction::Switch(8, None))
        );
    }

    #[test]
    fn a_short_panel_still_shows_the_title_a_row_and_the_keys() {
        let mut p = ModelPicker::new(many(20), 5);
        let rows = draw(&mut p, 3);
        assert!(rows[0].contains("Switch model"), "{rows:#?}");
        assert!(rows[1].contains("› ● custom  model-05"), "{rows:#?}");
        assert!(rows[2].contains("Enter switch"));
        p.handle_key(key(KeyCode::Down));
        let rows = draw(&mut p, 3);
        assert!(rows[1].contains("model-06"), "{rows:#?}");
        // The wheel goes one view at a time too
        p.handle_mouse(mouse(MouseEventKind::ScrollDown, 11));
        assert_eq!(p.selected(), Some(9));
    }

    #[test]
    fn long_ids_are_cut() {
        let long = "x".repeat(50);
        let mut p = ModelPicker::new(vec![row("r", &long, None, true, KeyStatus::Missing)], 0);
        let rows = draw_full(&mut p);
        assert!(
            rows[1].contains(&format!("{}…  vision  no key", "x".repeat(35))),
            "{rows:#?}"
        );
    }

    #[test]
    fn paste_goes_into_the_filter() {
        let mut p = ModelPicker::new(builtins(), 0);
        p.paste("opus\n");
        assert_eq!(p.filter, "opus");
        assert_eq!(p.matches, [3]);
    }
}
