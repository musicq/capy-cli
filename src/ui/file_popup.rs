//! The list of files that `@` opens in the input box. It looks and works like the command list (command_popup.rs), but
//! what is typed isn't only a filter here: it is part of a message, which stays on the screen below the list.
//!
//! Only typing opens it. So the arrow keys can go through a message with an `@` in it, and Enter sends one that was
//! pasted. Which files there are, and which match, is for files.rs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use tokio::sync::Notify;
use unicode_width::UnicodeWidthChar;

use super::files::{Files, MOST, Row};
use super::input::AtWord;
use super::palette::{Filter, List, Modal, Place, RowStyle, Title};
use crate::attachment;

const LOOKING: &str = "Looking for files…";
/// The files that the thread had last, before those of the project
const MOST_RECENT: usize = 8;

#[derive(Default)]
pub struct FilePopup {
    files: Files,
    /// Where the "@" is that it is open for: row and column
    open: Option<(usize, usize)>,
    /// Esc closed it for the "@" here. It stays closed as long as the cursor is in this word
    dismissed: Option<(usize, usize)>,
    /// What capy read or changed last in this thread, the newest first
    recent: Vec<String>,
    /// What is typed after the "@", and which of its characters the cursor is before
    filter: String,
    cursor: usize,
    /// The rows for it, and for which list of files that was
    rows: Vec<Row>,
    version: u64,
    list: List,
    /// Another row than the first was chosen, so it stays when more files are found
    moved: bool,
    /// Where it was drawn last time, for the mouse. Empty while it isn't on screen
    area: Rect,
}

impl FilePopup {
    /// A character was typed, and the cursor is in this word now
    pub fn typed(&mut self, word: Option<&AtWord>, root: &Path, news: &Arc<Notify>) {
        let Some(word) = word else {
            return;
        };
        let at = Some(word.at());
        if self.open != at && self.dismissed != at {
            self.open = at;
            self.dismissed = None;
            self.refresh();
            self.files.look(root, news);
        }
    }

    /// Bring it up to date with the word the cursor is in. Returns whether it is open: there are rows, or somebody
    /// is still looking for them
    pub fn sync(&mut self, word: Option<&AtWord>) -> bool {
        let at = word.map(AtWord::at);
        if self.dismissed != at {
            self.dismissed = None;
        }
        let Some(word) = word.filter(|_| self.open == at) else {
            self.close();
            return false;
        };
        self.cursor = word.cursor;
        if self.filter != word.text || self.version != self.files.version {
            let same = self.filter == word.text;
            let chosen = self.selected().filter(|_| same && self.moved).cloned();
            self.filter.clone_from(&word.text);
            self.version = self.files.version;
            self.rows = self.files.rows(&self.filter, &self.recent);
            let chosen = chosen.and_then(|old| self.rows.iter().position(|r| r.path == old.path));
            self.moved = chosen.is_some();
            match same {
                true => self.list.update(self.rows.len(), chosen.unwrap_or(0)),
                false => self.list.reset(self.rows.len(), 0),
            }
        }
        let open = !self.rows.is_empty() || self.files.is_looking();
        if !open {
            self.hide();
        }
        open
    }

    fn close(&mut self) {
        self.open = None;
        self.hide();
    }

