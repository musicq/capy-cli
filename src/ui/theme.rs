//! 全局配色。改颜色只改这里

use ratatui::style::Color;

/// 强调色（tint color）：悬停、拖动等高亮都用它
pub const ACCENT: Color = Color::Rgb(78, 189, 98);

/// 不重要的东西：边框、引用竖线、代码块语言标签
pub const MUTED: Color = Color::DarkGray;

/// 代码：行内代码的文字色，代码块和行内代码的背景色
pub const CODE_FG: Color = Color::Rgb(229, 192, 123);
pub const CODE_BG: Color = Color::Rgb(40, 44, 52);

/// 链接文字
pub const LINK: Color = Color::Rgb(97, 175, 239);

/// 引用块里的文字
pub const QUOTE: Color = Color::Gray;
