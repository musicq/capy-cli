//! 权限模式：agent 要改文件、跑命令时，问不问用户。
//!
//! agent 那边不知道有模式这回事，它每次都照样发 Approve 来问；
//! full access 时 UI 收到就直接替用户回答“允许”。这样模式只是 UI 的事，agent 不用改

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use super::theme::{MUTED, TOOL};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PermissionMode {
    /// 每次改文件、跑命令前都问（默认）
    #[default]
    AlwaysAsk,
    /// 什么都不问，直接执行
    FullAccess,
}

impl PermissionMode {
    pub fn toggle(self) -> Self {
        match self {
            PermissionMode::AlwaysAsk => PermissionMode::FullAccess,
            PermissionMode::FullAccess => PermissionMode::AlwaysAsk,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PermissionMode::AlwaysAsk => "always ask",
            PermissionMode::FullAccess => "full access",
        }
    }
}

/// 画成一行靠右的小标签：“full access · shift+tab 切换”。
/// PermissionMode 是 Copy 的，按值实现 Widget 就行
impl Widget for PermissionMode {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // full access 用醒目的颜色，提醒用户现在什么都不会问
        let style = match self {
            PermissionMode::AlwaysAsk => Style::new().fg(MUTED),
            PermissionMode::FullAccess => Style::new().fg(TOOL).bold(),
        };
        Line::from(vec![
            Span::raw(" "),
            Span::styled(self.name(), style),
            Span::styled(" · shift+tab 切换 ", Style::new().fg(MUTED)),
        ])
        .right_aligned()
        .render(area, buf);
    }
}
