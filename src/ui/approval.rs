//! 确认面板：agent 要改文件或跑命令时，在输入框的位置弹出来，问用户允不允许。
//!
//! 面板显示的时候按键都归它：↑↓ 选、Enter 确认，也可以直接按 y / a / n，Esc 等于拒绝。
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
/// 用户的选择
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// 这一次允许
    Allow,
    /// 允许，并且切到 full access，以后都不问
    AllowAll,
    Deny,
}

impl Choice {
    pub fn allowed(self) -> bool {
        self != Choice::Deny
    }
}

/// 选项：选择、显示的文字、快捷键。顺序就是屏幕上的顺序
const OPTIONS: [(Choice, &str, &str); 3] = [
    (Choice::Allow, "允许", "y"),
    (
        Choice::AllowAll,
        "允许，以后都不问（切到 full access）",
        "a",
    ),
    (Choice::Deny, "拒绝", "n"),
];

pub struct ApprovalPrompt {
    /// 第一行：调用了什么工具、对什么东西
    title: String,
    /// 下面的预览：要写的内容、要改的行、完整的命令
    preview: Vec<String>,
    /// 当前选中的是 OPTIONS 里的第几个
    selected: usize,
    /// 上一次画的时候整个面板和每个选项在屏幕上的位置，鼠标要用
    area: Rect,
    option_areas: [Rect; OPTIONS.len()],
}

impl ApprovalPrompt {
    pub fn new(call: &ToolCall) -> Self {
        let preview = tools::preview(call);
        ApprovalPrompt {
            title: tools::describe(call),
            preview: preview.lines().map(str::to_string).collect(),
            selected: 0,
            area: Rect::default(),
            option_areas: [Rect::default(); OPTIONS.len()],
        }
    }

    /// 按键。做出选择时返回 Some(选择)。
    /// Shift+Tab 不在这里：它是全局的切换模式键，App 先截走了
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Choice> {
        let last = OPTIONS.len() - 1;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Tab => self.selected = (self.selected + 1) % OPTIONS.len(),
            KeyCode::Enter => return Some(OPTIONS[self.selected].0),
            KeyCode::Char('y' | 'Y' | '1') => return Some(Choice::Allow),
            KeyCode::Char('a' | 'A' | '2') => return Some(Choice::AllowAll),
            KeyCode::Char('n' | 'N' | '3') | KeyCode::Esc => return Some(Choice::Deny),
            _ => {}
        }
        None
    }

    /// 鼠标：移到选项上就选中它，点一下就是确定
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Choice> {
        let pos = Position::new(mouse.column, mouse.row);
        let hovered = self
            .option_areas
            .iter()
            .position(|area| area.contains(pos))?;
        self.selected = hovered;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => Some(OPTIONS[hovered].0),
            _ => None,
        }
    }

    /// 鼠标在不在面板上
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// 面板需要多高：边框 2 行 + 标题 1 行 + 预览 + 空行 1 行 + 每个选项 1 行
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
                " ↑↓ 选择 · Enter 确认 · y 允许 · a 都允许 · n / Esc 拒绝 ",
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
        for (i, (_, label, key)) in OPTIONS.iter().enumerate() {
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
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        assert_eq!(p.handle_key(key(KeyCode::Down)), None);
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::AllowAll));
        // 到底了再按也停在最后一个
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Deny));
        // Tab 转一圈回到第一个
        p.handle_key(key(KeyCode::Tab));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), Some(Choice::Allow));
        assert_eq!(
            p.handle_key(key(KeyCode::Char('a'))),
            Some(Choice::AllowAll)
        );
        assert_eq!(p.handle_key(key(KeyCode::Char('n'))), Some(Choice::Deny));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), Some(Choice::Deny));
        assert_eq!(p.handle_key(key(KeyCode::Char('x'))), None);
    }

    #[test]
    fn click_an_option() {
        let mut p = prompt();
        // 边框 + 标题 + 2 行预览 + 空行 + 3 个选项
        assert_eq!(p.height(), 9);
        let area = Rect::new(0, 10, 40, p.height());
        let mut buf = Buffer::empty(area);
        (&mut p).render(area, &mut buf);
        // 选项从第 10 + 1(边框) + 4 = 15 行开始，“拒绝”是第三个，在 17 行
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(p.handle_mouse(click(17)), Some(Choice::Deny));
        assert_eq!(p.handle_mouse(click(16)), Some(Choice::AllowAll));
        assert_eq!(p.handle_mouse(click(15)), Some(Choice::Allow));
        assert_eq!(p.handle_mouse(click(12)), None);
    }
}
