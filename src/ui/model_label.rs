//! The current model, shown as a quiet label in the right corner of the input box's top border: `opus 5.5 high`.
//!
//! Hover shows the hand pointer, press and release both on it is a click, and clicking it opens the model page like
//! `/model` does. It only gets plain strings, so it doesn't depend on the model table's types

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, MODEL_LABEL};

/// What the label shows, as plain strings. App fills it in from the current model at render time
pub struct ModelName<'a> {
    /// The model's id, e.g. "claude-opus-5-5"; shown short (`opus 5.5`)
    pub id: &'a str,
    /// Thinking effort, e.g. "high". None = not shown
    pub effort: Option<&'a str>,
}

/// The model label in the right corner of the input box's top border. It remembers where it was drawn
/// and whether it's hovered or pressed, so App keeps one around
#[derive(Default)]
pub struct ModelLabel {
    /// The area the label took when last drawn; the mouse uses it for hover and clicks. Empty = not shown now
    area: Rect,
    /// The mouse is over the label
    hovered: bool,
    /// The left button was pressed on the label. Only counts as a click if it's still on the label when released
    pressed: bool,
}

impl ModelLabel {
    /// Whether the mouse is over the label. Used to switch to the hand pointer
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether a click started on the label and hasn't been released yet
    pub fn is_pressed(&self) -> bool {
        self.pressed
    }

    /// Handle a mouse event. Returns true when the user clicked, meaning the models should be listed
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered = self.contains(pos);
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = self.contains(pos);
                false
            }
            MouseEventKind::Up(MouseButton::Left) => {
                std::mem::take(&mut self.pressed) && self.contains(pos)
            }
            _ => false,
        }
    }

    /// The label is no longer shown (a panel took the input box's place): an invisible label can't be hovered or clicked
    pub fn hide(&mut self) {
        *self = Self::default();
    }

    /// Draw on the input box's top border row, right-aligned. border is the drawable range without the rounded
    /// corners. Returns the cells used: 0 when there's no room
    pub fn render(&mut self, name: &ModelName, border: Rect, buf: &mut Buffer) -> u16 {
        let Some(line) = self.line(name, border.width) else {
            self.area = Rect::default();
            return 0;
        };
        let width = line.width() as u16;
        self.area = Rect::new(border.right() - width, border.y, width, 1);
        line.render(self.area, buf);
        width
    }

    /// The longest form that fits in room cells, padded with one blank cell on each side:
    /// `opus 5.5 high`, then `opus 5.5`; None if not even that fits
    fn line(&self, name: &ModelName, room: u16) -> Option<Line<'static>> {
        // The name carries the label; the effort is quieter still
        let (main, quiet) = if self.hovered {
            let accent = Style::new().fg(ACCENT).bold();
            (accent, accent)
        } else {
            let main = Style::new().fg(MODEL_LABEL);
            (main, main.add_modifier(Modifier::DIM))
        };
        let short = short_name(name.id);
        let effort = name.effort.map(|effort| format!(" {effort}"));
        for effort in [effort.as_deref(), None] {
            let width = short.width() + effort.map_or(0, str::width);
            if width + 2 > usize::from(room) {
                continue;
            }
            let mut spans = vec![Span::styled(format!(" {short}"), main)];
            if let Some(effort) = effort {
                spans.push(Span::styled(effort.to_string(), quiet));
            }
            spans.push(Span::styled(" ", main));
            return Some(Line::from(spans));
        }
        None
    }
}

/// A model's id the way people say it: `claude-opus-5-5` is `opus 5.5`, `deepseek-v4-pro` is `deepseek v4 pro`.
/// Words are split at "-", numbers next to each other become one version, and a release date at the end goes
pub fn short_name(id: &str) -> String {
    let rest = id.strip_prefix("claude-").unwrap_or(id);
    let mut parts: Vec<&str> = rest.split('-').filter(|part| !part.is_empty()).collect();
    // `claude-sonnet-4-5-20250929`
    if parts.len() > 1
        && parts
            .last()
            .is_some_and(|last| last.len() == 8 && last.bytes().all(|b| b.is_ascii_digit()))
    {
        parts.pop();
    }
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut short = String::new();
    let mut previous: Option<&str> = None;
    for part in parts {
        if let Some(previous) = previous {
            short.push(if number(previous) && number(part) {
                '.'
            } else {
                ' '
            });
        }
        short.push_str(part);
        previous = Some(part);
    }
    if short.is_empty() {
        id.to_string()
    } else {
        short
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    const OPUS: ModelName = ModelName {
        id: "claude-opus-5-5",
        effort: Some("high"),
    };

    fn text(label: &ModelLabel, name: &ModelName, room: u16) -> Option<String> {
        label.line(name, room).map(|line| line.to_string())
    }

    #[test]
    fn short_names() {
        for (id, short) in [
            ("claude-opus-5-5", "opus 5.5"),
            ("claude-haiku-5-5", "haiku 5.5"),
            ("claude-sonnet-4-5-20250929", "sonnet 4.5"),
            ("deepseek-flash", "deepseek flash"),
            ("deepseek-v4-pro", "deepseek v4 pro"),
            ("gpt-5.1-codex", "gpt 5.1 codex"),
            ("team/model", "team/model"),
            ("claude-", "claude-"),
        ] {
            assert_eq!(short_name(id), short, "{id}");
        }
    }

    #[test]
    fn drops_the_effort_then_hides() {
        let label = ModelLabel::default();
        let full = " opus 5.5 high ";
        assert_eq!(text(&label, &OPUS, 80).as_deref(), Some(full));
        assert_eq!(
            text(&label, &OPUS, full.width() as u16).as_deref(),
            Some(full)
        );
        assert_eq!(
            text(&label, &OPUS, full.width() as u16 - 1).as_deref(),
            Some(" opus 5.5 ")
        );
        assert_eq!(text(&label, &OPUS, 10).as_deref(), Some(" opus 5.5 "));
        assert_eq!(text(&label, &OPUS, 9), None);
        assert_eq!(text(&label, &OPUS, 0), None);
        let name = ModelName {
            effort: None,
            ..OPUS
        };
        assert_eq!(text(&label, &name, 80).as_deref(), Some(" opus 5.5 "));
    }

    #[test]
    fn sits_in_the_right_corner() {
        let mut label = ModelLabel::default();
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
        assert_eq!(label.render(&OPUS, Rect::new(2, 0, 36, 1), &mut buf), 15);
        assert_eq!(label.area, Rect::new(23, 0, 15, 1));
        let row: String = (0..40).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row.trim_start(), "opus 5.5 high   ");
        // No room: nothing drawn, no mouse area
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
        assert_eq!(label.render(&OPUS, Rect::new(2, 0, 6, 1), &mut buf), 0);
        assert!(label.area.is_empty());
        assert!(buf.content.iter().all(|cell| cell.symbol() == " "));
    }

    #[test]
    fn click_is_press_and_release_on_it() {
        let mut label = ModelLabel::default();
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
        label.render(&OPUS, Rect::new(2, 9, 36, 1), &mut buf);
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 9,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30)));
        assert!(label.is_pressed());
        assert!(label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5)));
        label.hide();
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30)));
    }
}
