//! The current model, shown as a quiet label on the left of the input box's bottom border.
//!
//! It has the whole border row to itself. Hover shows the hand pointer, press and release both on it is a click,
//! and clicking it opens the model picker like `/model` does.
//! It only gets plain strings, so it doesn't depend on the model table's types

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
    /// The vendor, e.g. "anthropic"; dropped first when there's no room
    pub provider: &'a str,
    /// The model name, e.g. "claude-opus-5-5"; the part that stays longest
    pub id: &'a str,
    /// Thinking effort, e.g. "high". None = not shown
    pub effort: Option<&'a str>,
}

/// Fewest characters of the id kept when cutting it (the "…" comes on top); with less room the label hides
const MIN_ID_CHARS: usize = 4;

/// The model label on the left of the input box's bottom border. It remembers where it was drawn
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

    /// Draw on the input box's bottom border row, left-aligned. border is the drawable range without the rounded corners
    pub fn render(&mut self, name: &ModelName, border: Rect, buf: &mut Buffer) {
        let Some(line) = self.line(name, border.width) else {
            self.area = Rect::default();
            return;
        };
        self.area = Rect::new(border.x, border.y, line.width() as u16, 1);
        line.render(self.area, buf);
    }

    /// The same, leaving `reserved` cells to its right free if the label still fits then: another label goes there.
    /// Returns the cells used; more than border.width - reserved means there is no room for the other one
    pub fn render_beside(
        &mut self,
        name: &ModelName,
        border: Rect,
        reserved: u16,
        buf: &mut Buffer,
    ) -> u16 {
        let mut room = border;
        room.width = border.width.saturating_sub(reserved);
        if self.line(name, room.width).is_none() {
            room = border;
        }
        self.render(name, room, buf);
        self.area.width
    }

    /// The longest form that fits in room cells, padded with one blank cell on each side.
    /// In order: provider/id · effort, id · effort, id, then the id cut with "…"; None if not even that fits
    fn line(&self, name: &ModelName, room: u16) -> Option<Line<'static>> {
        // The id carries the label; the provider and effort are quieter still
        let (main, quiet) = if self.hovered {
            let accent = Style::new().fg(ACCENT).bold();
            (accent, accent)
        } else {
            let main = Style::new().fg(MODEL_LABEL);
            (main, main.add_modifier(Modifier::DIM))
        };
        let provider = (!name.provider.is_empty()).then(|| format!("{}/", name.provider));
        let effort = name.effort.map(|effort| format!(" · {effort}"));
        let candidates = [
            (provider.as_deref(), effort.as_deref()),
            (None, effort.as_deref()),
            (None, None),
        ];
        let room = usize::from(room);
        for (provider, effort) in candidates {
            let parts = [provider, Some(name.id), effort];
            let width: usize = parts.iter().flatten().map(|p| p.width()).sum();
            if width + 2 <= room {
                let styles = [quiet, main, quiet];
                let mut spans = vec![Span::styled(" ", main)];
                for (part, style) in parts.into_iter().zip(styles) {
                    if let Some(part) = part {
                        spans.push(Span::styled(part.to_string(), style));
                    }
                }
                spans.push(Span::styled(" ", main));
                return Some(Line::from(spans));
            }
        }
        // Cut the id: blank, as many characters as fit, "…", blank
        let mut cut = String::new();
        let mut chars = 0;
        for ch in name.id.chars() {
            // 3 = the two blanks and the "…"
            if cut.width() + ch.to_string().width() + 3 > room {
                break;
            }
            cut.push(ch);
            chars += 1;
        }
        if chars < MIN_ID_CHARS {
            return None;
        }
        Some(Line::from(vec![
            Span::styled(" ", main),
            Span::styled(format!("{cut}…"), main),
            Span::styled(" ", main),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    const OPUS: ModelName = ModelName {
        provider: "anthropic",
        id: "claude-opus-5-5",
        effort: Some("high"),
    };

    fn text(label: &ModelLabel, name: &ModelName, room: u16) -> Option<String> {
        label.line(name, room).map(|line| line.to_string())
    }

    #[test]
    fn shortens_provider_then_effort_then_cuts_then_hides() {
        let label = ModelLabel::default();
        let full = " anthropic/claude-opus-5-5 · high ";
        assert_eq!(text(&label, &OPUS, 80).as_deref(), Some(full));
        assert_eq!(
            text(&label, &OPUS, full.width() as u16).as_deref(),
            Some(full)
        );
        let short = " claude-opus-5-5 · high ";
        assert_eq!(
            text(&label, &OPUS, full.width() as u16 - 1).as_deref(),
            Some(short)
        );
        assert_eq!(
            text(&label, &OPUS, short.width() as u16 - 1).as_deref(),
            Some(" claude-opus-5-5 ")
        );
        assert_eq!(text(&label, &OPUS, 16).as_deref(), Some(" claude-opus-5… "));
        // 4 characters of the id and the "…" are the least it shows
        assert_eq!(text(&label, &OPUS, 7).as_deref(), Some(" clau… "));
        assert_eq!(text(&label, &OPUS, 6), None);
        assert_eq!(text(&label, &OPUS, 0), None);
    }

    #[test]
    fn no_effort_no_dot() {
        let name = ModelName {
            effort: None,
            ..OPUS
        };
        assert_eq!(
            text(&ModelLabel::default(), &name, 80).as_deref(),
            Some(" anthropic/claude-opus-5-5 ")
        );
    }

    #[test]
    fn fits_the_border() {
        let mut label = ModelLabel::default();
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
        // 21 cells: provider and effort don't fit, the id does
        label.render(&OPUS, Rect::new(2, 9, 21, 1), &mut buf);
        assert_eq!(label.area, Rect::new(2, 9, 17, 1));
        let row: String = (0..40).map(|x| buf[(x, 9)].symbol()).collect();
        assert_eq!(row.trim_end(), "   claude-opus-5-5");
        // No room: nothing drawn, no mouse area
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
        label.render(&OPUS, Rect::new(2, 9, 6, 1), &mut buf);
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
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5)));
        assert!(label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 39)));
        label.hide();
        assert!(!label.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5)));
        assert!(!label.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5)));
    }
}
