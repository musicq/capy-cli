//! What changed in the files, on the screen (docs/design/production.md, section 7): the row under a turn, and the page
//! of `/diff`

use std::time::Duration;

use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::messages::{MessageBuilder, Part, Runs, cut};
use super::palette::{Page, TextPage};
use super::theme::{ACCENT, DETAIL_TEXT, DIFF_ADD, DIFF_DEL, ERROR, TOOL_DIM};
use super::toast::ToastKind;
use super::{App, LinkState, RECONNECTING, Sent};
use crate::session::{AFTER, Command, CommandResult, Diff, Response};
use crate::thread::journal::Changes;
use crate::undo::diff::{DiffFile, Now};

/// The page opens in this time, or it is said that it takes longer. The tests wait for it
const QUIET: Duration = Duration::from_millis(if cfg!(test) { 20_000 } else { 300 });
const OLD_CANT_DIFF: &str = "This thread's background process is an older capy that can't show what changed. It switches \
                             to this version when it is idle";

/// What opens the page. In the row it looks like something to click when the mouse is over it
pub const OPENS: &str = "/diff";
/// Instead of [`AFTER`] where there is little room
const THEN: &str = "then ";
/// A command that is cut to less says nothing any more
const LEAST: usize = 12;

/// `3 files changed  +42 −7 · after the last change: cargo test ✓ · /diff`, in one line however narrow it is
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
        let end = " · ".width() + OPENS.width();
        let itself = changes.itself_text();
        if wide(&files) + itself.width() + end <= width {
            files.push((itself.into(), dim));
        }
        if wide(&files) + end <= width {
            files.push((" · ".into(), dim));
            files.push((OPENS.into(), Style::new()));
        }
    } else if what.width() <= short || changes.check.is_some() && short >= LEAST {
        files.extend(check(THEN, &cut(&what, short)));
    }
    if wide(&files) > width {
        files.truncate(1);
        files[0].0 = cut(&files[0].0, width);
    }
    files
}

/// The page of `/diff`
pub fn render_page(builder: &mut MessageBuilder, diff: &Diff) {
    let dim = Style::new().fg(TOOL_DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut line = |text: String| builder.paragraph(&[(text, dim)], &[], &[]);
    let since = match &diff.since {
        Some(shown) => format!("Since before \"{shown}\""),
        None => "Since the start of this thread".to_string(),
    };
    line(format!("{since} · as the files are now"));
    if diff.files.is_empty() {
        line(String::new());
        line("Everything is again as it was".into());
    }
    let mut had_lines = true;
    for file in &diff.files {
        let has_lines = !file.hunks.is_empty();
        if had_lines || has_lines {
            builder.push_line(Vec::new(), true);
        }
        had_lines = has_lines;
        let mut heading = vec![(file.path.clone(), bold)];
        let how = match file.how {
            Now::New => Some("new"),
            Now::Deleted => Some("deleted"),
            Now::Changed => None,
        };
        let mut about =
            |gap: &str, text: String, style| heading.extend([(gap.into(), dim), (text, style)]);
        if let Some(how) = how {
            about("  ", how.into(), dim);
        }
        if file.added > 0 {
            let added = format!("+{}", file.added);
            about("  ", added, Style::new().fg(DIFF_ADD));
        }
        if file.removed > 0 {
            let gap = if file.added > 0 { " " } else { "  " };
            let removed = format!("−{}", file.removed);
            about(gap, removed, Style::new().fg(DIFF_DEL));
        }
        if let Some(note) = &file.note {
            about(" · ", note.clone(), dim);
        }
        builder.paragraph(&heading, &[], &[]);
        render_hunks(builder, file);
    }
    let mut end = Vec::new();
    if diff.more > 0 {
        let s = if diff.more == 1 { "" } else { "s" };
        end.push(format!("And {} more file{s}", diff.more));
    }
    if let Some(unrecorded) = &diff.unrecorded {
        let commands = match unrecorded.count {
            1 => "1 command".to_string(),
            n => format!("{n} commands"),
        };
        let why = &unrecorded.why;
        end.push(format!("Not in here is what {commands} changed: {why}"));
    }
    for text in end {
        builder.push_line(Vec::new(), true);
        builder.paragraph(&[(text, dim)], &[], &[]);
    }
}

/// The lines with their numbers: those of the file as it is now, and for a line that is gone the one that it had
fn render_hunks(builder: &mut MessageBuilder, file: &DiffFile) {
    let faint = Style::new().fg(DETAIL_TEXT).add_modifier(Modifier::DIM);
    let last = file.hunks.last();
    let last = last.map_or(0, |hunk| hunk.before.max(hunk.now) + hunk.lines.len());
    let width = last.to_string().len().max(3);
    let indent = [Part::Decor(" ".repeat(width + 3), faint)];
    for (i, hunk) in file.hunks.iter().enumerate() {
        if i > 0 {
            let gap = format!("{:>width$}", "⋯");
            builder.push_line(vec![Part::Decor(gap, faint)], false);
        }
        let (mut before, mut now) = (hunk.before, hunk.now);
        for line in &hunk.lines {
            let sign = line.chars().next();
            let (number, color) = match sign {
                Some('+') => (Some(now), DIFF_ADD),
                Some('-') => (Some(before), DIFF_DEL),
                Some('\\') => (None, TOOL_DIM),
                _ => (Some(now), DETAIL_TEXT),
            };
            before += usize::from(matches!(sign, Some('-' | ' ')));
            now += usize::from(matches!(sign, Some('+' | ' ')));
            let number = number.map(|number| number.to_string()).unwrap_or_default();
            let number = Part::Decor(format!("{number:>width$} "), faint);
            // Tabs have no fixed width in a terminal
            let line = line.replace('\t', "  ");
            let text = match sign {
                Some(sign @ ('+' | '-' | ' ')) => format!("{sign} {}", &line[1..]),
                _ => line,
            };
            builder.paragraph(&[(text, Style::new().fg(color))], &[number], &indent);
        }
    }
}

impl App {
    /// `/diff`, and a click on the row. `all`: from the start of the thread
    pub(super) fn open_diff(&mut self, all: bool) -> Result<(), String> {
        if !self.can("diff") {
            return Err(OLD_CANT_DIFF.to_string());
        }
        if self.link != LinkState::Up {
            return Err(RECONNECTING.to_string());
        }
        // It comes
        if self
            .waiting
            .iter()
            .any(|(sent, _)| matches!(sent, Sent::Diff))
        {
            return Ok(());
        }
        let command = Command::DiffGet { all };
        let mut reply = self.client.start(&command).map_err(|e| e.message)?;
        let result = self.runtime.block_on(self.client.wait(&mut reply, QUIET));
        self.receive_events();
        match result {
            Some(result) => self.show_diff(result),
            None => {
                let text = "The changes open in a moment";
                self.toast.show(ToastKind::Success, text.to_string());
                self.waiting.push((Sent::Diff, reply));
                Ok(())
            }
        }
    }

    pub(super) fn show_diff(&mut self, result: CommandResult) -> Result<(), String> {
        match result {
            // The question is where the page would be
            Ok(Response::Diff { diff }) if !self.is_asking() => {
                self.open_page(Page::Text(TextPage::diff(diff)));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }
}

fn wide(runs: &Runs) -> usize {
    runs.iter().map(|(text, _)| text.width()).sum()
}

#[cfg(test)]
#[path = "changes_tests.rs"]
mod tests;
