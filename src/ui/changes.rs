//! What a turn changed, on the screen (docs/design/production.md, section 7): the row under it

use ratatui::style::Style;
use unicode_width::UnicodeWidthStr;

use super::messages::{Runs, cut};
use super::theme::{ACCENT, DIFF_ADD, DIFF_DEL, ERROR, TOOL_DIM};
use crate::thread::journal::Changes;

const AFTER: &str = "after the last change: ";
/// The same where there is little room
const THEN: &str = "then ";
/// A command that is cut to less says nothing any more
const LEAST: usize = 12;

/// `3 files changed  +42 −7 · after the last change: cargo test ✓`, in one line however narrow it is
pub fn row(changes: &Changes, width: usize) -> Runs {
    let dim = Style::new().fg(TOOL_DIM);
    let mut files = vec![(changes.files_text(), Style::new())];
    if let Some((added, removed)) = changes.lines_text() {
        files.push(("  ".into(), dim));
        files.push((added, Style::new().fg(DIFF_ADD)));
        files.push((" ".into(), dim));
        files.push((removed, Style::new().fg(DIFF_DEL)));
    }
    let (what, how) = changes.check_text();
    let how_style = match how {
        " ✓" => Style::new().fg(ACCENT).bold(),
        " ✗" => Style::new().fg(ERROR).bold(),
        _ => dim,
    };
    let check = |label: &str, what: &str| {
        let label = if changes.check.is_none() && label == THEN {
            ""
        } else {
            label
        };
        vec![
            (" · ".to_string(), dim),
            (label.to_string(), dim),
            (what.to_string(), Style::new()),
            (how.to_string(), how_style),
        ]
    };
    let room = |label: &str| width.saturating_sub(wide(&files) + wide(&check(label, "")));
    let (full, short) = (room(AFTER), room(THEN));
    if what.width() <= full {
        files.extend(check(AFTER, &what));
    } else if what.width() <= short || changes.check.is_some() && short >= LEAST {
        files.extend(check(THEN, &cut(&what, short)));
    }
    if wide(&files) > width {
        files.truncate(1);
        files[0].0 = cut(&files[0].0, width);
    }
    files
}

fn wide(runs: &Runs) -> usize {
    runs.iter().map(|(text, _)| text.width()).sum()
}

#[cfg(test)]
#[path = "changes_tests.rs"]
mod tests;
