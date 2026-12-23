//! Global colours. Change colours only here

use ratatui::style::Color;

/// Accent (tint) colour: used for hover, drag and other highlights
pub const ACCENT: Color = Color::Rgb(78, 189, 98);
/// Text on an ACCENT background (the command palette's selected row): near black, readable on it whatever the
/// terminal's own background
pub const ON_ACCENT: Color = Color::Rgb(20, 22, 26);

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

/// The model label on the left of the input box's bottom border: a mid grey, readable on light and dark terminals
/// and quiet; its provider and effort add DIM on top
pub const MODEL_LABEL: Color = Color::Rgb(128, 128, 128);
/// The update label next to it: the header's yuzu, so it is noticed once without shouting
pub const UPDATE_LABEL: Color = Color::Rgb(216, 150, 42);

// The model picker (see model_picker.rs), the approval panel's sibling. Mid-tones again, for light and dark terminals;
// the model ids use the terminal's own foreground, and the quiet columns (provider, effort, vision) use MODEL_LABEL.

/// The picker's border, title and filter: the header's muted teal, so it reads apart from the approval panel's orange
pub const PICKER: Color = Color::Rgb(75, 143, 157);
/// "no key" on a model row: a warm amber that warns before sending without looking like a failure
pub const PICKER_NO_KEY: Color = Color::Rgb(200, 120, 50);

/// Code: text colour of inline code, background of code blocks
pub const CODE_FG: Color = Color::Rgb(229, 192, 123);
pub const CODE_BG: Color = Color::Rgb(40, 44, 52);

/// Link text
pub const LINK: Color = Color::Rgb(97, 175, 239);

/// Text inside block quotes
pub const QUOTE: Color = Color::Gray;

/// Syntax highlighting. Markdown code blocks use this bundled syntect theme: it's dark and was made for a background
/// close to CODE_BG, and only its foregrounds are used
pub const CODE_THEME: &str = "base16-ocean.dark";

// Code in tool output (read_file) has no background of its own and the terminal may be light or dark, so instead of a
// syntect theme it gets these few mid-tone colours, one per kind of token; everything else is DETAIL_TEXT.

/// Keywords, storage modifiers, language constants (fn, let, if, true)
pub const SYN_KEYWORD: Color = Color::Rgb(170, 90, 180);
/// String and character literals
pub const SYN_STRING: Color = Color::Rgb(75, 150, 75);
/// Comments (also italic)
pub const SYN_COMMENT: Color = Color::Rgb(120, 135, 120);
/// Number literals
pub const SYN_NUMBER: Color = Color::Rgb(200, 120, 50);
/// Type and class names, built-in types
pub const SYN_TYPE: Color = Color::Rgb(40, 145, 160);
/// Function names at definition and call
pub const SYN_FUNCTION: Color = Color::Rgb(65, 120, 205);

// The capy header at the top of the message area (see header.rs). Mid-tones again, for light and dark terminals;
// the header's text uses the terminal's own foreground, with DIM for the quieter parts.

/// Caramel: the capybara's outline and eye, and the name "capy". The same colour as TOOL_DONE
pub const CAPY: Color = Color::Rgb(176, 116, 60);
/// Muted teal: the waterline, its ripples, and the keys in the hint line
pub const WATER: Color = Color::Rgb(75, 143, 157);
/// The yuzu floating on the water: the header's one accent
pub const YUZU: Color = Color::Rgb(216, 150, 42);
/// Mid grey: the bubbles that rise before the capybara surfaces (splash only)
pub const BUBBLE: Color = Color::Rgb(139, 147, 158);

// The session usage meter on the input box's top border and its hover breakdown card (see usage_meter.rs).
// Mid-tones again, readable on light and dark terminals alike; counts use the terminal's own foreground.

/// Quiet mid grey for the border label in tokens view, matching MODEL_LABEL
pub const USAGE_METER: Color = Color::Rgb(128, 128, 128);
/// Muted teal for USD cost values and the breakdown card's title, matching WATER / PICKER
pub const USAGE_COST: Color = Color::Rgb(75, 143, 157);
/// Neutral mid grey for breakdown labels, unpriced dashes and the footnote
pub const USAGE_DIM: Color = Color::Rgb(128, 128, 128);
