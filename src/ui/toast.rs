//! 右下角一闪而过的小提示，比如“已复制”。
//! 立即模式：每次 render 时看有没有过期，过期了就不画。
//! 事件循环用 remaining() 知道什么时候要醒来重画一次，把它擦掉

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::theme::ACCENT;

const DURATION: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub struct Toast {
    /// 提示文字和消失的时间
    current: Option<(String, Instant)>,
}

impl Toast {
    pub fn show(&mut self, text: impl Into<String>) {
        self.current = Some((text.into(), Instant::now() + DURATION));
    }

    /// 还要显示多久。没有提示或已经过期时是 None
    pub fn remaining(&self) -> Option<Duration> {
        let (_, until) = self.current.as_ref()?;
        until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    }
}

/// 画在 area 的右下角，留出右边滚动条那一列
impl Widget for &Toast {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let Some((text, _)) = &self.current else {
            return;
        };
        if self.remaining().is_none() || area.is_empty() {
            return;
        }
        let label = format!(" {text} ");
        let width = (label.width() as u16).min(area.width);
        let x = area.right().saturating_sub(width + 2).max(area.x);
        let y = area.bottom() - 1;
        buf.set_stringn(
            x,
            y,
            &label,
            usize::from(width),
            Style::new().black().bg(ACCENT),
        );
    }
}
