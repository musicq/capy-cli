//! 右上角弹出的通知卡片，比如“已复制”。从屏幕右边滑进来，停一会儿，再滑出去。
//!
//! 终端没有动画 API，动画就是“按时间算出这一帧卡片在哪，然后重画”：
//! - render 时用当前时间算出卡片露出来多少（0 = 完全在屏幕外，1 = 完全滑进来）
//! - 动画期间事件循环每 16ms（约 60 帧/秒）醒来重画一次；静止停留时只需要在
//!   开始滑出的那一刻醒来；结束后就不再定时醒来

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::theme::ACCENT;

/// 滑进来、滑出去各用多久
const SLIDE: Duration = Duration::from_millis(180);
/// 完全显示后停留多久
const STAY: Duration = Duration::from_millis(1800);
/// 动画时的帧间隔
const FRAME: Duration = Duration::from_millis(16);
/// 卡片离屏幕顶部、右边的距离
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

/// 同一时间只显示一条：新通知直接替换旧的，重新播放动画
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

    /// 下一次需要重画是多久以后。None = 没有通知（或已经播完），不用定时醒来
    pub fn next_frame(&self) -> Option<Duration> {
        let elapsed = self.current.as_ref()?.shown_at.elapsed();
        if elapsed < SLIDE {
            // 正在滑进来
            Some(FRAME)
        } else if elapsed < SLIDE + STAY {
            // 静止停留：等到该滑出去的时候再醒
            Some(SLIDE + STAY - elapsed)
        } else if elapsed < SLIDE + STAY + SLIDE {
            // 正在滑出去
            Some(FRAME)
        } else {
            None
        }
    }

    /// 卡片现在露出来的比例，0..=1。播完了是 None
    fn visible(&self) -> Option<f32> {
        let elapsed = self.current.as_ref()?.shown_at.elapsed();
        let t = |d: Duration| d.as_secs_f32() / SLIDE.as_secs_f32();
        if elapsed < SLIDE {
            Some(ease_out(t(elapsed)))
        } else if elapsed < SLIDE + STAY {
            Some(1.0)
        } else if elapsed < SLIDE + STAY + SLIDE {
            // 滑出 = 把滑进倒过来播
            Some(ease_out(1.0 - t(elapsed - SLIDE - STAY)))
        } else {
            None
        }
    }
}

/// 缓动：开始快、结束慢（cubic ease-out），比匀速移动自然
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// 画在 area（整个屏幕）的右上角
impl Widget for &Toast {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let (Some(notice), Some(visible)) = (&self.current, self.visible()) else {
            return;
        };

        // 卡片内容：图标 + 文字，左右各空一格，再加上左右边框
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

        // 先把完整的卡片画在一块单独的小画布上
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

        // 再按动画进度决定它的左边在哪：完全滑进来时停在右上角，没滑进来的部分在屏幕右边外面。
        // 最后把落在屏幕里的那些格子拷过去，超出右边的自然就被裁掉了，看起来就是从右边滑进来的
        let travel = f32::from(width + MARGIN_RIGHT);
        let final_x = area.right().saturating_sub(width + MARGIN_RIGHT);
        let x = final_x + ((1.0 - visible) * travel).round() as u16;
        let y = area.y + MARGIN_TOP;
        for pos in card_area.positions() {
            let target = Position::new(x + pos.x, y + pos.y);
            if area.contains(target) {
                buf[target] = card[pos].clone();
            }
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
        // 前半段已经走了大半，后半段慢下来
        assert!(ease_out(0.5) > 0.8);
    }

    #[test]
    fn lifecycle() {
        let mut toast = Toast::default();
        assert_eq!(toast.next_frame(), None);
        toast.show(ToastKind::Success, "已复制");
        // 刚弹出：正在滑进来，按帧率重画
        assert_eq!(toast.next_frame(), Some(FRAME));
        // 假装已经过了很久：播完了，不再重画
        toast.current.as_mut().unwrap().shown_at -= SLIDE + STAY + SLIDE;
        assert_eq!(toast.next_frame(), None);
        assert_eq!(toast.visible(), None);
    }
}
