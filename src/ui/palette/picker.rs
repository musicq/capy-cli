//! The pages with a list to choose from: `/model`, `/effort`, `/resume` and `/tasks`, and the question before quitting.
//!
//! ↑↓ (or Ctrl+P / Ctrl+N) and PageUp/PageDown move, typing filters, Enter or a click chooses the row, Esc leaves.
//! On a model whose thinking effort can change, ←→ (or a click on ‹ ›) change it, and choosing the row switches with it

use std::ops::Range;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::{Filter, List, Modal, PageAction, Place, RowStyle, Title, find};
use crate::thread::ThreadId;
use crate::ui::theme::MODEL_LABEL;

/// Blank cells between columns
const GAP: usize = 2;
/// A row starts with a blank cell and the "●" column, and ends with a blank cell
const MARK: usize = 2;
const END: usize = 1;
/// Longer provider names are cut
const PROVIDER_WIDTH: Range<usize> = 10..17;
/// The quiet columns go, one by one, when the name would get fewer cells than this
const MIN_NAME_WIDTH: usize = 16;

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

impl KeyStatus {
    fn label(self) -> &'static str {
        match self {
            KeyStatus::Found => "",
            KeyStatus::Missing => "no key",
            KeyStatus::AntLogin => "ant login",
        }
    }
}

/// One model, as plain strings. App fills these in from the session's list
pub struct ModelRow {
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

impl ModelRow {
    /// provider/id, the name `/model` takes and the filter matches
    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

/// One thread, as plain strings
pub struct ThreadRow {
    pub id: ThreadId,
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

/// One background task, as plain strings
pub struct TaskRow {
    pub id: u64,
    /// "agent", or nothing for a command
    pub kind: &'static str,
    /// On one line
    pub command: String,
    /// "running 1:12"
    pub state: String,
}

/// What the user chose
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Choice {
    Model {
        /// provider/id
        name: String,
        effort: Option<&'static str>,
    },
    Effort(&'static str),
    Thread(ThreadId),
    Task(u64),
    /// Whether to quit
    Quit(bool),
}

enum Rows {
    Models(Vec<ModelRow>),
    Efforts(&'static [&'static str]),
    Threads(Vec<ThreadRow>),
    Tasks(Vec<TaskRow>),
    /// Stay, or quit and stop what runs: the question, and the second answer
    Quit(String, String),
}

impl Rows {
    /// The two answers to the question before quitting
    fn answers(stop: &str) -> [&str; 2] {
        ["Stay", stop]
    }
}

impl Rows {
    fn len(&self) -> usize {
        match self {
            Rows::Models(rows) => rows.len(),
            Rows::Efforts(levels) => levels.len(),
            Rows::Threads(rows) => rows.len(),
            Rows::Tasks(rows) => rows.len(),
            Rows::Quit(..) => 2,
        }
    }

    fn matches(&self, row: usize, needle: &str) -> bool {
        let has = |text: &str| find(text, needle).is_some();
        match self {
            Rows::Models(rows) => has(&rows[row].name()),
            Rows::Efforts(levels) => has(levels[row]),
            Rows::Threads(rows) => {
                let row = &rows[row];
                has(&row.title) || has(&row.id.short()) || has(&row.model)
            }
            Rows::Tasks(rows) => {
                let row = &rows[row];
                has(&row.command) || has(row.kind) || has(&row.id.to_string()) || has(&row.state)
            }
            Rows::Quit(_, stop) => has(Self::answers(stop)[row]),
        }
    }
}

pub struct Picker {
    rows: Rows,
    /// The model, level or thread in use gets the "●"
    current: Option<usize>,
    /// What the user typed
    filter: String,
    /// The rows that pass the filter, in display order (indices into rows)
    matches: Vec<usize>,
    /// Its rows are indices into matches
    list: List,
    /// Why the last choice didn't work. Moving or typing clears it
    error: Option<String>,
    /// Where the highlighted model's ‹ and › were drawn last time, and the one the left button was pressed on
    arrows: Option<[Position; 2]>,
    pressed_arrow: Option<isize>,
    /// Where the box was drawn last time
    area: Rect,
}

impl Picker {
    /// `current` is the model in use, an index into `rows`
    pub fn models(mut rows: Vec<ModelRow>, current: Option<usize>) -> Self {
        // Each provider's models together, the providers in the order they first appear. The current one moves along
        let mut order: Vec<usize> = Vec::with_capacity(rows.len());
        for i in 0..rows.len() {
            if !order.contains(&i) {
                let provider = &rows[i].provider;
                order.extend((i..rows.len()).filter(|&j| rows[j].provider == *provider));
            }
        }
        let current = current.and_then(|current| order.iter().position(|&i| i == current));
        let mut taken: Vec<Option<ModelRow>> = rows.drain(..).map(Some).collect();
        let rows = order.iter().filter_map(|&i| taken[i].take()).collect();
        Self::new(Rows::Models(rows), current)
    }

