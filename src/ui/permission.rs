//! 权限模式：agent 要改文件、跑命令时，问不问用户。
//!
//! agent 那边不知道有模式这回事，它每次都照样发 Approve 来问；
//! full access 时 UI 收到就直接替用户回答“允许”。这样模式只是 UI 的事，agent 不用改
//!
//! 模式显示成输入框下边框右边的一个小标签：点一下就切换，
//! 鼠标停上去会在标签上面弹一个提示，写着快捷键

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, MUTED, TOOL};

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

/// 鼠标停在标签上时，提示里强调显示的快捷键
const SHORTCUT: &str = "shift+tab";

/// 输入框下边框右边的权限标签。点一下切换模式，鼠标停上去在它上面弹一个提示。
/// 位置和悬停状态都是画的时候、收到鼠标事件时更新的，所以 App 里要存一份
#[derive(Default)]
pub struct PermissionBadge {
    /// 上一次画的时候标签占的区域，鼠标要靠它判断悬停和点击。空 = 现在没显示
    area: Rect,
    /// 鼠标正停在标签上
    hovered: bool,
    /// 在标签上按下了左键。松开时还停在标签上才算一次点击
    pressed: bool,
}

impl PermissionBadge {
    /// 鼠标在不在标签上。换成手形指针靠它
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// 处理鼠标事件。返回 true 表示用户点了一下，该切换模式了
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
            // 在标签上按下、也在标签上松开才算点击；按下后拖出去再松开当作用户反悔了
            MouseEventKind::Up(MouseButton::Left) => {
                std::mem::take(&mut self.pressed) && self.contains(pos)
            }
            _ => false,
        }
    }

    /// 标签不显示了（弹出了确认面板）。清掉区域和状态，免得看不见的标签还能悬停和点击
    pub fn hide(&mut self) {
        *self = Self::default();
    }

    /// 画在输入框下边框那一行上，靠右。area 是能画的范围，已经去掉了两头的圆角
    pub fn render(&mut self, mode: PermissionMode, area: Rect, buf: &mut Buffer) {
        // 两边各留一格空白，鼠标好点一些
        let text = format!(" {} ", mode.name());
        let width = text.width() as u16;
        // 一行放不下就不画，也不响应鼠标
        if width > area.width {
            self.area = Rect::default();
            return;
        }
        let style = if self.hovered {
            // 悬停高亮统一用强调色，告诉用户这里能点
            Style::new().fg(ACCENT).bold()
        } else {
            // full access 用醒目的颜色，提醒用户现在什么都不会问
            match mode {
                PermissionMode::AlwaysAsk => Style::new().fg(MUTED),
                PermissionMode::FullAccess => Style::new().fg(TOOL).bold(),
            }
        };
        self.area = Rect::new(area.right() - width, area.y, width, 1);
        Line::from(Span::styled(text, style))
            .right_aligned()
            .render(area, buf);
    }

    /// 悬停时在标签上面弹一个提示，写着快捷键。
    /// above 是标签所在区域（输入框）最上面一行，提示就贴着它往上画
    pub fn render_tooltip(&self, screen: Rect, above: u16, buf: &mut Buffer) {
        if !self.hovered || self.area.is_empty() {
            return;
        }
        let line = Line::from(vec![
            Span::styled("点击或 ", Style::new().fg(MUTED)),
            Span::styled(SHORTCUT, Style::new().fg(ACCENT).bold()),
            Span::styled(" 切换", Style::new().fg(MUTED)),
        ]);
        // 卡片内容：边框左右各 1 格 + 内边距左右各 1 格
        let width = (line.width() as u16 + 4).min(screen.width);
        let height = 3;
        // 输入框上面还剩几行能画。屏幕上方放不下就干脆不画，不画到屏幕外面去
        let room = above.saturating_sub(screen.y);
        if room < height || width == 0 {
            return;
        }
        // 优先和输入框隔开一行；实在没地方就贴着输入框的上边框
        let y = if room > height {
            above - height - 1
        } else {
            above - height
        };
        // 右边和标签对齐，但别超出屏幕
        let x = self
            .area
            .right()
            .saturating_sub(width)
            .max(screen.x)
            .min(screen.right() - width);

        // 和 toast 一样：先画在一块单独的小画布上，再把落在屏幕里的格子拷过去
        let card_area = Rect::new(0, 0, width, height);
        let mut card = Buffer::empty(card_area);
        Paragraph::new(line)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(MUTED))
                    .padding(Padding::horizontal(1)),
            )
            .render(card_area, &mut card);
        for pos in card_area.positions() {
            let target = Position::new(x + pos.x, y + pos.y);
            if !screen.contains(target) {
                continue;
            }
            let mut cell = card[pos].clone();
            // 最后一列放不下两格宽的汉字，终端会把它折到下一行画出来，在这里换成空格
            if target.x + cell.symbol().width() as u16 > screen.right() {
                cell.set_symbol(" ");
            }
            buf[target] = cell;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// 40 x 24 的屏幕，输入框占最后 3 行（21..24），标签画在下边框上
    const SCREEN: Rect = Rect::new(0, 0, 40, 24);
    const BORDER: Rect = Rect::new(2, 23, 36, 1);

    fn draw() -> PermissionBadge {
        let mut badge = PermissionBadge::default();
        let mut buf = Buffer::empty(SCREEN);
        badge.render(PermissionMode::FullAccess, BORDER, &mut buf);
        badge
    }

    /// 某一行的内容（宽字符的后一格是空的，拼起来就是看到的文字）
    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..SCREEN.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn click_toggles_once() {
        let mut badge = draw();
        // “ full access ” 13 格，右边和输入框对齐，落在 25..38 列
        assert!(badge.contains(Position::new(30, 23)));
        assert!(!badge.contains(Position::new(5, 23)));
        // 在标签上按下、在标签上松开 = 一次点击
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 23)));
        assert!(badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 23)));
        // 按下后拖到标签外面松开：不算点击
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 23)));
        // 没按就松开也不算
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 23)));
        // 在别的地方按和松都不算
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 23)));
    }

    #[test]
    fn tooltip_only_on_hover() {
        // 提示是个 3 行的卡片，画在输入框上面：21 - 3 - 1 = 第 17 行到 19 行，文字在中间那行
        let tip_row = 18;
        fn blank(badge: &PermissionBadge, y: u16) -> bool {
            let mut buf = Buffer::empty(SCREEN);
            badge.render_tooltip(SCREEN, 21, &mut buf);
            row_text(&buf, y).trim().is_empty()
        }
        let hidden =
            |badge: &PermissionBadge| blank(badge, 17) && blank(badge, tip_row) && blank(badge, 19);

        let mut badge = draw();
        assert!(hidden(&badge));

        // 鼠标移到标签上：弹出提示，写着快捷键
        badge.handle_mouse(mouse(MouseEventKind::Moved, 30, 23));
        let mut buf = Buffer::empty(SCREEN);
        badge.render_tooltip(SCREEN, 21, &mut buf);
        let text = row_text(&buf, tip_row);
        assert!(text.contains("shift+tab"), "{text}");

        // 移开就收起来
        badge.handle_mouse(mouse(MouseEventKind::Moved, 5, 23));
        assert!(hidden(&badge));
    }

    #[test]
    fn hidden_badge_ignores_mouse() {
        let mut badge = draw();
        badge.hide();
        assert!(!badge.contains(Position::new(30, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 23)));
    }

    #[test]
    fn no_tooltip_when_screen_too_short() {
        let mut badge = draw();
        badge.handle_mouse(mouse(MouseEventKind::Moved, 30, 23));
        let mut buf = Buffer::empty(SCREEN);
        // 输入框贴着屏幕顶，上面一行都没有：画不下就不画
        badge.render_tooltip(SCREEN, 0, &mut buf);
        assert!(buf.content.iter().all(|cell| cell.symbol() == " "));
    }
}
