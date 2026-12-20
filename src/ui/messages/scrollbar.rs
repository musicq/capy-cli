//! 消息区右边的滚动条：负责画出来，以及鼠标悬停、点击、拖动。
//! 它不保存滚动位置，只把“用户想跳到哪一行”告诉 MessageList

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::ui::theme::ACCENT;

/// 滚动条处理鼠标事件的结果
pub enum ScrollbarAction {
    /// 和滚动条无关，交给别人处理
    Ignored,
    /// 被滚动条用掉了，但不用滚动（比如松开鼠标）
    Consumed,
    /// 让可见区域的第一行变成这一行
    JumpTo(u16),
}

#[derive(Default)]
pub struct MessageScrollbar {
    /// 上一次画在屏幕上的位置。没有滚动条时是空的 Rect，点不中
    area: Rect,
    /// 是否正按着鼠标在拖
    dragging: bool,
    /// 鼠标正悬停在滚动条上
    hover: bool,
}

impl MessageScrollbar {
    /// total = 内容一共几行，page = 一屏几行，用来把鼠标位置换算成行号
    pub fn handle_mouse(&mut self, mouse: MouseEvent, total: u16, page: u16) -> ScrollbarAction {
        let pos = Position::new(mouse.column, mouse.row);
        // 不管什么事件，先更新悬停状态
        self.hover = self.contains(pos);
        match mouse.kind {
            // 在滚动条上按下左键：开始拖动，并立刻跳到这个位置
            MouseEventKind::Down(MouseButton::Left) if self.area.contains(pos) => {
                self.dragging = true;
                ScrollbarAction::JumpTo(self.top_for_row(mouse.row, total, page))
            }
            // 拖动中：鼠标移出滚动条那一列也继续跟着走，体验和普通滚动条一样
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

    /// 鼠标在不在滚动条上
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// 让滑块的中心对准屏幕上第 row 行，返回这时可见区域的第一行
    fn top_for_row(&self, row: u16, total: u16, page: u16) -> u16 {
        let track = self.area;
        let max_top = total.saturating_sub(page);
        // 拖动途中内容变少、滚动条消失了：没有轨道可换算
        if track.height == 0 {
            return max_top;
        }

        // 鼠标在轨道里的第几格，拖到轨道外面也夹回范围内
        let y = row.saturating_sub(track.y).min(track.height - 1);
        // 轨道上的一格代表 total / track.height 行内容。
        // 用这一格的中点（y + 0.5）换算，乘法先转成 u32，免得 u16 溢出
        let center = (2 * u32::from(y) + 1) * u32::from(total) / (2 * u32::from(track.height));
        // 中心往上半屏就是可见区域的第一行
        (center as u16).saturating_sub(page / 2).min(max_top)
    }

    /// 画在 area 这一列。top = 可见区域第一行，内容没超出一屏时不画，也不接收点击
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, total: u16, top: u16, page: u16) {
        let max_top = total.saturating_sub(page);
        if max_top == 0 {
            self.area = Rect::default();
            return;
        }
        self.area = area;

        // ScrollbarState 的三个数：
        // content_length = 一共有几个可滚到的位置（0..=max_top，所以 +1）
        // position = 现在在哪个位置（顶部跳过的行数）
        // viewport_content_length = 一屏能看到几行，决定滑块有多长
        let mut state = ScrollbarState::new(usize::from(max_top) + 1)
            .position(usize::from(top))
            .viewport_content_length(usize::from(page));
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            // 不要上下两端的箭头，整列都是轨道
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::new().dark_gray())
            // 滑块用整格的方块，比细线粗，也更好点中
            .thumb_symbol("█")
            // 悬停或拖动时滑块用强调色
            .thumb_style(if self.hover || self.dragging {
                Style::new().fg(ACCENT)
            } else {
                Style::new().gray()
            })
            // Scrollbar 是 StatefulWidget：画的时候要带上 state
            .render(area, buf, &mut state);
    }
}