    pub fn efforts(levels: &'static [&'static str], current: &str) -> Self {
        let current = levels.iter().position(|&level| level == current);
        Self::new(Rows::Efforts(levels), current)
    }

    pub fn threads(rows: Vec<ThreadRow>) -> Self {
        let current = rows.iter().position(|row| row.current);
        Self::new(Rows::Threads(rows), current)
    }

    pub fn tasks(rows: Vec<TaskRow>) -> Self {
        Self::new(Rows::Tasks(rows), None)
    }

    /// The question before quitting stops something, and the answer that does it. Enter alone stays
    pub fn quit(question: String, stop: String) -> Self {
        Self::new(Rows::Quit(question, stop), None)
    }

    pub fn lists_tasks(&self) -> bool {
        matches!(self.rows, Rows::Tasks(_))
    }

    /// The tasks as they are now. The highlight stays on its task, wherever that is
    pub fn update_tasks(&mut self, new: Vec<TaskRow>) {
        let selected = self.selected();
        let Rows::Tasks(rows) = &mut self.rows else {
            return;
        };
        let id = selected.map(|row| rows[row].id);
        *rows = new;
        let row = rows.iter().position(|row| Some(row.id) == id);
        self.find_matches();
        let at = row.and_then(|row| self.matches.iter().position(|&i| i == row));
        let before = self.list.selected();
        self.list.update(self.matches.len(), at.unwrap_or(before));
    }

    fn new(rows: Rows, current: Option<usize>) -> Self {
        // Threads are newest first, and that is where to start; the others start on the one in use
        let start = match rows {
            Rows::Threads(_) => 0,
            _ => current.unwrap_or(0),
        };
        let matches: Vec<usize> = (0..rows.len()).collect();
        let mut list = List::default();
        list.reset(matches.len(), start);
        Self {
            rows,
            current,
            filter: String::new(),
            matches,
            list,
            error: None,
            arrows: None,
            pressed_arrow: None,
            area: Rect::default(),
        }
    }

    fn title(&self) -> &'static str {
        match self.rows {
            Rows::Models(_) => "Model",
            Rows::Efforts(_) => "Effort",
            Rows::Threads(_) => "Resume",
            Rows::Tasks(_) => "Tasks",
            Rows::Quit(..) => "Quit",
        }
    }

