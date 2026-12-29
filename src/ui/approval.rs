//! The approval panel: when the agent wants to make a call that is hard to undo (see tools::risk), it pops up in place
//! of the input box, says why it asks, and lets the user allow or deny.
//!
//! While it's shown it takes all keys: ↑↓ to choose, Enter to confirm, or press a shown shortcut directly. Esc means deny.
//! Clicking an option works too

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::messages::wrap;
use super::theme::{ACCENT, MUTED, ON_ACCENT, TOOL, WARNING};
use crate::sandbox::Until;
use crate::session::ApprovalInfo;

/// Show at most this many preview lines, more are elided
const MAX_PREVIEW_LINES: usize = 12;
/// A long path takes at most so many lines. Its middle is left out then: where it starts and ends matters
const MAX_TITLE_LINES: usize = 3;
const DOCKER: &str = "Careful: through Docker, commands can reach every file on this computer";

/// The user's choice
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// Run this call
    Allow,
    /// Open what it asks for, for so long
    Open(Until),
    /// Don't run it, nor the rest of the reply's calls. Or: don't open it
    Deny,
}

impl Choice {
    pub fn allowed(self) -> bool {
        self != Choice::Deny
    }

    pub fn scope(self) -> Option<Until> {
        match self {
            Choice::Open(until) => Some(until),
            _ => None,
        }
    }
}

/// Keep each shortcut and mouse target with its row so only visible choices can be selected.
struct OptionRow {
    choice: Choice,
    label: &'static str,
    key: char,
    area: Rect,
}

impl OptionRow {
    fn new(choice: Choice, label: &'static str, key: char) -> Self {
        Self {
            choice,
            label,
            key,
            area: Rect::default(),
        }
    }
}

pub struct ApprovalPrompt {
    /// On the border
    heading: &'static str,
    shortcuts: &'static str,
    /// First line: which tool, on what. Or: `Read `, and what the model wants to read
    verb: &'static str,
    title: String,
    /// Below it: why this call stops for approval, e.g. "pushes to a remote"
    about: Vec<(&'static str, String, Style)>,
    /// The preview below: content to write, lines to change, the full command
    preview: Vec<String>,
    options: Vec<OptionRow>,
    /// Index of the currently selected entry in options
    selected: usize,
    /// Where the whole panel was drawn last time, for the mouse
    area: Rect,
}

impl ApprovalPrompt {
    /// title and preview are the session's (tools::describe and tools::preview of the call)
    pub fn new(info: ApprovalInfo) -> Self {
        let preview = |text: &str| text.lines().map(str::to_string).collect();
        let quiet = Style::new().fg(MUTED);
        let Some(access) = info.access else {
            let mut about = vec![("asks because: ", info.reason, Style::new().fg(TOOL))];
            if !info.opens.is_empty() {
                about.push(("opens for this command: ", info.opens.join(", "), quiet));
            }
            return ApprovalPrompt {
                heading: " Approval needed ",
                shortcuts: " ↑↓ choose · Enter confirm · y allow · n / Esc deny ",
                verb: "",
                title: info.title,
                about,
                preview: preview(&info.preview),
                options: vec![
                    OptionRow::new(Choice::Allow, "Allow", 'y'),
                    OptionRow::new(Choice::Deny, "Deny", 'n'),
                ],
                selected: 0,
                area: Rect::default(),
            };
        };
        let mut about = Vec::new();
        if let Some(reason) = access.reason {
            about.push(("capy says: ", reason, quiet));
        }
        if let Some(opens) = access.opens {
            about.push(("opens: ", opens, quiet));
        }
        if access.what == "docker" {
            about.push(("", DOCKER.to_string(), Style::new().fg(WARNING)));
        }
        let mut options = vec![
            OptionRow::new(
                Choice::Open(Until::Once),
                "Once, until this reply ends",
                'y',
            ),
            OptionRow::new(Choice::Open(Until::Thread), "In this thread", 't'),
        ];
        if access.project {
            let project = Choice::Open(Until::Project);
            options.push(OptionRow::new(project, "In this project", 'p'));
        }
        options.push(OptionRow::new(Choice::Deny, "No", 'n'));
        // A call that names the file itself shows what it writes
        let is_call = info.title.split(' ').next() != Some(crate::tools::ACCESS_ROW);
        ApprovalPrompt {
            heading: " capy asks for access ",
            shortcuts: " ↑↓ choose · Enter confirm · n / Esc no ",
            verb: match (access.what.starts_with(['/', '~']), access.write) {
                (false, _) => "Use ",
                (true, false) => "Read ",
                (true, true) => "Write ",
            },
            title: access.what,
            about,
            preview: if is_call {
                preview(&info.preview)
            } else {
                Vec::new()
            },
            options,
            selected: 0,
            area: Rect::default(),
        }
    }

