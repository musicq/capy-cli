//! Syntax highlighting with syntect: find a language by a code fence tag or a file path, and turn a block of code
//! into styled runs per line for ratatui.
//!
//! Two palettes, because the two places code shows up have different backgrounds:
//! - Markdown code blocks sit on our own dark CODE_BG, so a bundled dark syntect theme reads well there.
//! - Expanded tool output (read_file) has no background, and terminals may be light or dark. None of syntect's bundled
//!   themes reads on both (dark themes use near-white text, light ones near-black), so for this one we build a small theme
//!   in code whose few scope colours are the mid-tone SYN_* colours from theme.rs.
//!
//! Only foregrounds (plus bold/italic) are taken from a theme, never its background: the code block's background is ours,
//! and the detail area has none.
//!
//! Highlighting runs on every layout, and a streaming reply is laid out again for every chunk that arrives, so results
//! are cached per block; see Cache.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    self as hl, FontStyle, ScopeSelectors, StyleModifier, Theme, ThemeItem, ThemeSet, ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use crate::ui::theme::{
    CODE_THEME, DETAIL_TEXT, SYN_COMMENT, SYN_FUNCTION, SYN_KEYWORD, SYN_NUMBER, SYN_STRING,
    SYN_TYPE,
};

/// One highlighted line: its text in styled pieces, exactly the characters of the source line
pub type Runs = Vec<(String, Style)>;

/// Inputs past these limits are shown plain. Same guardrails as Codex CLI: very large inputs would take noticeable time
/// on the UI thread, and very long lines (minified code, data blobs) are where regex-based grammars get slow
const MAX_BYTES: usize = 512 * 1024;
const MAX_LINES: usize = 10_000;
const MAX_LINE_BYTES: usize = 4 * 1024;

/// Which colours to use
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Palette {
    /// The bundled dark theme, for markdown code blocks on CODE_BG
    CodeBlock,
    /// The mid-tone scope colours from theme.rs, for tool output on the terminal's own background
    Detail,
}

/// The bundled syntaxes, loaded the first time something is highlighted (~1.5 ms), then kept
fn syntaxes() -> &'static SyntaxSet {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme(palette: Palette) -> &'static Theme {
    static CODE: OnceLock<Theme> = OnceLock::new();
    static DETAIL: OnceLock<Theme> = OnceLock::new();
    match palette {
        Palette::CodeBlock => CODE.get_or_init(|| {
            let mut themes = ThemeSet::load_defaults().themes;
            themes.remove(CODE_THEME).unwrap_or_default()
        }),
        Palette::Detail => DETAIL.get_or_init(detail_theme),
    }
}

/// A minimal theme: a handful of scope groups, each in one of the SYN_* colours; everything else in DETAIL_TEXT,
/// the grey the detail area uses for plain output
fn detail_theme() -> Theme {
    let item = |selector: &str, color: Color, font: Option<FontStyle>| ThemeItem {
        scope: ScopeSelectors::from_str(selector).unwrap_or_default(),
        style: StyleModifier {
            foreground: Some(to_syntect(color)),
            background: None,
            font_style: font,
        },
    };
    Theme {
        settings: ThemeSettings {
            foreground: Some(to_syntect(DETAIL_TEXT)),
            ..ThemeSettings::default()
        },
        // When several match, syntect uses the most specific selector. storage.type stays with the keywords:
        // in most grammars it's fn / def / function / class, not a type name
        scopes: vec![
            item("keyword, storage, constant.language", SYN_KEYWORD, None),
            // Operators (= + && ...) are keyword.operator in most grammars; in keyword colour they're too busy
            item("keyword.operator", DETAIL_TEXT, None),
            item("string, constant.character", SYN_STRING, None),
            item("constant.numeric", SYN_NUMBER, None),
            item(
                "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, \
                 support.type, support.class",
                SYN_TYPE,
                None,
            ),
            item(
                "entity.name.function, support.function, variable.function",
                SYN_FUNCTION,
                None,
            ),
            item("comment", SYN_COMMENT, Some(FontStyle::ITALIC)),
        ],
        ..Theme::default()
    }
}