    /// Ctrl+C isn't here: it's a global key and App takes it first
    pub fn handle_key(&mut self, key: KeyEvent) -> PageAction {
        let typing = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => return self.choose(),
            KeyCode::Esc => return PageAction::Close,
            KeyCode::Left => self.cycle(-1),
            KeyCode::Right => self.cycle(1),
            KeyCode::PageUp => self.list.page(-1),
            KeyCode::PageDown => self.list.page(1),
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.refilter();
                }
            }
            // Other Ctrl / Alt combinations aren't text; Shift is (capitals)
            KeyCode::Char(c) if typing => {
                self.filter.push(c);
                self.refilter();
            }
            _ if self.list.handle_key(key) => {}
            _ => return PageAction::None,
        }
        self.error = None;
        PageAction::None
    }

    /// Pasted text goes into the filter too, on one line
    pub fn paste(&mut self, text: &str) {
        self.filter.extend(text.chars().filter(|c| !c.is_control()));
        self.refilter();
        self.error = None;
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> PageAction {
        let pos = Position::new(mouse.column, mouse.row);
        let arrow = self.arrows.and_then(|[left, right]| match pos {
            _ if pos == left => Some(-1),
            _ if pos == right => Some(1),
            _ => None,
        });
        // Press and release must agree on the arrow, as on the row; between an arrow and the rest of its row is neither
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed_arrow = arrow;
                if arrow.is_some() {
                    return PageAction::None;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self.pressed_arrow.take();
                if let Some(direction) = pressed.filter(|_| pressed == arrow) {
                    self.cycle(direction);
                    self.error = None;
                }
                if pressed.is_some() || arrow.is_some() {
                    return PageAction::None;
                }
            }
            _ => {}
        }
        let before = self.list.selected();
        let clicked = self.list.handle_mouse(mouse, self.area);
        if self.list.selected() != before {
            self.error = None;
        }
        match clicked {
            Some(_) => self.choose(),
            None => PageAction::None,
        }
    }

    pub fn fail(&mut self, error: String) {
        self.error = Some(error);
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn on_row(&self, pos: Position) -> bool {
        self.list.row_at(pos).is_some()
    }

    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.list.hide();
        self.arrows = None;
        self.pressed_arrow = None;
    }

    /// The highlighted row (an index into rows); None when nothing matches
    fn selected(&self) -> Option<usize> {
        self.matches.get(self.list.selected()).copied()
    }

    /// The highlighted row decides: a model switches with the effort its row shows. With no matches nothing happens
    fn choose(&mut self) -> PageAction {
        self.error = None;
        let Some(row) = self.selected() else {
            return PageAction::None;
        };
        PageAction::Choose(match &self.rows {
            Rows::Models(rows) => Choice::Model {
                name: rows[row].name(),
                effort: rows[row].effort,
            },
            Rows::Efforts(levels) => Choice::Effort(levels[row]),
            Rows::Threads(rows) => Choice::Thread(rows[row].id),
            Rows::Tasks(rows) => Choice::Task(rows[row].id),
            Rows::Quit(..) => Choice::Quit(row == 1),
        })
    }

    /// The highlighted model's next or previous effort, wrapping around
    fn cycle(&mut self, direction: isize) {
        let selected = self.selected();
        if let (Rows::Models(rows), Some(row)) = (&mut self.rows, selected) {
            let row = &mut rows[row];
            let levels = row.efforts;
            if let Some(now) = levels.iter().position(|&l| Some(l) == row.effort) {
                let next = (now as isize + direction).rem_euclid(levels.len() as isize);
                row.effort = Some(levels[next as usize]);
            }
        }
    }

    fn find_matches(&mut self) {
        let needle: String = self.filter.chars().flat_map(char::to_lowercase).collect();
        self.matches = (0..self.rows.len())
            .filter(|&row| self.rows.matches(row, &needle))
            .collect();
    }

    /// Work out the matches again after the filter changed. The highlight stays on its row if that still matches,
    /// otherwise it goes to the one in use, otherwise to the top
    fn refilter(&mut self) {
        let before = self.selected();
        self.find_matches();
        let at = |row: usize| self.matches.iter().position(|&i| i == row);
        let selected = before
            .and_then(at)
            .or_else(|| self.current.and_then(at))
            .unwrap_or(0);
        self.list.reset(self.matches.len(), selected);
    }

    /// Returns where the cursor goes. `esc`: what Esc does, "back" or "close"
    pub fn render(&mut self, place: Place, esc: &str, buf: &mut Buffer) -> Option<Position> {
        self.arrows = None;
        let filter = Filter {
            text: &self.filter,
            cursor: usize::MAX,
        };
        let error = self.error.as_deref();
        let Some(modal) = Modal::open(place, Title::Page(self.title()), filter, error, buf) else {
            self.hide();
            return None;
        };
        self.area = modal.area;
        let needle: String = self.filter.chars().flat_map(char::to_lowercase).collect();
        let columns = Columns::new(&self.rows, usize::from(modal.body.width));
        let shown = self.list.show(modal.body);
        let first = shown.start;
        for entry in shown {
            let selected = entry == self.list.selected();
            let line = self.list.line(entry);
            let look = RowStyle::new(selected, line, buf);
            let row = self.matches[entry];
            // The provider is only written on the first row of its group (and the first one shown), so the groups
            // stand apart
            let group = |entry: usize| match &self.rows {
                Rows::Models(rows) => rows[self.matches[entry]].provider.as_str(),
                _ => "",
            };
            let starts_group = entry == first || group(entry - 1) != group(entry);
            let mark = if Some(row) == self.current {
                "●"
            } else {
                " "
            };
            let mut cells = Cells::new(look, mark);
            match &self.rows {
                Rows::Models(rows) => {
                    let row = &rows[row];
                    let provider = if starts_group { &row.provider } else { "" };
                    cells.quiet(provider, columns.lead, &needle);
                    cells.name(&row.id, columns.name, &needle);
                    let level = row.effort.unwrap_or_default();
                    if columns.effort > 0 && selected && !row.efforts.is_empty() {
                        let x = line.x + cells.next_x() as u16;
                        let right = x + level.width() as u16 + 3;
                        self.arrows = Some([x, right].map(|x| Position::new(x, line.y)));
                        cells.cell(&format!("‹ {level} ›"), columns.effort, look.name(), "");
                    } else {
                        cells.cell(&format!("  {level}"), columns.effort, look.quiet(), "");
                    }
                    let vision = if row.vision { "vision" } else { "" };
                    cells.quiet(vision, columns.vision, "");
                    cells.quiet(row.key.label(), columns.key, "");
                }
                Rows::Efforts(levels) => cells.name(levels[row], columns.name, &needle),
                Rows::Threads(rows) => {
                    cells.quiet(&rows[row].when, columns.lead, "");
                    cells.name(&rows[row].title, columns.name, &needle);
                }
                Rows::Tasks(rows) => {
                    let row = &rows[row];
                    cells.quiet(&row.id.to_string(), columns.lead, &needle);
                    cells.quiet(row.kind, columns.kind, &needle);
                    cells.name(&row.command, columns.name, &needle);
                    cells.quiet(&row.state, columns.state, &needle);
                }
                Rows::Quit(_, stop) => {
                    cells.name(Rows::answers(stop)[row], columns.name, &needle);
                }
            }
            Line::from(cells.spans).render(line, buf);
        }
        if self.matches.is_empty() {
            let empty = match &self.rows {
                Rows::Models(_) => "no matching model",
                Rows::Efforts(_) => "no matching effort",
                Rows::Threads(rows) if rows.is_empty() => "no threads in this project yet",
                Rows::Threads(_) => "no matching thread",
                Rows::Tasks(rows) if rows.is_empty() => {
                    "nothing has run in the background in this thread yet"
                }
                Rows::Tasks(_) => "no matching task",
                Rows::Quit(..) => "no matching answer",
            };
            let width = usize::from(modal.body.width) - 1;
            let quiet = Style::new().fg(MODEL_LABEL);
            buf.set_stringn(modal.body.x + 1, modal.body.y, empty, width, quiet);
        }
        modal.note(&self.note(columns.name, esc), buf);
        if let Some(position) = self.list.position() {
            modal.position(&position, buf);
        }
        modal.cursor
    }

    /// The bottom line: the keys, or what a thread's row has no room for
    fn note(&self, name_width: usize, esc: &str) -> String {
        let Some(row) = self.selected() else {
            return format!("Esc {esc}");
        };
        match &self.rows {
            // A long name is cut in its row, and may differ from the next one only at its end
            Rows::Models(rows) if rows[row].id.width() > name_width => rows[row].name(),
            Rows::Models(rows) if !rows[row].efforts.is_empty() => {
                format!("↑↓ choose · ←→ effort · Enter switch · Esc {esc}")
            }
            Rows::Models(_) | Rows::Efforts(_) => {
                format!("↑↓ choose · Enter switch · Esc {esc}")
            }
            Rows::Threads(rows) => {
                let row = &rows[row];
                let id = row.id.short();
                let parts = [&id, row.model.as_str(), row.live.unwrap_or_default()];
                let parts: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
                parts.join(" · ")
            }
            Rows::Tasks(_) => format!("↑↓ choose · Enter open · Esc {esc}"),
            Rows::Quit(question, _) => question.clone(),
        }
    }
}