    /// What is asked, for a notification: the panel's first line. A command says by itself that it is one
    pub fn question(&self) -> String {
        let title = self.title.strip_prefix("bash  ").unwrap_or(&self.title);
        format!("{}{title}", self.verb)
    }

    /// Keys. Returns Some(choice) when a choice is made.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Choice> {
        let last = self.options.len() - 1;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Tab => self.selected = (self.selected + 1) % self.options.len(),
            KeyCode::Enter => return Some(self.options[self.selected].choice),
            KeyCode::Esc => return Some(Choice::Deny),
            KeyCode::Char(c) => {
                return self
                    .options
                    .iter()
                    .find(|row| row.key.eq_ignore_ascii_case(&c))
                    .map(|row| row.choice);
            }
            _ => {}
        }
        None
    }

    /// Mouse: moving over an option selects it, a click confirms
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Choice> {
        let pos = Position::new(mouse.column, mouse.row);
        let hovered = self.options.iter().position(|row| row.area.contains(pos))?;
        self.selected = hovered;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => Some(self.options[hovered].choice),
            _ => None,
        }
    }

    /// Whether the mouse is over the panel
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Height of the panel at this width: 2 border rows, the text, 1 empty row and 1 row per option
    pub fn height(&self, width: u16) -> u16 {
        let text = self.text(width.saturating_sub(4)).len() as u16;
        2 + text + 1 + self.options.len() as u16
    }

    /// What is asked: everything above the options. What the user has to judge wraps, so nothing of it is cut off
    fn text(&self, width: u16) -> Vec<Line<'static>> {
        let width = usize::from(width).saturating_sub(2).max(8);
        let mut lines = Vec::new();
        let mut title = format!("{}{}", self.verb, self.title);
        let most = width * MAX_TITLE_LINES - 2;
        let chars: Vec<char> = title.chars().collect();
        if wrap(&title, width).len() > MAX_TITLE_LINES && chars.len() > most {
            let start: String = chars[..most / 2].iter().collect();
            let end: String = chars[chars.len() - most / 2..].iter().collect();
            title = format!("{start}…{end}");
        }
        for (i, row) in wrap(&title, width).into_iter().enumerate() {
            let bold = self.verb.len().clamp(row.start, row.end);
            lines.push(Line::from(vec![
                Span::styled(if i == 0 { "◆ " } else { "  " }, Style::new().fg(TOOL)),
                Span::raw(title[row.start..bold].to_string()),
                Span::styled(title[bold..row.end].to_string(), Style::new().bold()),
            ]));
        }
        for (label, text, style) in &self.about {
            let all = format!("{label}{text}");
            for row in wrap(&all, width) {
                let split = label.len().clamp(row.start, row.end);
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(all[row.start..split].to_string(), Style::new().fg(MUTED)),
                    Span::styled(all[split..row.end].to_string(), *style),
                ]));
            }
        }
        for line in self.preview_lines() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(line.to_string(), preview_style(line)),
            ]));
        }
        lines
    }

    /// The preview lines to show: long previews are cut, with a final "…" line
    fn preview_lines(&self) -> Vec<&str> {
        let mut lines: Vec<&str> = self
            .preview
            .iter()
            .take(MAX_PREVIEW_LINES)
            .map(String::as_str)
            .collect();
        if self.preview.len() > MAX_PREVIEW_LINES {
            lines.push("…");
        }
        lines
    }
}

/// &mut: drawing also records where the options are, for the mouse
impl Widget for &mut ApprovalPrompt {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let tint = Style::new().fg(ACCENT);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(tint)
            .title(Span::styled(self.heading, tint.bold()))
            .title_bottom(Span::styled(self.shortcuts, Style::new().fg(MUTED)))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        self.area = area;
        block.render(area, buf);

