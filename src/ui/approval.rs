//! The approval panel: when the agent wants to change files or run a command, it pops up in place of the input box and asks the user.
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
use crate::llm::ToolCall;
use crate::tools;

/// Show at most this many preview lines, more are elided
const MAX_PREVIEW_LINES: usize = 12;
/// The user's choice
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// Allow this once
    Allow,
    /// Allow file changes until this turn ends, still asking before commands
    AllowTurn,
    /// Allow, and switch to full access so it never asks again
    AllowAll,
    Deny,
}

impl Choice {
    pub fn allowed(self) -> bool {
        self != Choice::Deny
    }
}

/// Use the same list for offering and honoring the grant. New tools should still ask by default.
pub fn is_file_change(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "edit_file" | "write_file")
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
    /// The preview below: content to write, lines to change, the full command
    preview: Vec<String>,
    options: Vec<OptionRow>,
    /// Index of the currently selected entry in options
    selected: usize,
    /// Where the whole panel was drawn last time, for the mouse
    area: Rect,
}

impl ApprovalPrompt {
    pub fn new(call: &ToolCall) -> Self {
        let preview = tools::preview(call);
        let mut options = vec![OptionRow::new(Choice::Allow, "Allow", 'y')];
        if is_file_change(call) {
            options.push(OptionRow::new(
                Choice::AllowTurn,
                "Allow file changes for the rest of this turn",
                't',
            ));
        }
        options.push(OptionRow::new(
            Choice::AllowAll,
            "Allow, don't ask again (switch to full access)",
            'a',
        ));
        options.push(OptionRow::new(Choice::Deny, "Deny", 'n'));
        ApprovalPrompt {
            title: tools::describe(call),
            preview: preview.lines().map(str::to_string).collect(),
            options,
            selected: 0,
            area: Rect::default(),
        }
    }

    /// Keys. Returns Some(choice) when a choice is made.
    /// Shift+Tab isn't here: it's the global mode switch key and App takes it first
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

    /// Height of the panel: 2 border rows + 1 title row + preview + 1 empty row + 1 row per option
    pub fn height(&self) -> u16 {
        let preview = self.preview_lines().len() as u16;
        2 + 1 + preview + 1 + self.options.len() as u16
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
        let shortcuts = if self
            .options
            .iter()
            .any(|row| row.choice == Choice::AllowTurn)
        {
            " ↑↓ choose · Enter confirm · y allow · t this turn · a allow all · n/Esc deny "
        } else {
            " ↑↓ choose · Enter confirm · y allow · a allow all · n / Esc deny "
        };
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
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::AllowTurn));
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

    fn draw(p: &mut ApprovalPrompt) -> String {
        let area = Rect::new(0, 10, 80, p.height());
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf);
        buf.content.iter().map(|cell| cell.symbol()).collect()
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
    fn click_an_option() {
        let mut p = prompt();
        // Borders + title + 2 preview lines + empty line + 4 options
        assert_eq!(p.height(), 10);
        draw(&mut p);
        assert_eq!(p.handle_mouse(click(18)), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(17)), Some(Choice::AllowAll));
        assert_eq!(p.handle_mouse(click(16)), Some(Choice::AllowTurn));
        assert_eq!(p.handle_mouse(click(15)), Some(Choice::Allow));
        assert_eq!(p.handle_mouse(click(12)), None);
    }

    #[test]
    fn file_changes_offer_turn_approval() {
        let write = ApprovalPrompt::new(&ToolCall {
            id: "2".into(),
            name: "write_file".into(),
            arguments: json!({"path": "a.rs", "content": "y"}),
        });
        for mut p in [prompt(), write] {
            let text = draw(&mut p);
            assert!(text.contains("2. Allow file changes for the rest of this turn  t"));
            assert!(text.contains("n/Esc deny"));
            for c in ['t', 'T', '2'] {
                assert_eq!(p.handle_key(key(KeyCode::Char(c))), Some(Choice::AllowTurn));
            }
            assert_eq!(p.handle_key(key(KeyCode::Char('1'))), Some(Choice::Allow));
            assert_eq!(
                p.handle_key(key(KeyCode::Char('3'))),
                Some(Choice::AllowAll)
            );
            assert_eq!(p.handle_key(key(KeyCode::Char('4'))), Some(Choice::Deny));
        }
    }

    #[test]
    fn bash_keeps_three_choices() {
        let mut p = ApprovalPrompt::new(&ToolCall {
            id: "3".into(),
            name: "bash".into(),
            arguments: json!({"command": "pwd"}),
        });
        let text = draw(&mut p);
        assert!(!text.contains("this turn"));
        assert!(text.contains("2. Allow, don't ask again"));
        assert!(text.contains("3. Deny"));
        for c in ['t', 'T', '4'] {
            assert_eq!(p.handle_key(key(KeyCode::Char(c))), None);
        }
        assert_eq!(
            p.handle_key(key(KeyCode::Char('2'))),
            Some(Choice::AllowAll)
        );
        assert_eq!(p.handle_key(key(KeyCode::Char('3'))), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(13)), Some(Choice::Allow));
        assert_eq!(p.handle_mouse(click(14)), Some(Choice::AllowAll));
        assert_eq!(p.handle_mouse(click(15)), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(16)), None);
    }
}