/// How wide the columns are; 0 = not shown. They go by all the rows, so they don't jump while filtering
#[derive(Default)]
struct Columns {
    /// In front of the name: a model's provider, a thread's time, a task's number
    lead: usize,
    /// Which tasks are sub-agents
    kind: usize,
    name: usize,
    effort: usize,
    vision: usize,
    key: usize,
    /// How a task is doing
    state: usize,
}

impl Columns {
    fn new(rows: &Rows, width: usize) -> Self {
        let widest = |widths: &mut dyn Iterator<Item = usize>| widths.max().unwrap_or(0);
        let mut columns = Columns::default();
        let longest = match rows {
            Rows::Models(rows) => {
                columns.lead = widest(&mut rows.iter().map(|r| r.provider.width()))
                    .clamp(PROVIDER_WIDTH.start, PROVIDER_WIDTH.end - 1);
                // Room for ‹ › on every row, so nothing moves with the highlight
                let levels = rows.iter().flat_map(|r| r.efforts);
                columns.effort = widest(&mut levels.map(|level| level.width() + 4));
                columns.vision = widest(&mut rows.iter().map(|r| if r.vision { 6 } else { 0 }));
                columns.key = widest(&mut rows.iter().map(|r| r.key.label().width()));
                widest(&mut rows.iter().map(|r| r.id.width()))
            }
            Rows::Efforts(_) => 0,
            Rows::Threads(rows) => {
                columns.lead = widest(&mut rows.iter().map(|r| r.when.width())).max(9);
                widest(&mut rows.iter().map(|r| r.title.width()))
            }
            Rows::Tasks(rows) => {
                columns.lead = widest(&mut rows.iter().map(|r| r.id.to_string().len()));
                columns.kind = widest(&mut rows.iter().map(|r| r.kind.len()));
                // Room for one more digit, so that nothing moves every minute
                columns.state = widest(&mut rows.iter().map(|r| r.state.width() + 1));
                widest(&mut rows.iter().map(|r| r.command.width()))
            }
            Rows::Quit(..) => 0,
        };
        let wanted = longest.min(MIN_NAME_WIDTH);
        loop {
            let quiet = [
                columns.lead,
                columns.kind,
                columns.effort,
                columns.vision,
                columns.key,
                columns.state,
            ];
            let taken: usize = quiet.iter().filter(|&&w| w > 0).map(|w| w + GAP).sum();
            columns.name = width.saturating_sub(MARK + GAP + taken + END);
            if columns.name >= wanted || taken == 0 {
                return columns;
            }
            // The least needed first
            for column in [
                &mut columns.vision,
                &mut columns.key,
                &mut columns.kind,
                &mut columns.lead,
                &mut columns.effort,
                &mut columns.state,
            ] {
                if std::mem::take(column) > 0 {
                    break;
                }
            }
        }
    }
}

