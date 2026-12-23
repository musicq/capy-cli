//! The markdown `/config`, `/skills` and `/mcp` answer with, as the command palette's pages show it
//! (ui/messages/markdown.rs, render_page): *emphasis* for what should stand back, **bold** for names and for the
//! states connected, failed, missing and disconnected, and everything that isn't ours (paths, names, errors) in code
//! spans, so that nothing in it is taken for markdown

/// Goes on on the next line, in the same block
pub const BREAK: &str = "  \n";

/// `text` in a code span, shown exactly as it is. Line breaks in it are kept, by a span per line
pub fn code(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(span)
        .collect();
    lines.join(BREAK)
}

fn span(text: &str) -> String {
    // A fence longer than any run of backticks inside it
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    // One blank at each end is taken off again; without it the text's own would be, or its backtick joins the fence
    let edge = |c: char| c == '`' || c == ' ';
    let pad = if text.starts_with(edge) || text.ends_with(edge) {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_spans_hold_anything() {
        assert_eq!(code("a <b> *c*"), "`a <b> *c*`");
        assert_eq!(code("run `x` now"), "``run `x` now``");
        assert_eq!(code("`x`"), "`` `x` ``");
        assert_eq!(code("one\n\ntwo\n"), "`one`  \n`two`");
        assert_eq!(code(""), "");
    }
}