        // On a small screen the options stay, and the text gives way
        let options = (self.options.len() as u16).min(inner.height);
        let mut lines = self.text(inner.width);
        lines.push(Line::default());
        lines.truncate((inner.height - options).into());
        let top = inner.y + lines.len() as u16;
        Paragraph::new(lines).render(inner, buf);
        for (i, row) in self.options.iter_mut().enumerate() {
            row.area = Rect::new(inner.x, top + i as u16, inner.width, 1).intersection(inner);
            if row.area.is_empty() {
                continue;
            }
            let (marker, style) = match i == self.selected {
                true => ("› ", Style::new().fg(ON_ACCENT).bg(ACCENT)),
                false => ("  ", Style::new()),
            };
            buf.set_style(row.area, style);
            let text = format!("{marker}{} ({})", row.label, row.key);
            buf.set_stringn(row.area.x, row.area.y, text, row.area.width.into(), style);
        }
    }
}

/// Preview lines starting with + are added lines (green), - are removed lines (red), everything else is dim
fn preview_style(line: &str) -> Style {
    if line.starts_with("+ ") {
        Style::new().fg(Color::Green)
    } else if line.starts_with("- ") {
        Style::new().fg(Color::Red)
    } else {
        Style::new().fg(MUTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;
    use crate::tools;
    use ratatui::crossterm::event::KeyModifiers;
    use serde_json::json;

    /// The panel for a call, with the session's title and preview
    fn for_call(call: &ToolCall, reason: &str) -> ApprovalPrompt {
        ApprovalPrompt::new(ApprovalInfo {
            title: tools::describe(call),
            reason: reason.into(),
            preview: tools::preview(call),
            ..ApprovalInfo::default()
        })
    }

    fn prompt() -> ApprovalPrompt {
        for_call(
            &ToolCall {
                id: "1".to_string(),
                name: "bash".to_string(),
                arguments: json!({"command": "git push origin main"}),
            },
            "pushes to a remote",
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_choose() {
        let mut p = prompt();
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        assert_eq!(p.handle_key(key(KeyCode::Down)), None);
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Deny));
        // Pressing down at the end stays on the last one
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Deny));
        // Tab cycles back to the first one
        p.handle_key(key(KeyCode::Tab));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        for c in ['y', 'Y'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), Some(Choice::Allow));
        }
        for c in ['n', 'N'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), Some(Choice::Deny));
        }
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(Choice::Deny));
        // The old shortcuts are gone
        for c in ['t', 'a', '1', 'x'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), None);
        }
    }

    fn draw(p: &mut ApprovalPrompt) -> Vec<String> {
        let area = Rect::new(0, 10, 80, p.height(80));
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf);
        (area.y..area.bottom())
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn click(row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn shows_the_reason_and_only_allow_or_deny() {
        let mut p = prompt();
        // Borders + title + reason + empty line + 2 options (a short command has no preview)
        assert_eq!(p.height(80), 7);
        let rows = draw(&mut p);
        assert!(
            rows[1].contains("◆ bash  git push origin main"),
            "{rows:#?}"
        );
        assert!(
            rows[2].contains("  asks because: pushes to a remote"),
            "{rows:#?}"
        );
        assert!(rows[4].contains("› Allow (y)"), "{rows:#?}");
        assert!(rows[5].contains("  Deny (n)"), "{rows:#?}");
        assert!(rows[6].contains("↑↓ choose · Enter confirm · y allow · n / Esc deny"));
        let text = rows.join("\n");
        assert!(!text.contains("this turn") && !text.contains("full access"));
    }

    #[test]
    fn click_an_option() {
        let mut p = prompt();
        draw(&mut p);
        assert_eq!(p.handle_mouse(click(14)), Some(Choice::Allow));
        assert_eq!(p.handle_mouse(click(15)), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(12)), None);
        assert_eq!(p.handle_mouse(click(16)), None);
    }

    #[test]
    fn the_reason_comes_before_the_preview() {
        let mut p = for_call(
            &ToolCall {
                id: "2".into(),
                name: "write_file".into(),
                arguments: json!({"path": "/tmp/capy-elsewhere.txt", "content": "y"}),
            },
            "writes outside the workspace",
        );
        let rows = draw(&mut p);
        assert!(
            rows[2].contains("asks because: writes outside the workspace"),
            "{rows:#?}"
        );
        assert!(
            rows[3].contains("Create file") && rows[4].contains("+ y"),
            "{rows:#?}"
        );
    }
}
