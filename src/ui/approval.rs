//! 确认面板：agent 要改文件或跑命令时，在输入框的位置弹出来，问用户允不允许。
//!
//! 面板显示的时候按键都归它：↑↓ 选、Enter 确认，也可以直接按 y / n，Esc 等于拒绝。
//! 鼠标点选项也行

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};

use super::theme::{ACCENT, MUTED, TOOL};
use crate::llm::ToolCall;
use crate::tools;

/// 预览最多显示几行，再多就省略
const MAX_PREVIEW_LINES: usize = 12;
/// 选项：显示的文字、快捷键
const OPTIONS: [(&str, &str); 2] = [("允许", "y"), ("拒绝", "n")];

pub struct ApprovalPrompt {
    /// 第一行：调用了什么工具、对什么东西
    title: String,
    /// 下面的预览：要写的内容、要改的行、完整的命令
    preview: Vec<String>,
    /// 当前选中的选项：0 允许，1 拒绝
    selected: usize,
    /// 上一次画的时候整个面板和两个选项在屏幕上的位置，鼠标要用
    area: Rect,
    option_areas: [Rect; 2],
}

impl ApprovalPrompt {
    pub fn new(call: &ToolCall) -> Self {
        let preview = tools::preview(call);
        ApprovalPrompt {
            title: tools::describe(call),
            preview: preview.lines().map(str::to_string).collect(),
            selected: 0,
            area: Rect::default(),
            option_areas: [Rect::default(); 2],
        }
    }

    /// 按键。做出选择时返回 Some(是否允许)
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<bool> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = 0,
            KeyCode::Down | KeyCode::Char('j') => self.selected = 1,
            KeyCode::Tab | KeyCode::BackTab => self.selected = 1 - self.selected,
            KeyCode::Enter => return Some(self.selected == 0),
            KeyCode::Char('y' | 'Y' | '1') => return Some(true),
            KeyCode::Char('n' | 'N' | '2') | KeyCode::Esc => return Some(false),
            _ => {}
        }
        None
    }

    /// 鼠标：移到选项上就选中它，点一下就是确定
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<bool> {
        let pos = Position::new(mouse.column, mouse.row);
        let hovered = self
            .option_areas
            .iter()
            .position(|area| area.contains(pos))?;
        self.selected = hovered;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => Some(hovered == 0),
            _ => None,
        }
    }

    /// 鼠标在不在面板上
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// 面板需要多高：边框 2 行 + 标题 1 行 + 预览 + 空行 1 行 + 选项 2 行
    pub fn height(&self) -> u16 {
        let preview = self.preview_lines().len() as u16;
        2 + 1 + preview + 1 + OPTIONS.len() as u16
    }

    /// 要显示的预览行：太长的截掉，最后补一行省略号
    fn preview_lines(&self) -> Vec<&str> {
        let mut lines: Vec<&str> = self
            .preview
            .iter()
            .take(MAX_PREVIEW_LINES)
            .map(String::as_str)
            .collect();
        if self.preview.len() > MAX_PREVIEW_LINES {
            lines.push("…");
        }
        lines
    }
}

/// &mut：画的时候顺便记下选项的位置，给鼠标用
impl Widget for &mut ApprovalPrompt {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(TOOL))
            .title(Span::styled(" 需要你确认 ", Style::new().fg(TOOL).bold()))
            .title_bottom(Span::styled(
                " ↑↓ 选择 · Enter 确认 · y 允许 · n / Esc 拒绝 ",
                Style::new().fg(MUTED),
            ))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        self.area = area;

        let mut lines = vec![Line::from(vec![
            Span::styled("◆ ", Style::new().fg(TOOL)),
            Span::styled(self.title.clone(), Style::new().bold()),
        ])];
        for line in self.preview_lines() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(line.to_string(), preview_style(line)),
            ]));
        }
        lines.push(Line::default());

        // 选项从第几行开始（相对面板内部）
        let first_option = lines.len() as u16;
        for (i, (label, key)) in OPTIONS.iter().enumerate() {
            let selected = i == self.selected;
            let (marker, style) = if selected {
                ("› ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                ("  ", Style::new())
            };
            lines.push(Line::from(vec![
                Span::styled(marker, style),
                Span::styled(format!("{}. {label}", i + 1), style),
                Span::styled(format!("  {key}"), Style::new().fg(MUTED)),
            ]));
            // 整行都算点中这个选项
            self.option_areas[i] =
                Rect::new(inner.x, inner.y + first_option + i as u16, inner.width, 1)
                    .intersection(inner);
        }

        // 不折行：太长的行直接截掉，面板高度才能算得准
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

/// 预览里 + 开头的是要加的行（绿），- 开头的是要删的行（红），其他的暗色
fn preview_style(line: &str) -> Style {
    if line.starts_with("+ ") {
        Style::new().fg(Color::Green)
    } else if line.starts_with("- ") {
        Style::new().fg(Color::Red)
    } else {
        Style::new().fg(MUTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;
    use serde_json::json;

    fn prompt() -> ApprovalPrompt {
        ApprovalPrompt::new(&ToolCall {
            id: "1".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
        })
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_choose() {
        let mut p = prompt();
        assert_eq!(p.handle_key(key(KeyCode::Down)), None);
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(false));
        p.handle_key(key(KeyCode::Up));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(true));
        assert_eq!(p.handle_key(key(KeyCode::Char('n'))), Some(false));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(false));
        assert_eq!(p.handle_key(key(KeyCode::Char('x'))), None);
    }

    #[test]
    fn click_an_option() {
        let mut p = prompt();
        // 边框 + 标题 + 2 行预览 + 空行 + 2 个选项
        assert_eq!(p.height(), 8);
        let area = Rect::new(0, 10, 40, p.height());
        let mut buf = Buffer::empty(area);
        (&mut p).render(area, &mut buf);
        // “拒绝”在第 10 + 1(边框) + 4 + 1 = 16 行
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(p.handle_mouse(click(16)), Some(false));
        assert_eq!(p.handle_mouse(click(15)), Some(true));
        assert_eq!(p.handle_mouse(click(12)), None);
    }
}
