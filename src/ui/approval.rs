//! The approval panel: when the agent wants to make a call that is hard to undo (see tools::risk), it pops up in place
//! of the input box, says why it asks, and lets the user allow or deny.
//!
//! While it's shown it takes all keys: ↑↓ to choose, Enter to confirm, or press a shown shortcut directly. Esc means deny.
//! Clicking an option works too

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::theme::{ACCENT, MUTED, TOOL};

/// Show at most this many preview lines, more are elided
const MAX_PREVIEW_LINES: usize = 12;
/// The user's choice
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// Run this call
    Allow,
    /// Don't run it, nor the rest of the reply's calls
    Deny,
}

impl Choice {
    pub fn allowed(self) -> bool {
        self == Choice::Allow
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
    /// First line: which tool, on what
    title: String,
    /// Second line: why this call stops for approval, e.g. "pushes to a remote"
    reason: String,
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
    pub fn new(title: String, reason: &str, preview: &str) -> Self {
        let options = vec![
            OptionRow::new(Choice::Allow, "Allow", 'y'),
            OptionRow::new(Choice::Deny, "Deny", 'n'),
        ];
        ApprovalPrompt {
            title,
            reason: reason.to_string(),
            preview: preview.lines().map(str::to_string).collect(),
            options,
            selected: 0,
            area: Rect::default(),
        }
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
            KeyCode::Char(c @ '1'..='9') => {
                return self
                    .options
                    .get(c as usize - '1' as usize)
                    .map(|row| row.choice);
            }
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

    /// Height of the panel: 2 border rows + 1 title row + 1 reason row + preview + 1 empty row + 1 row per option
    pub fn height(&self) -> u16 {
        let preview = self.preview_lines().len() as u16;
        2 + 2 + preview + 1 + self.options.len() as u16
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
        let shortcuts = " ↑↓ choose · Enter confirm · y allow · n / Esc deny ";
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(TOOL))
            .title(Span::styled(
                " Approval needed ",
                Style::new().fg(TOOL).bold(),
            ))
            .title_bottom(Span::styled(shortcuts, Style::new().fg(MUTED)))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        self.area = area;

        let mut lines = vec![Line::from(vec![
            Span::styled("◆ ", Style::new().fg(TOOL)),
            Span::styled(self.title.clone(), Style::new().bold()),
        ])];
        lines.push(Line::from(vec![
            Span::styled("  asks because: ", Style::new().fg(MUTED)),
            Span::styled(self.reason.clone(), Style::new().fg(TOOL)),
        ]));
        for line in self.preview_lines() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(line.to_string(), preview_style(line)),
            ]));
        }
        lines.push(Line::default());

        // The row where options start (relative to the panel's inside)
        let first_option = lines.len() as u16;
        for (i, row) in self.options.iter_mut().enumerate() {
            let selected = i == self.selected;
            let (marker, style) = if selected {
                ("› ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                ("  ", Style::new())
            };
            lines.push(Line::from(vec![
                Span::styled(marker, style),
                Span::styled(format!("{}. {}", i + 1, row.label), style),
                Span::styled(format!("  {}", row.key), Style::new().fg(MUTED)),
            ]));
            // The whole row counts as a click on this option
            row.area = Rect::new(inner.x, inner.y + first_option + i as u16, inner.width, 1)
                .intersection(inner);
        }

        // No wrapping: long lines are cut, so the panel height can be computed exactly
        Paragraph::new(lines).block(block).render(area, buf);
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
        ApprovalPrompt::new(tools::describe(call), reason, &tools::preview(call))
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
        for c in ['y', 'Y', '1'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), Some(Choice::Allow));
        }
        for c in ['n', 'N', '2'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), Some(Choice::Deny));
        }
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(Choice::Deny));
        // The old shortcuts are gone
        for c in ['t', 'a', '3', 'x'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), None);
        }
    }

    fn draw(p: &mut ApprovalPrompt) -> Vec<String> {
        let area = Rect::new(0, 10, 80, p.height());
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
        assert_eq!(p.height(), 7);
        let rows = draw(&mut p);
        assert!(
            rows[1].contains("◆ bash  git push origin main"),
            "{rows:#?}"
        );
        assert!(
            rows[2].contains("  asks because: pushes to a remote"),
            "{rows:#?}"
        );
        assert!(rows[4].contains("› 1. Allow  y"), "{rows:#?}");
        assert!(rows[5].contains("  2. Deny  n"), "{rows:#?}");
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
