//! The scrollbar on the right of the message area: draws itself and handles hover, click and drag.
//! It doesn't keep the scroll position; it only tells MessageList "the user wants to jump to this line"

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::ui::theme::ACCENT;

/// Result of the scrollbar handling a mouse event
pub enum ScrollbarAction {
    /// Not about the scrollbar, let someone else handle it
    Ignored,
    /// Used by the scrollbar, but no scrolling needed (e.g. mouse released)
    Consumed,
    /// Make this line the first visible line
    JumpTo(u16),
}

#[derive(Default)]
pub struct MessageScrollbar {
    /// Where it was drawn last time. An empty Rect when there's no scrollbar, so it can't be hit
    area: Rect,
    /// Whether the mouse is held down dragging
    dragging: bool,
    /// The mouse is hovering over the scrollbar
    hover: bool,
}

impl MessageScrollbar {
    /// total = lines of content, page = lines per screen; used to turn the mouse position into a line number
    pub fn handle_mouse(&mut self, mouse: MouseEvent, total: u16, page: u16) -> ScrollbarAction {
        let pos = Position::new(mouse.column, mouse.row);
        // Whatever the event, update the hover state first
        self.hover = self.contains(pos);
        match mouse.kind {
            // Left button pressed on the scrollbar: start dragging and jump to this position right away
            MouseEventKind::Down(MouseButton::Left) if self.area.contains(pos) => {
                self.dragging = true;
                ScrollbarAction::JumpTo(self.top_for_row(mouse.row, total, page))
            }
            // While dragging, keep following the mouse even outside the scrollbar column, like a normal scrollbar
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                ScrollbarAction::JumpTo(self.top_for_row(mouse.row, total, page))
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                self.dragging = false;
                ScrollbarAction::Consumed
            }
            _ => ScrollbarAction::Ignored,
        }
    }

    /// Whether the mouse is over the scrollbar
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Centre the thumb on screen row `row`, and return the first visible line that gives
    fn top_for_row(&self, row: u16, total: u16, page: u16) -> u16 {
        let track = self.area;
        let max_top = total.saturating_sub(page);
        // The content shrank mid-drag and the scrollbar went away: no track to map onto
        if track.height == 0 {
            return max_top;
        }

        // Which cell of the track the mouse is in, clamped into range when dragged outside
        let y = row.saturating_sub(track.y).min(track.height - 1);
        // One cell of the track stands for total / track.height lines of content.
        // Use the cell's middle (y + 0.5); convert to u32 before multiplying so u16 doesn't overflow
        let center = (2 * u32::from(y) + 1) * u32::from(total) / (2 * u32::from(track.height));
        // Half a screen above the centre is the first visible line
        (center as u16).saturating_sub(page / 2).min(max_top)
    }

    /// Draw in the column `area`. top = first visible line; when the content fits on one screen, nothing is drawn and clicks are ignored
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, total: u16, top: u16, page: u16) {
        let max_top = total.saturating_sub(page);
        if max_top == 0 {
            self.area = Rect::default();
            return;
        }
        self.area = area;

        // The three numbers of ScrollbarState:
        // content_length = how many positions can be scrolled to (0..=max_top, hence +1)
        // position = the current position (lines skipped at the top)
        // viewport_content_length = lines visible on one screen, decides the thumb length
        let mut state = ScrollbarState::new(usize::from(max_top) + 1)
            .position(usize::from(top))
            .viewport_content_length(usize::from(page));
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            // No arrows at either end, the whole column is track
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::new().dark_gray())
            // A full-cell block for the thumb: thicker than a thin line and easier to hit
            .thumb_symbol("█")
            // Thumb in the accent colour while hovered or dragged
            .thumb_style(if self.hover || self.dragging {
                Style::new().fg(ACCENT)
            } else {
                Style::new().gray()
            })
            // Scrollbar is a StatefulWidget: drawing needs the state
            .render(area, buf, &mut state);
    }
}
