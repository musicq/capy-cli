//! A notification card in the top right corner, e.g. "Copied". Slides in from the right edge, stays a moment, slides out.
//!
//! Terminals have no animation API; animation means "compute where the card is for this frame, then redraw":
//! - render uses the current time to compute how much of the card shows (0 = fully off screen, 1 = fully in)
//! - during the animation the event loop wakes every 16ms (about 60 fps) to redraw; while it stays still it only
//!   needs to wake when sliding out starts; after that it stops waking on a timer

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::theme::ACCENT;

/// How long sliding in and sliding out take
const SLIDE: Duration = Duration::from_millis(180);
/// How long it stays once fully shown
const STAY: Duration = Duration::from_millis(1800);
/// Frame interval while animating
const FRAME: Duration = Duration::from_millis(16);
/// Distance of the card from the top and right of the screen
const MARGIN_TOP: u16 = 1;
const MARGIN_RIGHT: u16 = 2;

#[derive(Clone, Copy)]
pub enum ToastKind {
    Success,
    Error,
}

impl ToastKind {
    fn icon(self) -> &'static str {
        match self {
            ToastKind::Success => "✓",
            ToastKind::Error => "✗",
        }
    }

    fn color(self) -> Color {
        match self {
            ToastKind::Success => ACCENT,
            ToastKind::Error => Color::Red,
        }
    }
}

struct Notice {
    text: String,
    kind: ToastKind,
    shown_at: Instant,
}

/// Only one at a time: a new notification replaces the old one and restarts the animation
#[derive(Default)]
pub struct Toast {
    current: Option<Notice>,
}

impl Toast {
    pub fn show(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.current = Some(Notice {
            text: text.into(),
            kind,
            shown_at: Instant::now(),
        });
    }

    /// The text being shown, while it's shown. Tests use it: right after show the card is still off screen
    #[cfg(test)]
    pub fn text(&self) -> Option<&str> {
        self.visible()?;
        self.current.as_ref().map(|notice| notice.text.as_str())
    }

    /// How long until the next redraw is needed. None = no notification (or it's finished), no need to wake on a timer
    pub fn next_frame(&self) -> Option<Duration> {
        let elapsed = self.current.as_ref()?.shown_at.elapsed();
        if elapsed < SLIDE {
            // Sliding in
            Some(FRAME)
        } else if elapsed < SLIDE + STAY {
            // Staying still: wake when it's time to slide out
            Some(SLIDE + STAY - elapsed)
        } else if elapsed < SLIDE + STAY + SLIDE {
            // Sliding out
            Some(FRAME)
        } else {
            None
        }
    }

    /// How much of the card shows now, 0..=1. None when finished
    fn visible(&self) -> Option<f32> {
        let elapsed = self.current.as_ref()?.shown_at.elapsed();
        let t = |d: Duration| d.as_secs_f32() / SLIDE.as_secs_f32();
        if elapsed < SLIDE {
            Some(ease_out(t(elapsed)))
        } else if elapsed < SLIDE + STAY {
            Some(1.0)
        } else if elapsed < SLIDE + STAY + SLIDE {
            // Sliding out = sliding in played backwards
            Some(ease_out(1.0 - t(elapsed - SLIDE - STAY)))
        } else {
            None
        }
    }
}

/// Easing: fast at the start, slow at the end (cubic ease-out), more natural than constant speed
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// Draw in the top right corner of area (the whole screen)
impl Widget for &Toast {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let (Some(notice), Some(visible)) = (&self.current, self.visible()) else {
            return;
        };

        // Card content: icon + text, one space on each side, plus the left and right borders
        let line = Line::from(vec![
            Span::styled(notice.kind.icon(), Style::new().fg(notice.kind.color())),
            Span::raw(" "),
            Span::raw(notice.text.as_str()),
        ]);
        let width = (line.width() as u16 + 4).min(area.width);
        let height = 3;
        if area.height < MARGIN_TOP + height {
            return;
        }

        // First draw the whole card on a separate small canvas
        let card_area = Rect::new(0, 0, width, height);
        let mut card = Buffer::empty(card_area);
        Paragraph::new(line)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(notice.kind.color()))
                    .padding(Padding::horizontal(1)),
            )
            .render(card_area, &mut card);

        // Then the animation progress decides where its left edge is: fully in, it sits in the top right; the part not yet in is off the right edge.
        // Finally copy the cells that land on screen; anything past the right edge is clipped, so it looks like sliding in from the right
        let travel = f32::from(width + MARGIN_RIGHT);
        let final_x = area.right().saturating_sub(width + MARGIN_RIGHT);
        let x = final_x + ((1.0 - visible) * travel).round() as u16;
        let y = area.y + MARGIN_TOP;
        for pos in card_area.positions() {
            let target = Position::new(x + pos.x, y + pos.y);
            if !area.contains(target) {
                continue;
            }
            let mut cell = card[pos].clone();
            // Wide characters like Chinese take two cells. Halfway through the slide, a wide character may land on the last column
            // with its right half off screen. A terminal can't fit a two-cell character in the last column and wraps it to the start of the next line,
            // but our Buffer doesn't know that and never erases it later, leaving a ghost.
            // So wide characters that don't fit become spaces
            if target.x + cell.symbol().width() as u16 > area.right() {
                cell.set_symbol(" ");
            }
            buf[target] = cell;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        // The first half already covered most of the way; the second half slows down
        assert!(ease_out(0.5) > 0.8);
    }

    #[test]
    fn wide_char_never_on_last_column() {
        let mut toast = Toast::default();
        // Chinese on purpose: this test is about wide characters
        toast.show(ToastKind::Success, "已复制");
        let area = Rect::new(0, 0, 20, 5);
        // Move the animation to different points and check every frame: the last column must never hold a wide character
        for ms in 0..180 {
            toast.current.as_mut().unwrap().shown_at = Instant::now() - Duration::from_millis(ms);
            let mut buf = Buffer::empty(area);
            (&toast).render(area, &mut buf);
            for y in 0..area.height {
                let last = &buf[(area.right() - 1, y)];
                assert!(last.symbol().width() <= 1, "{ms}ms: {:?}", last.symbol());
            }
        }
    }

    #[test]
    fn lifecycle() {
        let mut toast = Toast::default();
        assert_eq!(toast.next_frame(), None);
        toast.show(ToastKind::Success, "Copied");
        // Just shown: sliding in, redraw at the frame rate
        assert_eq!(toast.next_frame(), Some(FRAME));
        // Pretend a long time has passed: finished, no more redraws
        toast.current.as_mut().unwrap().shown_at -= SLIDE + STAY + SLIDE;
        assert_eq!(toast.next_frame(), None);
        assert_eq!(toast.visible(), None);
    }
}