fn to_syntect(color: Color) -> hl::Color {
    match color {
        Color::Rgb(r, g, b) => hl::Color { r, g, b, a: 0xff },
        _ => hl::Color::WHITE,
    }
}

/// Find a language by a code fence's info string ("rust", "TS", "sh", "rust,ignore", "py title=x").
/// Unknown languages and plain text give None
pub fn syntax_for_token(info: &str) -> Option<&'static SyntaxReference> {
    let token = info
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()?
        .trim_start_matches('.')
        .to_ascii_lowercase();
    // Common tags syntect doesn't know by that name. TypeScript isn't bundled; JavaScript's grammar covers most of it
    let token = match token.as_str() {
        "shell" | "console" | "shell-session" | "zsh" | "sh" => "bash",
        "ts" | "tsx" | "typescript" | "jsx" | "mjs" | "cjs" | "javascript" | "node" => "js",
        "python" | "python3" | "py3" => "py",
        "jsonc" | "json5" => "json",
        "golang" => "go",
        "c++" | "cxx" | "hpp" => "cpp",
        "yml" => "yaml",
        "rs" => "rust",
        "text" | "txt" | "plain" | "plaintext" => return None,
        other => other,
    };
    let syntaxes = syntaxes();
    syntaxes
        .find_syntax_by_token(token)
        .filter(|syntax| syntax.name != "Plain Text")
}

/// Find a language by a file path: its whole name first (Makefile), then its extension
pub fn syntax_for_path(path: &str) -> Option<&'static SyntaxReference> {
    let path = Path::new(path);
    let syntaxes = syntaxes();
    let by = |s: Option<&std::ffi::OsStr>| {
        s.and_then(|s| s.to_str())
            .and_then(|s| syntaxes.find_syntax_by_extension(s))
    };
    by(path.file_name())
        .or_else(|| by(path.extension()))
        .or_else(|| {
            let ext = path.extension()?.to_str()?;
            syntax_for_token(ext)
        })
        .filter(|syntax| syntax.name != "Plain Text")
}

/// Highlight a block of code. Returns one Runs per line of text.split('\n'), each with exactly that line's characters;
/// None when the input is past the guardrails or the grammar fails, so the caller shows it plain.
/// The block goes through one highlighter, so state that spans lines (block comments, multi-line strings) carries over
pub fn highlight(text: &str, syntax: &SyntaxReference, palette: Palette) -> Highlighted {
    if text.len() > MAX_BYTES {
        return None;
    }
    let key = Key {
        palette,
        syntax: syntax.name.clone(),
        text: text.to_string(),
    };
    CACHE.with(|cache| {
        if let Some(hit) = cache.borrow_mut().get(&key) {
            return hit;
        }
        let result = highlight_uncached(text, syntax, palette).map(Rc::new);
        cache.borrow_mut().insert(key, result.clone());
        result
    })
}

fn highlight_uncached(text: &str, syntax: &SyntaxReference, palette: Palette) -> Option<Vec<Runs>> {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > MAX_LINES || lines.iter().any(|line| line.len() > MAX_LINE_BYTES) {
        return None;
    }
    let syntaxes = syntaxes();
    let mut highlighter = HighlightLines::new(syntax, theme(palette));
    let mut out = Vec::with_capacity(lines.len());
    let mut buf = String::new();
    for line in lines {
        // The grammars were loaded for newline-terminated lines
        buf.clear();
        buf.push_str(line);
        buf.push('\n');
        let pieces = highlighter.highlight_line(&buf, syntaxes).ok()?;
        let runs: Runs = pieces
            .into_iter()
            .map(|(style, piece)| (piece.trim_end_matches('\n').to_string(), to_ratatui(style)))
            .filter(|(piece, _)| !piece.is_empty())
            .collect();
        out.push(runs);
    }
    Some(out)
}

