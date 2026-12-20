//! 全局配色。改颜色只改这里

use ratatui::style::Color;

/// 强调色（tint color）：悬停、拖动等高亮都用它
pub const ACCENT: Color = Color::Rgb(78, 189, 98);

/// 选中文字的背景色：偏暗的绿，和强调色同一个色系，白字在上面也看得清
pub const SELECTION_BG: Color = Color::Rgb(48, 96, 60);
