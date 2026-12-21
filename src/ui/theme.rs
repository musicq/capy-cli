//! Global colours. Change colours only here

use ratatui::style::Color;

/// Accent (tint) colour: used for hover, drag and other highlights
pub const ACCENT: Color = Color::Rgb(78, 189, 98);

/// User message text: a grey a bit darker than the body text
pub const USER_TEXT: Color = Color::Rgb(150, 156, 168);

/// The marker in front of a running tool call: bright, so the call being waited on stands out
pub const TOOL: Color = Color::Rgb(209, 154, 102);

// Tool rows. Every colour here is a mid-tone, so it reads on light and dark terminal backgrounds alike;
// a tool's arguments use the terminal's own foreground and need no constant.

/// The marker of a finished tool call (and of a folded run of calls): a darker orange than TOOL, so finished work recedes
pub const TOOL_DONE: Color = Color::Rgb(176, 116, 60);

/// Tool name (bold) and the "N tool calls" of a fold summary: the strongest part of a tool row
pub const TOOL_NAME: Color = Color::Rgb(70, 130, 200);

/// Status of a call that worked
pub const TOOL_OK: Color = Color::Rgb(95, 145, 95);

/// Neutral mid grey: the "·" separators, a status that isn't final yet, the per-tool counts of a fold summary, edit headers
pub const TOOL_DIM: Color = Color::Rgb(128, 128, 128);

/// Failures: marker and status of a failed call, the failed count of a fold summary
pub const ERROR: Color = Color::Rgb(205, 75, 85);

/// Expanded tool output: a neutral grey, clearly apart from the title above it (line numbers add DIM on top)
pub const DETAIL_TEXT: Color = Color::Rgb(135, 135, 135);

/// Added ("+ ") and removed ("- ") lines in an edit's or write's preview
pub const DIFF_ADD: Color = Color::Rgb(70, 150, 80);
pub const DIFF_DEL: Color = Color::Rgb(195, 80, 80);

/// Unimportant things: borders, quote bars, code block language labels
pub const MUTED: Color = Color::DarkGray;

/// Code: text colour of inline code, background of code blocks
pub const CODE_FG: Color = Color::Rgb(229, 192, 123);
pub const CODE_BG: Color = Color::Rgb(40, 44, 52);

/// Link text
pub const LINK: Color = Color::Rgb(97, 175, 239);

/// Text inside block quotes
pub const QUOTE: Color = Color::Gray;
