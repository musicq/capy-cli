//! `/sandbox`: what is open besides the project and for how long, closing it again, and the switch

use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::{Modal, PageAction, Place, RowStyle};
use crate::sandbox::{self, Info, Opening, State, Until};
use crate::skills::truncate_description;
use crate::ui::messages::wrap;
use crate::ui::theme::MODEL_LABEL;

/// `read ` and `write`, and the longest word of [`until`], with the gaps before them
const HOW: usize = 7;
const UNTIL: usize = 23;
/// Below this a row's three parts don't fit side by side
const ONE_LINE: usize = 54;
const FILES: &str = "commands can reach all your files";

pub struct SandboxPage {
    info: Info,
    /// How many MCP servers there are
    mcp: usize,
    home: Option<std::path::PathBuf>,
    selected: usize,
    /// The first opening shown
    top: usize,
    area: Rect,
    /// Where the openings are, and how many rows each takes
    list: Rect,
    tall: u16,
}

fn until(opening: &Opening) -> &'static str {
    match opening.until {
        Until::Once => "until this reply ends",
        Until::Thread => "this thread",
        Until::Project => "this project",
        Until::Always => "always",
    }
}

/// `read` or `write`; a group and a variable are just open
fn how(opening: &Opening) -> &'static str {
    match (opening.what.starts_with('/'), opening.write) {
        (false, _) => "",
        (true, false) => "read",
        (true, true) => "write",
    }
}

impl SandboxPage {
    pub fn new(info: Info, mcp: usize, home: Option<&Path>) -> Self {
        Self {
            info,
            mcp,
            home: home.map(Path::to_path_buf),
            selected: 0,
            top: 0,
            area: Rect::default(),
            list: Rect::default(),
            tall: 1,
        }
    }

    pub fn update(&mut self, info: Info) {
        self.info = info;
        self.selected = self.selected.min(self.info.open.len().saturating_sub(1));
    }