    /// It isn't on screen: nothing for the mouse to hit
    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.list.hide();
    }

    /// Esc: the word is only text
    pub fn dismiss(&mut self) {
        self.dismissed = self.open;
        self.close();
    }

    /// Take in what was found. Returns whether that changes the list on screen
    pub fn receive(&mut self) -> bool {
        self.files.receive() && self.open.is_some()
    }

    /// The rows are made anew the next time
    fn refresh(&mut self) {
        self.version = self.files.version.wrapping_sub(1);
        self.moved = false;
    }

    /// The highlighted row. None while nothing was found yet
    pub fn selected(&self) -> Option<&Row> {
        self.rows.get(self.list.selected())
    }

    /// capy read or changed this file
    pub fn used(&mut self, path: &str, root: &Path) {
        let path = Path::new(path);
        let inside = match path.is_absolute() {
            true => path.strip_prefix(root).ok(),
            false => Some(path),
        };
        // Collecting the parts leaves out "./"
        let inside: Option<PathBuf> = inside.map(|path| {
            let parts = path.components();
            parts
                .filter(|part| *part != std::path::Component::CurDir)
                .collect()
        });
        let Some(path) = inside
            .as_deref()
            .and_then(Path::to_str)
            .filter(|p| !p.is_empty())
        else {
            return;
        };
        self.recent.retain(|known| known != path);
        self.recent.insert(0, path.to_string());
        self.recent.truncate(MOST_RECENT);
    }

    /// Another thread is shown
    pub fn forget(&mut self) {
        self.recent.clear();
        self.close();
    }

    /// A key that moves the selection. Returns false when it isn't one
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let moved = self.list.handle_key(key);
        self.moved |= moved;
        moved
    }

    /// Mouse: the same as in the command list. A click returns the row, which is highlighted then
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let before = self.list.selected();
        let clicked = self.list.handle_mouse(mouse, self.area);
        self.moved |= self.list.selected() != before;
        clicked.is_some()
    }

    /// Whether the mouse is over the list
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    pub fn on_row(&self, pos: Position) -> bool {
        self.list.row_at(pos).is_some()
    }

    /// Draw it, open. Returns where the cursor goes. Without room nothing is drawn
    pub fn render(&mut self, place: Place, buf: &mut Buffer) -> Option<Position> {
        self.hide();
        let filter = Filter {
            text: &self.filter,
            cursor: self.cursor,
        };
        let modal = Modal::open(place, Title::Own("Files"), filter, None, buf)?;
        self.area = modal.area;
        for row in self.list.show(modal.body) {
            let line = self.list.line(row);
            let look = RowStyle::new(row == self.list.selected(), line, buf);
            row_line(&self.rows[row], look, line.width).render(line, buf);
        }
        let note = match self.selected() {
            _ if self.files.is_looking() => LOOKING.to_string(),
            Some(row) if is_picture(&row.path) => "Attach this picture".to_string(),
            _ if self.files.is_cut() => format!("Only the first {MOST} files are here"),
            _ => "Put its path into your message".to_string(),
        };
        modal.note(&note, buf);
        if let Some(position) = self.list.position() {
            modal.position(&position, buf);
        }
        modal.cursor
    }

    #[cfg(test)]
    pub fn with_files(paths: &[&str]) -> Self {
        Self {
            files: Files::of(paths.iter().map(|path| path.to_string())),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn is_looking(&self) -> bool {
        self.files.is_looking()
    }

    #[cfg(test)]
    pub fn paths(&self) -> Vec<&str> {
        self.rows.iter().map(|row| row.path.as_str()).collect()
    }
}

/// Whether it is attached rather than named. By its name, as for a pasted path
pub fn is_picture(path: &str) -> bool {
    attachment::is_image_name(Path::new(path))
}

/// What stands for this path in the message: `@src/ui.rs`, or `@"my file.rs"` when nobody could tell where it ends
pub fn mention(path: &str) -> String {
    let odd = |c: char| c.is_whitespace() || matches!(c, '"' | '\'');
    match path.contains(odd) {
        true => format!("@\"{}\"", path.replace('"', "\\\"")),
        false => format!("@{path}"),
    }
}

/// One row: " src/ui/input.rs", the folder quiet. A path that is too long loses its beginning, as its name matters more
fn row_line(row: &Row, look: RowStyle, width: u16) -> Line<'static> {
    let path = row.path.as_str();
    let name = path.strip_suffix('/').unwrap_or(path).rfind('/');
    let name = name.map_or(0, |slash| slash + 1);
    // A cell stays free on both sides
    let room = usize::from(width).saturating_sub(2);
    let cells = |c: char| c.width().unwrap_or(0);
    let mut start = path.len();
    let mut used = 0;
    let whole = path.chars().map(cells).sum::<usize>() <= room;
    for (at, c) in path.char_indices().rev() {
        used += cells(c);
        // One cell is for the "…"
        if used > room.saturating_sub(usize::from(!whole)) {
            break;
        }
        start = at;
    }
    let mut spans = vec![Span::raw(" ")];
    if !whole {
        spans.push(Span::styled("…", look.quiet()));
    }
    // Characters that look the same become one span
    let style_at = |at: usize| {
        let style = if at < name { look.quiet() } else { look.name() };
        match row.hits.iter().any(|hit| hit.contains(&at)) {
            true => look.matched(style),
            false => style,
        }
    };
    let mut part = String::new();
    let mut style = None;
    for (at, c) in path.char_indices().skip_while(|(at, _)| *at < start) {
        let here = style_at(at);
        if let Some(before) = style.replace(here)
            && before != here
        {
            spans.push(Span::styled(std::mem::take(&mut part), before));
        }
        part.push(c);
    }
    if let Some(style) = style {
        spans.push(Span::styled(part, style));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::tests::{PLACE, SCREEN, place, text};
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    /// "@" at this column, and what is typed after it, with the cursor at its end
    fn word(column: usize, typed: &str) -> AtWord {
        AtWord {
            row: 0,
            start: column,
            end: column + 1 + typed.chars().count(),
            text: typed.to_string(),
            cursor: typed.chars().count(),
        }
    }

    fn typed(popup: &mut FilePopup, word: &AtWord) -> bool {
        popup.typed(Some(word), Path::new(""), &Arc::default());
        popup.sync(Some(word))
    }

    fn draw(popup: &mut FilePopup, place: Place) -> Vec<String> {
        let mut buf = Buffer::empty(place.screen);
        popup.render(place, &mut buf);
        text(&buf)
    }

    #[test]
    fn only_typing_opens_it_and_esc_holds_for_the_word() {
        let mut popup = FilePopup::with_files(&["src/ui.rs", "src/undo.rs"]);
        // The cursor came here with the arrow keys
        assert!(!popup.sync(Some(&word(4, "ui"))));
        assert!(typed(&mut popup, &word(4, "u")));
        assert_eq!(popup.paths(), ["src/ui.rs", "src/undo.rs"]);
        assert!(popup.sync(Some(&word(4, "ui"))));
        assert_eq!(popup.paths(), ["src/ui.rs"]);
        // Nothing matches: closed, until something does
        assert!(!typed(&mut popup, &word(4, "uix")));
        assert!(popup.sync(Some(&word(4, "ui"))));
        popup.dismiss();
        assert!(!typed(&mut popup, &word(4, "u")));
        // Another word is another question, and so is this one after that
        assert!(typed(&mut popup, &word(9, "u")));
        assert!(!popup.sync(None));
        assert!(typed(&mut popup, &word(4, "u")));
    }

    #[test]
    fn a_path_that_does_not_end_at_a_blank_is_in_quotes() {
        assert_eq!(mention("src/ui.rs"), "@src/ui.rs");
        assert_eq!(mention("my file.rs"), "@\"my file.rs\"");
        assert_eq!(mention("a\"b.rs"), "@\"a\\\"b.rs\"");
    }

    #[test]
    fn a_file_of_this_thread_is_named_from_the_project_on() {
        let mut popup = FilePopup::default();
        let root = Path::new("/work/app");
        for path in [
            "a.rs",
            "/work/app/src/b.rs",
            "/etc/hosts",
            "./a.rs",
            "/work/app",
        ] {
            popup.used(path, root);
        }
        assert_eq!(popup.recent, ["a.rs", "src/b.rs"]);
        popup.forget();
        assert!(popup.recent.is_empty());
    }

    #[test]
    fn it_looks_like_the_command_list_and_a_long_path_keeps_its_name() {
        let long = "a/".repeat(40) + "deep/name.rs";
        let mut popup = FilePopup::with_files(&["src/name.rs", "name.png", &long]);
        assert!(typed(&mut popup, &word(0, "name")));
        let rows = draw(&mut popup, PLACE);
        assert!(rows[0].starts_with("  ╭─ Files ─"), "{rows:#?}");
        assert!(rows[1].starts_with("  │ > name "), "{rows:#?}");
        assert!(rows[3].starts_with("  │  name.png "), "{rows:#?}");
        assert!(rows[4].starts_with("  │  src/name.rs "), "{rows:#?}");
        assert!(rows[5].contains("  │  …"), "{rows:#?}");
        assert!(rows[5].ends_with("/a/deep/name.rs  │  "), "{rows:#?}");
        assert!(rows[16].contains("Attach this picture"), "{rows:#?}");
        assert!(popup.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert_eq!(popup.selected().unwrap().path, "src/name.rs");
        let rows = draw(&mut popup, PLACE);
        assert!(
            rows[16].contains("Put its path into your message"),
            "{rows:#?}"
        );
        // Any size draws it without panicking
        for width in 1..90 {
            draw(&mut popup, place(width, 12));
            draw(&mut popup, place(SCREEN.width, width / 3 + 1));
        }
    }
}