/// The columns of one row, put down from left to right
struct Cells {
    look: RowStyle,
    spans: Vec<Span<'static>>,
    used: usize,
}

impl Cells {
    fn new(look: RowStyle, mark: &str) -> Self {
        let mark = Span::styled(format!(" {mark}"), look.name().not_bold());
        Self {
            look,
            spans: vec![mark],
            used: MARK,
        }
    }

    /// Where the next column starts
    fn next_x(&self) -> usize {
        self.used + GAP
    }

    /// One column. Nothing for a column of no width
    fn cell(&mut self, text: &str, width: usize, style: Style, needle: &str) {
        if width == 0 {
            return;
        }
        let indent = text.len() - text.trim_start().len();
        let hit = find(text.trim_start(), needle).unwrap_or(0..0);
        self.spans.push(Span::raw(" ".repeat(GAP + indent)));
        let spans = self
            .look
            .text(text.trim_start(), width.saturating_sub(indent), style, hit);
        let shown: usize = spans.iter().map(Span::width).sum();
        self.spans.extend(spans);
        let pad = width.saturating_sub(indent + shown);
        self.spans.push(Span::raw(" ".repeat(pad)));
        self.used += GAP + width;
    }

    fn quiet(&mut self, text: &str, width: usize, needle: &str) {
        self.cell(text, width, self.look.quiet(), needle);
    }

