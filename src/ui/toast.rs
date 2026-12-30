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
/// How long it stays once fully shown: at least this, longer for a text that takes longer to read
const STAY: Duration = Duration::from_millis(1800);
const STAY_PER_CHAR: Duration = Duration::from_millis(50);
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

impl Notice {
    fn stay(&self) -> Duration {
        STAY.max(STAY_PER_CHAR * self.text.chars().count() as u32)
    }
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

    /// How long until the next redraw is needed. None = no notification, no need to wake on a timer
    pub fn next_frame(&self) -> Option<Duration> {
        let notice = self.current.as_ref()?;
        let (elapsed, stay) = (notice.shown_at.elapsed(), notice.stay());
        if elapsed < SLIDE {
            // Sliding in
            Some(FRAME)
        } else if elapsed < SLIDE + stay {
            // Staying still: wake when it's time to slide out
            Some(SLIDE + stay - elapsed)
        } else if elapsed < SLIDE + stay + SLIDE {
            // Sliding out
            Some(FRAME)
        } else {
            // Finished, but the last frame may still have a piece of it: one more, without it
            Some(Duration::ZERO)
        }
    }

    /// How much of the card shows now, 0..=1. None when finished
    fn visible(&self) -> Option<f32> {
        let notice = self.current.as_ref()?;
        let (elapsed, stay) = (notice.shown_at.elapsed(), notice.stay());
        let t = |d: Duration| d.as_secs_f32() / SLIDE.as_secs_f32();
        if elapsed < SLIDE {
            Some(ease_out(t(elapsed)))
        } else if elapsed < SLIDE + stay {
            Some(1.0)
        } else if elapsed < SLIDE + stay + SLIDE {
            // Sliding out = sliding in played backwards
            Some(ease_out(1.0 - t(elapsed - SLIDE - stay)))
        } else {
            None
        }
    }
}

/// Break a text between words so that each line fits in `room` cells. A word longer than that is left whole (and cut
/// when drawn); a text that fits is left exactly as it is
fn wrap(text: &str, room: usize) -> Vec<String> {
    if text.width() <= room {
        return vec![text.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.width() + 1 + word.width() <= room => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

/// Easing: fast at the start, slow at the end (cubic ease-out), more natural than constant speed
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// Draw in the top right corner of area (the whole screen). A frame without it is the end of it
impl Widget for &mut Toast {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let visible = self.visible();
        let (Some(notice), Some(visible)) = (&self.current, visible) else {
            self.current = None;
            return;
        };

        // Card content: icon + text, one space on each side, plus the left and right borders
        // A text too long for the screen continues on more lines, under the first one's text
        let room = usize::from(area.width.saturating_sub(MARGIN_RIGHT + 4 + 2)).max(1);
        let lines: Vec<Line> = wrap(&notice.text, room)
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let icon = if i == 0 { notice.kind.icon() } else { " " };
                Line::from(vec![
                    Span::styled(icon, Style::new().fg(notice.kind.color())),
                    Span::raw(" "),
                    Span::raw(text),
                ])
            })
            .collect();
        let content = lines.iter().map(Line::width).max().unwrap_or(0);
        let width = (content as u16 + 4).min(area.width);
        let height = lines.len() as u16 + 2;
        if area.height < MARGIN_TOP + height {
            return;
        }

        // First draw the whole card on a separate small canvas
        let card_area = Rect::new(0, 0, width, height);
        let mut card = Buffer::empty(card_area);
        Paragraph::new(lines)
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
            (&mut toast).render(area, &mut buf);
            for y in 0..area.height {
                let last = &buf[(area.right() - 1, y)];
                assert!(last.symbol().width() <= 1, "{ms}ms: {:?}", last.symbol());
            }
        }
    }

    #[test]
    fn long_texts_wrap_and_stay_longer() {
        assert_eq!(wrap("a  b", 10), ["a  b"]);
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(
            wrap("https://example.com x", 8),
            ["https://example.com", "x"]
        );
        let mut toast = Toast::default();
        toast.show(ToastKind::Error, "word ".repeat(20).trim());
        toast.current.as_mut().unwrap().shown_at -= SLIDE + STAY + Duration::from_millis(100);
        assert_eq!(toast.visible(), Some(1.0));
        let area = Rect::new(0, 0, 40, 8);
        let mut buf = Buffer::empty(area);
        (&mut toast).render(area, &mut buf);
        let screen: String = (0..8)
            .flat_map(|y| (0..40).map(move |x| (x, y)))
            .map(|pos| buf[pos].symbol())
            .collect();
        assert_eq!(screen.matches("word").count(), 20, "{screen}");
    }

    #[test]
    fn lifecycle() {
        let mut toast = Toast::default();
        assert_eq!(toast.next_frame(), None);
        toast.show(ToastKind::Success, "Copied");
        // Just shown: sliding in, redraw at the frame rate
        assert_eq!(toast.next_frame(), Some(FRAME));
        // Pretend a long time has passed: finished, and one more redraw takes the rest of it off the screen
        toast.current.as_mut().unwrap().shown_at -= SLIDE + STAY + SLIDE;
        assert_eq!(toast.visible(), None);
        assert_eq!(toast.next_frame(), Some(Duration::ZERO));
        let area = Rect::new(0, 0, 40, 8);
        let mut buf = Buffer::empty(area);
        (&mut toast).render(area, &mut buf);
        assert_eq!(buf, Buffer::empty(area));
        assert_eq!(toast.next_frame(), None);
    }
}
