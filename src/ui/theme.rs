//! Global colours. Change colours only here

use ratatui::style::Color;

/// Accent (tint) colour: used for hover, drag and other highlights
pub const ACCENT: Color = Color::Rgb(78, 189, 98);

/// User message text: a grey a bit darker than the body text
pub const USER_TEXT: Color = Color::Rgb(150, 156, 168);

/// The marker in front of tool calls
pub const TOOL: Color = Color::Rgb(209, 154, 102);

/// Unimportant things: borders, quote bars, code block language labels
pub const MUTED: Color = Color::DarkGray;

/// Code: text colour of inline code, background of code blocks
pub const CODE_FG: Color = Color::Rgb(229, 192, 123);
pub const CODE_BG: Color = Color::Rgb(40, 44, 52);

/// Link text
pub const LINK: Color = Color::Rgb(97, 175, 239);

/// Text inside block quotes
pub const QUOTE: Color = Color::Gray;