    fn name(&mut self, text: &str, width: usize, needle: &str) {
        self.cell(text, width, self.look.name(), needle);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{PLACE, place, text};
    use super::*;
    use crate::ui::theme::{ACCENT, ON_ACCENT};
    use ratatui::style::Modifier;

    fn row(provider: &str, id: &str, vision: bool, key: KeyStatus) -> ModelRow {
        ModelRow {
            provider: provider.into(),
            id: id.into(),
            effort: None,
            efforts: &[],
            vision,
            key,
        }
    }

    fn thinking(provider: &str, id: &str, effort: &'static str) -> ModelRow {
        ModelRow {
            effort: Some(effort),
            efforts: &["low", "medium", "high", "xhigh"],
            ..row(provider, id, true, KeyStatus::AntLogin)
        }
    }

    fn models() -> Picker {
        let rows = vec![
            row("deepseek", "flash", true, KeyStatus::Found),
            thinking("anthropic", "opus", "high"),
            row("openrouter", "some/model", false, KeyStatus::Missing),
            thinking("anthropic", "haiku", "medium"),
        ];
        Picker::models(rows, Some(3))
    }

    fn many(n: usize) -> Picker {
        let rows = (0..n)
            .map(|i| row("a", &format!("m-{i:02}"), false, KeyStatus::Found))
            .collect();
        Picker::models(rows, None)
    }

    fn draw_in(picker: &mut Picker, place: Place) -> (Buffer, Vec<String>) {
        let mut buf = Buffer::empty(place.screen);
        picker.render(place, "back", &mut buf);
        let rows = text(&buf);
        (buf, rows)
    }

    fn draw(picker: &mut Picker) -> Vec<String> {
        draw_in(picker, PLACE).1
    }

    fn press(picker: &mut Picker, code: KeyCode) -> PageAction {
        picker.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn chosen(picker: &mut Picker) -> Option<Choice> {
        match press(picker, KeyCode::Enter) {
            PageAction::Choose(choice) => Some(choice),
            _ => None,
        }
    }

    fn mouse(picker: &mut Picker, kind: MouseEventKind, column: u16, row: u16) -> PageAction {
        picker.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn models_are_grouped_and_line_up_in_columns() {
        let mut picker = models();
        let rows = draw(&mut picker);
        assert_eq!(
            rows[3..7],
            [
                "  │     deepseek    flash                                 vision             │  ",
                "  │     anthropic   opus                        high      vision  ant login  │  ",
                "  │  ●              haiku                     ‹ medium ›  vision  ant login  │  ",
                "  │     openrouter  some/model                                    no key     │  ",
            ],
            "{rows:#?}"
        );
        assert!(rows[16].starts_with("  │  ↑↓ choose · ←→ effort · Enter switch · Esc back "));
        // It starts on the one in use, and moving doesn't move the columns
        press(&mut picker, KeyCode::Up);
        let rows = draw(&mut picker);
        assert!(rows[4].contains("  ‹ high ›    vision"), "{rows:#?}");
        assert!(rows[5].contains("    medium    vision"), "{rows:#?}");
        // The hint goes where there's nothing to change
        press(&mut picker, KeyCode::Up);
        assert!(draw(&mut picker)[16].contains("│  ↑↓ choose · Enter switch · Esc back "));
    }

    #[test]
    fn the_bar_and_the_matches_are_marked_in_the_tint() {
        let mut picker = models();
        picker.paste("opus");
        let (buf, _) = draw_in(&mut picker, PLACE);
        for x in 4..76 {
            assert_eq!((buf[(x, 3)].bg, buf[(x, 4)].bg == ACCENT), (ACCENT, false));
        }
        let name = &buf[(20, 3)];
        assert_eq!((name.symbol(), name.fg), ("o", ON_ACCENT));
        assert!(name.modifier.contains(Modifier::UNDERLINED));
        // In the provider and off the bar too: "an" is in anthropic, twice
        let mut picker = models();
        picker.paste("AN");
        press(&mut picker, KeyCode::Up);
        let (buf, rows) = draw_in(&mut picker, PLACE);
        assert!(rows[3].contains("anthropic   opus") && rows[4].contains("haiku"));
        let provider = &buf[(8, 3)];
        assert!(provider.modifier.contains(Modifier::UNDERLINED));
        assert!(!buf[(10, 3)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn filtering_matches_the_whole_name_and_keeps_the_highlight_on_its_row() {
        let mut picker = models();
        picker.paste("anthropic/HA\n");
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(
            chosen(&mut picker),
            Some(Choice::Model {
                name: "anthropic/haiku".into(),
                effort: Some("medium"),
            })
        );
        picker.paste("zz");
        let rows = draw(&mut picker);
        assert!(rows[3].starts_with("  │  no matching model "), "{rows:#?}");
        assert_eq!(chosen(&mut picker), None);
        for _ in 0..14 {
            press(&mut picker, KeyCode::Backspace);
        }
        // Everything is back, on the model in use
        assert!(draw(&mut picker)[5].contains("‹ medium ›"));
    }

    #[test]
    fn a_long_list_scrolls_with_page_keys_and_the_wheel() {
        let mut picker = many(30);
        let rows = draw(&mut picker);
        assert!(rows[3].contains("m-00") && rows[14].contains("m-11"));
        assert!(rows[17].trim_end().ends_with("─ 1/30 ─╯"), "{rows:#?}");
        press(&mut picker, KeyCode::PageDown);
        assert!(draw(&mut picker)[14].contains("m-12"));
        press(&mut picker, KeyCode::PageUp);
        press(&mut picker, KeyCode::PageUp);
        assert_eq!(picker.selected(), Some(0));
        draw(&mut picker);
        mouse(&mut picker, MouseEventKind::ScrollDown, 10, 5);
        assert!(draw(&mut picker)[3].contains("m-03"));
        // Not from outside the box
        mouse(&mut picker, MouseEventKind::ScrollDown, 10, 22);
        assert!(draw(&mut picker)[3].contains("m-03"));
    }

    #[test]
    fn a_click_needs_press_and_release_on_the_same_row_or_arrow() {
        let left = MouseButton::Left;
        let mut picker = models();
        draw(&mut picker);
        mouse(&mut picker, MouseEventKind::Down(left), 20, 3);
        let up = mouse(&mut picker, MouseEventKind::Up(left), 20, 4);
        assert!(matches!(up, PageAction::None));
        // From an arrow to the rest of its row is neither
        let [_, right] = picker.arrows.unwrap();
        mouse(&mut picker, MouseEventKind::Down(left), right.x, right.y);
        let up = mouse(&mut picker, MouseEventKind::Up(left), 20, right.y);
        assert!(matches!(up, PageAction::None));
        mouse(&mut picker, MouseEventKind::Down(left), 20, right.y);
        let up = mouse(&mut picker, MouseEventKind::Up(left), right.x, right.y);
        assert!(matches!(up, PageAction::None));
        assert!(draw(&mut picker)[5].contains("‹ medium ›"));
        mouse(&mut picker, MouseEventKind::Down(left), 20, 4);
        let up = mouse(&mut picker, MouseEventKind::Up(left), 60, 4);
        assert!(
            matches!(up, PageAction::Choose(Choice::Model { name, .. }) if name == "anthropic/opus")
        );
    }

    #[test]
    fn an_error_goes_when_the_highlight_moves_or_the_filter_changes() {
        let mut picker = models();
        for change in [KeyCode::Up, KeyCode::Char('a'), KeyCode::PageDown] {
            picker.fail("it is taken".into());
            assert!(draw(&mut picker)[16].starts_with("  │  ✗ it is taken "));
            press(&mut picker, change);
            assert!(!draw(&mut picker)[16].contains('✗'));
        }
    }

    #[test]
    fn long_names_are_cut_and_the_bottom_line_has_all_of_them() {
        let id = "vendor/a-routed-name-that-is-much-longer-than-its-column";
        let mut picker = Picker::models(vec![thinking("custom", id, "low")], Some(0));
        let rows = draw(&mut picker);
        assert!(rows[3].contains("vendor/a-routed") && rows[3].contains("…  ‹ low ›"));
        assert!(rows[16].contains(&format!("│  custom/{id} ")), "{rows:#?}");
    }

    #[test]
    fn narrow_screens_lose_the_quiet_columns_and_keep_the_name() {
        let shown = |width| draw_in(&mut models(), place(width, 24)).1.concat();
        let row = shown(60);
        assert!(!row.contains("vision") && row.contains("no key") && row.contains("‹ medium ›"));
        let row = shown(40);
        assert!(
            !row.contains("no key") && row.contains("‹ medium ›") && row.contains("some/model")
        );
        assert!(shown(20).contains("some/model"));
        for width in 1..90 {
            for height in 1..30 {
                let mut picker = models();
                picker.fail("a reason that may need more than one line".into());
                draw_in(&mut picker, place(width, height));
                let screen = Rect::new(0, 0, width, height);
                assert_eq!(picker.area.intersection(screen), picker.area);
            }
        }
    }

    #[test]
    fn threads_show_time_and_title_with_the_rest_below() {
        let thread = |title: &str, live, current| ThreadRow {
            id: ThreadId::new(),
            when: "2h ago".into(),
            title: title.into(),
            model: "a/b".into(),
            live,
            current,
        };
        let long = "修复登录页面的测试".repeat(8);
        let first = thread("Fix the  test", Some("in use"), false);
        // The short id is the time in milliseconds
        std::thread::sleep(std::time::Duration::from_millis(2));
        let rows = vec![first, thread(&long, None, true)];
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        let mut picker = Picker::threads(rows);
        let rows = draw(&mut picker);
        // Newest first, and that's where it starts, not on the current one
        assert!(
            rows[3].starts_with("  │     2h ago     Fix the test "),
            "{rows:#?}"
        );
        assert!(rows[4].starts_with("  │  ●  2h ago     修"), "{rows:#?}");
        assert!(rows[4].contains('…'));
        let note = format!("  │  {} · a/b · in use ", ids[0].short());
        assert!(rows[16].starts_with(&note), "{rows:#?}");
        // The id and the model are matched as well as the title
        for (text, found) in [
            (ids[1].short().as_str(), vec![1]),
            ("登录页", vec![1]),
            ("A/B", vec![0, 1]),
        ] {
            picker.filter.clear();
            picker.paste(text);
            assert_eq!(picker.matches, found, "{text}");
        }
        picker.list.reset(2, 0);
        press(&mut picker, KeyCode::Down);
        assert_eq!(chosen(&mut picker), Some(Choice::Thread(ids[1])));
    }
}