    fn step(&mut self, down: bool) {
        let last = self.info.open.len().saturating_sub(1);
        self.selected = match down {
            true => (self.selected + 1).min(last),
            false => self.selected.saturating_sub(1),
        };
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PageAction {
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        match key.code {
            KeyCode::Up => self.step(false),
            KeyCode::Down => self.step(true),
            KeyCode::Char('p') if ctrl => self.step(false),
            KeyCode::Char('n') if ctrl => self.step(true),
            KeyCode::Esc => return PageAction::Close,
            KeyCode::Char('d' | 'D') if !ctrl => {
                if let Some(opening) = self.info.open.get(self.selected) {
                    return PageAction::CloseAccess(opening.clone());
                }
            }
            KeyCode::Char('o' | 'O') if !ctrl => match self.info.state {
                State::On => return PageAction::Sandbox(false),
                State::Off | State::OffForGood => return PageAction::Sandbox(true),
                State::Unavailable => {}
            },
            _ => {}
        }
        PageAction::None
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> PageAction {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp if self.contains(pos) => self.step(false),
            MouseEventKind::ScrollDown if self.contains(pos) => self.step(true),
            _ if self.list.contains(pos) => {
                let row = self.top + usize::from((pos.y - self.list.y) / self.tall.max(1));
                if row < self.info.open.len() {
                    self.selected = row;
                }
            }
            _ => {}
        }
        PageAction::None
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.list = Rect::default();
    }

    fn head(&self) -> (&'static str, String) {
        let info = &self.info;
        match info.state {
            State::On => match &info.project {
                Some(project) => ("On", format!("commands stay inside {project}")),
                None => (
                    "On",
                    "there is no project here, so your files are closed".into(),
                ),
            },
            State::Off => ("Off in this thread", FILES.into()),
            State::OffForGood => ("Off for good (~/.capy/sandbox.toml)", FILES.into()),
            State::Unavailable => {
                let reason = info.reason.as_deref().unwrap_or("unknown reason");
                let help = info.help.as_ref().map(|help| format!(". {help}"));
                let help = help.unwrap_or_default();
                ("Not available here", format!("{reason}. So {FILES}{help}"))
            }
        }
    }

    /// The text above and below the list
    fn text(&self, width: usize) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
        let quiet = Style::new().fg(MODEL_LABEL);
        let (state, rest) = self.head();
        let all = format!("{state} · {rest}");
        let mut above: Vec<Line> = Vec::new();
        for part in wrap(&all, width) {
            let bold = state.len().clamp(part.start, part.end);
            above.push(Line::from(vec![
                Span::styled(all[part.start..bold].to_string(), Style::new().bold()),
                Span::styled(all[bold..part.end].to_string(), quiet),
            ]));
        }
        let add = |lines: &mut Vec<Line<'static>>, text: &str| {
            for part in wrap(text, width) {
                lines.push(Line::styled(text[part].to_string(), quiet));
            }
        };
        if let Some(problem) = &self.info.problem {
            add(&mut above, &format!("⚠ {problem}"));
        }
        let mut below = Vec::new();
        if self.info.state == State::Unavailable {
            return (above, below);
        }
        above.push(Line::default());
        match self.info.open.is_empty() {
            true => add(
                &mut above,
                "Nothing else is open · /allow <path> opens something",
            ),
            false => add(&mut above, "Open besides this project"),
        }
        below.push(Line::default());
        if self.info.state == State::On {
            add(
                &mut below,
                "Also open: tools, their caches and temp folders",
            );
            add(
                &mut below,
                "Closed: the rest of your home folder, keys, Docker, other apps",
            );
        }
        add(
            &mut below,
            &match self.mcp {
                0 => "Not covered: the network".to_string(),
                n => format!("Not covered: the network, MCP servers ({n})"),
            },
        );
        if let Some(help) = &self.info.help {
            add(&mut below, help);
        }
        (above, below)
    }

    fn note(&self, esc: &str, width: usize) -> String {
        let mut parts = Vec::new();
        if !self.info.open.is_empty() {
            parts.extend(["↑↓ choose".to_string(), "D close it".into()]);
        }
        match self.info.state {
            // How to leave must not be cut off
            State::On if width < ONE_LINE => parts.push("O turn off".into()),
            State::On => parts.push("O turn off for this thread".into()),
            State::Off | State::OffForGood => parts.push("O turn on".into()),
            State::Unavailable => {}
        }
        parts.push(format!("Esc {esc}"));
        parts.join(" · ")
    }

    pub fn render(&mut self, place: Place, esc: &str, buf: &mut Buffer) {
        // One cell in, as the title and the note
        let width = usize::from(place.text_columns()).saturating_sub(2);
        let (above, below) = self.text(width);
        self.tall = if width < ONE_LINE { 2 } else { 1 };
        let open = self.info.open.len() as u16;
        let rows = above.len() as u16 + open * self.tall + below.len() as u16;
        let Some(modal) = Modal::open_text(place, "Sandbox", rows, buf) else {
            return self.hide();
        };
        self.area = modal.area;
        modal.note(&self.note(esc, width), buf);
        let body = modal.body;
        let line = |y: u16, line: Line, buf: &mut Buffer| {
            if y < body.bottom() {
                let area = Rect::new(body.x + 1, y, body.width.saturating_sub(2), 1);
                line.render(area, buf);
            }
        };
        let mut y = body.y;
        // When there is little room, the list goes before what is said about it
        let fixed = above.len() as u16;
        let room = body.height.saturating_sub(fixed);
        let least = (open * self.tall).min(room);
        let below = match room.saturating_sub(least) >= below.len() as u16 {
            true => below,
            false => Vec::new(),
        };
        for text in above {
            line(y, text, buf);
            y += 1;
        }
        let shown = usize::from((room / self.tall).min(open));
        self.top = self.top.min(self.info.open.len().saturating_sub(shown));
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + shown.max(1) {
            self.top = self.selected + 1 - shown.max(1);
        }
        self.list = Rect::new(body.x, y, body.width, shown as u16 * self.tall);
        for (i, opening) in self.info.open.iter().enumerate().skip(self.top).take(shown) {
            let row = Rect::new(body.x, y, body.width, self.tall);
            let look = RowStyle::new(i == self.selected, row, buf);
            let what = match opening.what.starts_with('/') {
                true => sandbox::tilde(Path::new(&opening.what), self.home.as_deref()),
                false => opening.what.clone(),
            };
            let (how, until) = (how(opening), until(opening));
            let x = body.x + 1;
            if self.tall == 2 {
                buf.set_stringn(x, y, truncate_description(&what, width), width, look.name());
                let how = if how.is_empty() {
                    ""
                } else {
                    &format!("{how} · ")
                };
                buf.set_stringn(
                    x + 2,
                    y + 1,
                    format!("{how}{until}"),
                    width - 2,
                    look.quiet(),
                );
            } else {
                let room = width - HOW - UNTIL;
                let widest = |o: &Opening| {
                    let path = Path::new(&o.what);
                    sandbox::tilde(path, self.home.as_deref()).width()
                };
                let name = self.info.open.iter().map(widest).max().unwrap_or(0) + 3;
                let name = name.clamp(20.min(room), room);
                let shown = truncate_description(&what, name - 2);
                buf.set_stringn(x, y, shown, name, look.name());
                buf.set_stringn(x + name as u16, y, how, HOW, look.quiet());
                buf.set_stringn(x + (name + HOW) as u16, y, until, UNTIL, look.quiet());
            }
            y += self.tall;
        }
        for text in below {
            line(y, text, buf);
            y += 1;
        }
    }
}
