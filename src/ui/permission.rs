//! Permission mode: whether to ask the user when the agent wants to change files or run commands.
//!
//! The agent doesn't know about modes; it always sends Approve to ask.
//! In full access the UI answers "allow" for the user as soon as it arrives. So the mode is purely a UI concern and the agent stays unchanged
//!
//! The mode shows as a small badge on the right of the input box's bottom border: click it to switch,
//! hover it to get a tooltip above it showing the shortcut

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
    /// Ask before every file change or command (default)
    #[default]
    AlwaysAsk,
    /// Never ask, just run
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

/// The shortcut highlighted in the tooltip when hovering the badge
const SHORTCUT: &str = "shift+tab";

/// The permission badge on the right of the input box's bottom border. Click to switch modes, hover for a tooltip above it.
/// Its position and hover state are updated while drawing and on mouse events, so App keeps one around
#[derive(Default)]
pub struct PermissionBadge {
    /// The area the badge took when last drawn; the mouse uses it for hover and clicks. Empty = not shown now
    area: Rect,
    /// The mouse is over the badge
    hovered: bool,
    /// The left button was pressed on the badge. Only counts as a click if it's still on the badge when released
    pressed: bool,
}

impl PermissionBadge {
    /// Whether the mouse is over the badge. Used to switch to the hand pointer
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Where the badge was last drawn (empty = not shown). The model label keeps clear of it
    pub fn area(&self) -> Rect {
        self.area
    }

    /// Handle a mouse event. Returns true when the user clicked, meaning the mode should switch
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
            // A click is press and release both on the badge; pressing, dragging away and releasing means the user changed their mind
            MouseEventKind::Up(MouseButton::Left) => {
                std::mem::take(&mut self.pressed) && self.contains(pos)
            }
            _ => false,
        }
    }

    /// The badge is no longer shown (the approval panel popped up). Clear the area and state so an invisible badge can't be hovered or clicked
    pub fn hide(&mut self) {
        *self = Self::default();
    }

    /// Draw on the input box's bottom border row, right-aligned. area is the drawable range, already without the rounded corners
    pub fn render(
        &mut self,
        mode: PermissionMode,
        allow_file_changes: bool,
        area: Rect,
        buf: &mut Buffer,
    ) {
        // Full access takes precedence because it covers commands too.
        let label = match mode {
            PermissionMode::AlwaysAsk if allow_file_changes => "file changes allowed this turn",
            _ => mode.name(),
        };
        // One blank cell on each side, so it's easier to hit
        let text = format!(" {label} ");
        let width = text.width() as u16;
        // If it doesn't fit on the line, don't draw it and don't react to the mouse
        if width > area.width {
            self.area = Rect::default();
            return;
        }
        let style = if self.hovered {
            // Hover highlight always uses the accent colour, telling the user it's clickable
            Style::new().fg(ACCENT).bold()
        } else if mode == PermissionMode::FullAccess || allow_file_changes {
            // Make it visible when tools can run without asking.
            Style::new().fg(TOOL).bold()
        } else {
            Style::new().fg(MUTED)
        };
        self.area = Rect::new(area.right() - width, area.y, width, 1);
        Line::from(Span::styled(text, style))
            .right_aligned()
            .render(area, buf);
    }

    /// While hovered, show a tooltip above the badge with the shortcut.
    /// above is the top row of the area the badge is in (the input box); the tooltip is drawn right above it
    pub fn render_tooltip(&self, screen: Rect, above: u16, buf: &mut Buffer) {
        if !self.hovered || self.area.is_empty() {
            return;
        }
        let line = Line::from(vec![
            Span::styled("Click or ", Style::new().fg(MUTED)),
            Span::styled(SHORTCUT, Style::new().fg(ACCENT).bold()),
            Span::styled(" to switch", Style::new().fg(MUTED)),
        ]);
        // Card content: 1 cell of border on each side + 1 cell of padding on each side
        let width = (line.width() as u16 + 4).min(screen.width);
        let height = 3;
        // How many rows are left above the input box. If it doesn't fit, don't draw it at all rather than off screen
        let room = above.saturating_sub(screen.y);
        if room < height || width == 0 {
            return;
        }
        // Prefer one row of gap above the input box; if there's no room, sit right on its top border
        let y = if room > height {
            above - height - 1
        } else {
            above - height
        };
        // Right edge aligned with the badge, but not off screen
        let x = self
            .area
            .right()
            .saturating_sub(width)
            .max(screen.x)
            .min(screen.right() - width);

        // Like the toast: draw on a separate small canvas first, then copy the cells that land on screen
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
            // A two-cell wide character can't fit in the last column and the terminal would wrap it to the next line; replace it with a space here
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

    /// A 40 x 24 screen, the input box takes the last 3 rows (21..24), the badge is on its bottom border
    const SCREEN: Rect = Rect::new(0, 0, 40, 24);
    const BORDER: Rect = Rect::new(2, 23, 36, 1);

    fn draw() -> PermissionBadge {
        let mut badge = PermissionBadge::default();
        let mut buf = Buffer::empty(SCREEN);
        badge.render(PermissionMode::FullAccess, false, BORDER, &mut buf);
        badge
    }

    /// The content of one row (the cell after a wide character is empty, so joining gives the visible text)
    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..SCREEN.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn click_toggles_once() {
        let mut badge = draw();
        // " full access " is 13 cells, right-aligned with the input box, at columns 25..38
        assert!(badge.contains(Position::new(30, 23)));
        assert!(!badge.contains(Position::new(5, 23)));
        // Press on the badge and release on the badge = one click
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 23)));
        assert!(badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 23)));
        // Press, drag outside the badge, release: not a click
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 23)));
        // Releasing without a press doesn't count either
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 23)));
        // Pressing and releasing elsewhere doesn't count
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 23)));
        assert!(!badge.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 23)));
    }

    #[test]
    fn tooltip_only_on_hover() {
        // The tooltip is a 3-row card above the input box: 21 - 3 - 1 = rows 17 to 19, text in the middle row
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

        // Mouse moves onto the badge: the tooltip pops up, showing the shortcut
        badge.handle_mouse(mouse(MouseEventKind::Moved, 30, 23));
        let mut buf = Buffer::empty(SCREEN);
        badge.render_tooltip(SCREEN, 21, &mut buf);
        let text = row_text(&buf, tip_row);
        assert!(text.contains("shift+tab"), "{text}");

        // Moving away hides it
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
        // Input box right at the top of the screen, no row above: no room, so nothing is drawn
        badge.render_tooltip(SCREEN, 0, &mut buf);
        assert!(buf.content.iter().all(|cell| cell.symbol() == " "));
    }
}