/// syntect style -> ratatui style: the foreground and bold/italic only, never the background
fn to_ratatui(style: hl::Style) -> Style {
    let fg = style.foreground;
    let mut out = Style::new().fg(Color::Rgb(fg.r, fg.g, fg.b));
    if style.font_style.contains(FontStyle::BOLD) {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        out = out.add_modifier(Modifier::ITALIC);
    }
    out
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    palette: Palette,
    syntax: String,
    text: String,
}

/// A highlighted block, one Runs per line, shared with the cache; None = show it plain
pub type Highlighted = Option<Rc<Vec<Runs>>>;

/// How many blocks the cache keeps
const CACHE_SIZE: usize = 64;

thread_local! {
    /// Layout only happens on the UI thread, so a thread-local needs no lock
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// Highlighted blocks, keyed by (palette, language, the whole text).
///
/// Every message change lays out the whole message list again, and while a reply streams in that happens for every
/// chunk. Keyed by content, a finished code block (or an expanded read_file output) is highlighted once and then
/// found again on every later layout; the block still growing at the end of a reply has new content each time,
/// so it costs one highlight per layout, which is the least possible without incremental parsing.
/// Those growing prefixes would pile up, so the cache is bounded: each entry remembers when it was last used,
/// and when it's full the least recently used half is dropped. Blocks on screen are used on every layout and stay
#[derive(Default)]
struct Cache {
    /// Each block's last-use stamp and its result
    entries: HashMap<Key, (u64, Highlighted)>,
    /// Counts lookups; an entry's stamp is the clock at its last use
    clock: u64,
    /// How many lookups found nothing and had to highlight (for tests)
    misses: u64,
}

impl Cache {
    /// The outer Option: found or not; the inner one is the cached result, which may be "show plain"
    fn get(&mut self, key: &Key) -> Option<Highlighted> {
        self.clock += 1;
        match self.entries.get_mut(key) {
            Some((stamp, result)) => {
                *stamp = self.clock;
                Some(result.clone())
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    fn insert(&mut self, key: Key, result: Highlighted) {
        if self.entries.len() >= CACHE_SIZE {
            let mut stamps: Vec<u64> = self.entries.values().map(|(stamp, _)| *stamp).collect();
            stamps.sort_unstable();
            let cutoff = stamps[stamps.len() / 2];
            self.entries.retain(|_, (stamp, _)| *stamp > cutoff);
        }
        self.entries.insert(key, (self.clock, result));
    }
}

/// How many highlights this thread had to compute so far (cache misses). Tests run each on its own thread
#[cfg(test)]
pub fn cache_misses() -> u64 {
    CACHE.with(|cache| cache.borrow().misses)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(syntax: Option<&SyntaxReference>) -> Option<&str> {
        syntax.map(|s| s.name.as_str())
    }

    #[test]
    fn finds_languages_by_tag() {
        assert_eq!(name(syntax_for_token("rust")), Some("Rust"));
        assert_eq!(name(syntax_for_token("Rust")), Some("Rust"));
        assert_eq!(name(syntax_for_token("rust,ignore")), Some("Rust"));
        assert_eq!(name(syntax_for_token("py title=x")), Some("Python"));
        assert_eq!(name(syntax_for_token("python")), Some("Python"));
        for shell in ["sh", "shell", "bash", "zsh", "console"] {
            assert_eq!(
                name(syntax_for_token(shell)),
                Some("Bourne Again Shell (bash)")
            );
        }
        for js in ["js", "ts", "TSX", "javascript"] {
            assert_eq!(name(syntax_for_token(js)), Some("JavaScript"));
        }
        assert_eq!(name(syntax_for_token("yml")), Some("YAML"));
        assert_eq!(name(syntax_for_token("json")), Some("JSON"));
        // Unknown, or not code at all
        assert_eq!(name(syntax_for_token("toml")), None);
        assert_eq!(name(syntax_for_token("nosuchlang")), None);
        assert_eq!(name(syntax_for_token("text")), None);
        assert_eq!(name(syntax_for_token("")), None);
    }

    #[test]
    fn finds_languages_by_path() {
        assert_eq!(name(syntax_for_path("src/agent.rs")), Some("Rust"));
        // Extensions match exactly first, then like a fence tag (case-insensitive, aliases)
        assert_eq!(name(syntax_for_path("/a/b/script.PY")), Some("Python"));
        assert_eq!(name(syntax_for_path("/a/b/script.py")), Some("Python"));
        assert_eq!(name(syntax_for_path("web/app.ts")), Some("JavaScript"));
        assert_eq!(name(syntax_for_path("Makefile")), Some("Makefile"));
        assert_eq!(name(syntax_for_path("notes.txt")), None);
        assert_eq!(name(syntax_for_path("Cargo.toml")), None);
        assert_eq!(name(syntax_for_path("README")), None);
    }

    #[test]
    fn keeps_the_text_and_colours_it() {
        let rust = syntax_for_token("rust").unwrap();
        let code = "/* a\nb */ fn main() {\n    let s = \"x\";\n}";
        let lines = highlight(code, rust, Palette::Detail).unwrap();
        // One entry per line, each with exactly its characters
        let texts: Vec<String> = lines
            .iter()
            .map(|runs| runs.iter().map(|(t, _)| t.as_str()).collect())
            .collect();
        assert_eq!(texts, code.split('\n').collect::<Vec<_>>());
        // The block comment's state carries into the second line
        assert_eq!(lines[1][0].0, "b ");
        let fg = |line: usize, text: &str| {
            lines[line]
                .iter()
                .find(|(t, _)| t.contains(text))
                .and_then(|(_, s)| s.fg)
        };
        assert_eq!(fg(1, "b "), Some(SYN_COMMENT));
        assert_eq!(fg(1, "*/"), Some(SYN_COMMENT));
        assert_eq!(fg(1, "fn"), Some(SYN_KEYWORD));
        assert_eq!(fg(1, "main"), Some(SYN_FUNCTION));
        assert_eq!(fg(2, "x"), Some(SYN_STRING));
        assert_eq!(fg(2, "let"), Some(SYN_KEYWORD));
        // Operators stay plain grey
        assert_eq!(fg(2, "="), Some(DETAIL_TEXT));
        // Never a background
        assert!(lines.iter().flatten().all(|(_, s)| s.bg.is_none()));
    }

    #[test]
    fn guardrails_fall_back_to_plain() {
        let rust = syntax_for_token("rust").unwrap();
        let long_line = "x".repeat(MAX_LINE_BYTES + 1);
        assert!(highlight(&long_line, rust, Palette::CodeBlock).is_none());
        let many_lines = "x\n".repeat(MAX_LINES + 1);
        assert!(highlight(&many_lines, rust, Palette::CodeBlock).is_none());
        let huge = "x".repeat(MAX_BYTES + 1);
        assert!(highlight(&huge, rust, Palette::CodeBlock).is_none());
    }

    #[test]
    fn cache_keeps_recent_blocks() {
        let rust = syntax_for_token("rust").unwrap();
        let before = cache_misses();
        highlight("fn a() {}", rust, Palette::CodeBlock);
        highlight("fn a() {}", rust, Palette::CodeBlock);
        assert_eq!(cache_misses() - before, 1);
        // Another palette is another entry
        highlight("fn a() {}", rust, Palette::Detail);
        assert_eq!(cache_misses() - before, 2);
        // Filling it up evicts old entries, but one in use keeps its place
        for i in 0..CACHE_SIZE * 2 {
            highlight("fn a() {}", rust, Palette::CodeBlock);
            highlight(&format!("fn b{i}() {{}}"), rust, Palette::CodeBlock);
        }
        let misses = cache_misses();
        highlight("fn a() {}", rust, Palette::CodeBlock);
        assert_eq!(cache_misses(), misses);
        CACHE.with(|cache| assert!(cache.borrow().entries.len() <= CACHE_SIZE));
    }
}
