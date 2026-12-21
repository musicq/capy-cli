//! The approval panel: when the agent wants to change files or run a command, it pops up in place of the input box and asks the user.
//!
//! While it's shown it takes all keys: ↑↓ to choose, Enter to confirm, or press y / a / n directly; Esc means deny.
//! Clicking an option works too

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::theme::{ACCENT, MUTED, TOOL};
use crate::llm::ToolCall;
use crate::tools;

/// Show at most this many preview lines, more are elided
const MAX_PREVIEW_LINES: usize = 12;
/// The user's choice
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// Allow this once
    Allow,
    /// Allow, and switch to full access so it never asks again
    AllowAll,
    Deny,
}

impl Choice {
    pub fn allowed(self) -> bool {
        self != Choice::Deny
    }
}

/// Options: choice, label, shortcut key. The order is the order on screen
const OPTIONS: [(Choice, &str, &str); 3] = [
    (Choice::Allow, "Allow", "y"),
    (
        Choice::AllowAll,
        "Allow, don't ask again (switch to full access)",
        "a",
    ),
    (Choice::Deny, "Deny", "n"),
];

pub struct ApprovalPrompt {
    /// First line: which tool, on what
    title: String,
    /// The preview below: content to write, lines to change, the full command
    preview: Vec<String>,
    /// Index of the currently selected entry in OPTIONS
    selected: usize,
    /// Where the whole panel and each option were drawn last time; the mouse needs it
    area: Rect,
    option_areas: [Rect; OPTIONS.len()],
}

impl ApprovalPrompt {
    pub fn new(call: &ToolCall) -> Self {
        let preview = tools::preview(call);
        ApprovalPrompt {
            title: tools::describe(call),
            preview: preview.lines().map(str::to_string).collect(),
            selected: 0,
            area: Rect::default(),
            option_areas: [Rect::default(); OPTIONS.len()],
        }
    }

    /// Keys. Returns Some(choice) when a choice is made.
    /// Shift+Tab isn't here: it's the global mode switch key and App takes it first
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Choice> {
        let last = OPTIONS.len() - 1;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Tab => self.selected = (self.selected + 1) % OPTIONS.len(),
            KeyCode::Enter => return Some(OPTIONS[self.selected].0),
            KeyCode::Char('y' | 'Y' | '1') => return Some(Choice::Allow),
            KeyCode::Char('a' | 'A' | '2') => return Some(Choice::AllowAll),
            KeyCode::Char('n' | 'N' | '3') | KeyCode::Esc => return Some(Choice::Deny),
            _ => {}
        }
        None
    }

    /// Mouse: moving over an option selects it, a click confirms
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Choice> {
        let pos = Position::new(mouse.column, mouse.row);
        let hovered = self
            .option_areas
            .iter()
            .position(|area| area.contains(pos))?;
        self.selected = hovered;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => Some(OPTIONS[hovered].0),
            _ => None,
        }
    }

    /// Whether the mouse is over the panel
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Height of the panel: 2 border rows + 1 title row + preview + 1 empty row + 1 row per option
    pub fn height(&self) -> u16 {
        let preview = self.preview_lines().len() as u16;
        2 + 1 + preview + 1 + OPTIONS.len() as u16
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
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(TOOL))
            .title(Span::styled(
                " Approval needed ",
                Style::new().fg(TOOL).bold(),
            ))
            .title_bottom(Span::styled(
                " ↑↓ choose · Enter confirm · y allow · a allow all · n / Esc deny ",
                Style::new().fg(MUTED),
            ))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        self.area = area;

        let mut lines = vec![Line::from(vec![
            Span::styled("◆ ", Style::new().fg(TOOL)),
            Span::styled(self.title.clone(), Style::new().bold()),
        ])];
        for line in self.preview_lines() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(line.to_string(), preview_style(line)),
            ]));
        }
        lines.push(Line::default());

        // The row where options start (relative to the panel's inside)
        let first_option = lines.len() as u16;
        for (i, (_, label, key)) in OPTIONS.iter().enumerate() {
            let selected = i == self.selected;
            let (marker, style) = if selected {
                ("› ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                ("  ", Style::new())
            };
            lines.push(Line::from(vec![
                Span::styled(marker, style),
                Span::styled(format!("{}. {label}", i + 1), style),
                Span::styled(format!("  {key}"), Style::new().fg(MUTED)),
            ]));
            // The whole row counts as a click on this option
            self.option_areas[i] =
                Rect::new(inner.x, inner.y + first_option + i as u16, inner.width, 1)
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
    use ratatui::crossterm::event::KeyModifiers;
    use serde_json::json;

    fn prompt() -> ApprovalPrompt {
        ApprovalPrompt::new(&ToolCall {
            id: "1".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({
                "path": "a.rs",
                "edits": [{"old_string": "x", "new_string": "y"}],
            }),
        })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_choose() {
        let mut p = prompt();
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        assert_eq!(p.handle_key(key(KeyCode::Down)), None);
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::AllowAll));
        // Pressing down at the end stays on the last one
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Deny));
        // Tab cycles back to the first one
        p.handle_key(key(KeyCode::Tab));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        assert_eq!(
            p.handle_key(key(KeyCode::Char('a'))),
            Some(Choice::AllowAll)
        );
        assert_eq!(p.handle_key(key(KeyCode::Char('n'))), Some(Choice::Deny));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(Choice::Deny));
        assert_eq!(p.handle_key(key(KeyCode::Char('x'))), None);
    }

    #[test]
    fn click_an_option() {
        let mut p = prompt();
        // Border + title + 2 preview lines + empty line + 3 options
        assert_eq!(p.height(), 9);
        let area = Rect::new(0, 10, 40, p.height());
        let mut buf = Buffer::empty(area);
        (&mut p).render(area, &mut buf);
        // Options start at row 10 + 1 (border) + 4 = 15; "Deny" is the third, at row 17
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(p.handle_mouse(click(17)), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(16)), Some(Choice::AllowAll));
        assert_eq!(p.handle_mouse(click(15)), Some(Choice::Allow));
        assert_eq!(p.handle_mouse(click(12)), None);
    }
}
