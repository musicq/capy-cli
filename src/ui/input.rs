use std::ops::Range;
use std::sync::LazyLock;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Block, BorderType, Padding, Widget};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use regex::Regex;

use super::theme::{ACCENT, MODEL_LABEL};
use crate::attachment::Attachment;
use crate::skills::truncate_description;

/// Minimum rows of the text area; when growing with the content, at most this many (beyond that it scrolls).
/// Dragging the top border with the mouse can make it taller than AUTO_MAX_LINES
const MIN_LINES: u16 = 3;
const AUTO_MAX_LINES: u16 = 6;
/// The top and bottom borders take 1 row each
const BORDER_ROWS: u16 = 2;
/// Lines per wheel notch, same as the message area
const WHEEL_LINES: i16 = 3;
/// In front of the text of a command line
const SHELL_PROMPT: &str = "! ";
const SHELL_PLACEHOLDER: &str = "Run a command yourself, outside the sandbox";

/// The input box at the bottom: editing, wrapping and scrolling are left to ratatui-textarea; we only configure it and handle the real cursor
pub struct InputBox {
    // 'static: the TextArea's block title etc. only use string literals and borrow nothing else
    textarea: TextArea<'static>,
    /// Number of text rows set by dragging the top border. None = never dragged, grows purely with the content
    manual_lines: Option<u16>,
    /// Where it was drawn last time; mouse events use it to tell whether the top border was hit
    area: Rect,
    /// The mouse is hovering over the top border
    top_hover: bool,
    /// The top border is held down and being dragged to resize
    resizing: bool,
    /// Images attached to the input box. The N in a [image N] placeholder in the text is the Nth image here (counting from 1)
    images: Vec<Attachment>,
    /// Up/Down is going through earlier inputs; see recall
    browsing: Option<Browsing>,
    placeholder: &'static str,
    /// The box as it was before its first line started with "/", to go back to when the command list closes
    before: Option<TextArea<'static>>,
    /// The command palette is open: nothing of the text is shown. Set by cover
    covered: bool,
    /// The first line is the command list's filter. Set by cover
    filtering: bool,
    /// The text is a command to run: a `!` was typed in front of it. That isn't part of the text
    shell: bool,
}

/// What take_command took, for put_back
pub struct TakenCommand {
    textarea: TextArea<'static>,
    before: Option<TextArea<'static>>,
}

/// The earlier input shown in the box while going through the history with Up/Down
struct Browsing {
    /// Which entry (an index into the history, oldest first)
    index: usize,
    /// The text that was put in. Browsing lasts only while the box still holds exactly this: any edit (typing, deleting,
    /// pasting, attaching an image) changes the text and so ends it, without every editing path having to say so
    text: String,
}

/// A message sent with Enter: the text without placeholders, plus the images they reference
pub struct Submission {
    pub text: String,
    pub images: Vec<Attachment>,
}

/// The word that the cursor is in, when it begins with "@": what the list of files goes by. Columns are in characters
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtWord {
    pub row: usize,
    /// The column of the "@", and the one after the word
    pub start: usize,
    pub end: usize,
    /// What is typed after the "@"
    pub text: String,
    /// Which of its characters the cursor is before
    pub cursor: usize,
}

impl AtWord {
    /// Where it begins: which word it is, however it goes on
    pub fn at(&self) -> (usize, usize) {
        (self.row, self.start)
    }
}

/// What is in the input box, for another process to put back (ui/restart.rs): the text with its [image N]
/// placeholders, and the images they stand for
#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub text: String,
    /// It is a command to run
    pub shell: bool,
    /// Row and column, in characters
    pub cursor: (usize, usize),
    pub images: Vec<Attachment>,
    /// The height set by dragging the top border, in text rows
    pub lines: Option<u16>,
}

impl Default for InputBox {
    fn default() -> Self {
        Self {
            textarea: new_textarea(),
            manual_lines: None,
            area: Rect::default(),
            top_hover: false,
            resizing: false,
            images: Vec::new(),
            browsing: None,
            placeholder: "",
            before: None,
            covered: false,
            filtering: false,
            shell: false,
        }
    }
}

/// The box around the text. A command line looks different, and has room for its `!`
fn frame(shell: bool) -> Block<'static> {
    let (border, left) = match shell {
        true => (Style::new().fg(ACCENT), 1 + SHELL_PROMPT.len() as u16),
        // Dark grey border, distinct from the default foreground of the text
        false => (Style::new().dark_gray(), 1),
    };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        // 1 cell on each side, so the text doesn't touch the border
        .padding(Padding::new(left, 1, 0, 0))
}

/// Create a configured, empty TextArea. Used at start-up and to clear the box after sending
fn new_textarea() -> TextArea<'static> {
    let mut textarea = TextArea::default();
    textarea.set_block(frame(false));
    // Wrap at word boundaries first; split by character only when a word is longer than the line
    textarea.set_wrap_mode(WrapMode::WordOrGlyph);
    // By default it draws a reversed block as the cursor; we use the terminal's real cursor instead, so clear the style
    textarea.set_cursor_style(Style::default());
    // By default it underlines the cursor line; the input box doesn't need that
    textarea.set_cursor_line_style(Style::default());
    textarea
}

/// Whether the first line may be the command list's
fn is_command(textarea: &TextArea) -> bool {
    textarea.lines()[0].starts_with('/')
}

impl InputBox {
    /// Make an edit, and remember the box from before it if that made the first line a command's
    fn edit<T>(&mut self, edit: impl FnOnce(&mut Self) -> T) -> T {
        if self.shell {
            self.before = None;
            return edit(self);
        }
        let was = (!is_command(&self.textarea)).then(|| self.textarea.clone());
        let result = edit(self);
        if !is_command(&self.textarea) {
            self.before = None;
        } else if was.is_some() {
            self.before = was;
        }
        result
    }

    /// The box from before the first line was a command's. None if the lines below it changed since: they would be lost
    fn before(&self) -> Option<&TextArea<'static>> {
        let below = &self.textarea.lines()[1..];
        self.before.as_ref().filter(|b| &b.lines()[1..] == below)
    }

    /// Whether the text is a command to run
    pub fn is_shell(&self) -> bool {
        self.shell
    }

    /// Turn the box into a command line, or back. The text stays
    pub fn set_shell(&mut self, shell: bool) {
        self.shell = shell;
        self.textarea.set_block(frame(shell));
    }

    /// The command, if there is one
    pub fn shell_line(&self) -> Option<String> {
        let text = self.textarea.lines().join("\n");
        Some(text.trim().to_string()).filter(|text| self.shell && !text.is_empty())
    }

    /// Nothing is in the box any more, and it is an ordinary one
    pub fn clear(&mut self) {
        self.set_draft(Draft {
            lines: self.manual_lines,
            ..Draft::default()
        });
    }

    /// A key at the very start of the text that turns the box into a command line, or back. Only what is typed counts:
    /// pasted text may begin with anything. With an image in it the text is a message
    fn switches_shell(&self, key: KeyEvent) -> Option<bool> {
        let DataCursor(row, col) = self.textarea.cursor();
        if (row, col) != (0, 0) || self.textarea.is_selecting() {
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('!')
                if !self.shell && !control && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let mut lines = self.textarea.lines().iter();
                lines
                    .all(|line| placeholder_ranges(line).is_empty())
                    .then_some(true)
            }
            KeyCode::Backspace if self.shell => Some(false),
            KeyCode::Char('h' | 'u' | 'w') if self.shell && control => Some(false),
            _ => None,
        }
    }

    /// For the next frame and the mouse. `covered`: the command palette is open, so the box looks empty. `filtering`:
    /// its command list is, or is what Esc goes back to, so the first line is only a filter
    pub fn cover(&mut self, covered: bool, filtering: bool) {
        self.covered = covered;
        self.filtering = filtering;
    }

    /// Paste: insert the whole text at the cursor as is; newlines in it are just newlines and never send.
    /// Some terminals paste newlines as \r, so convert them all to \n
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.edit(|input| input.textarea.insert_str(text));
    }

    /// The same into the command list's filter, which begins after the "/"
    pub fn paste_into_filter(&mut self, text: &str) {
        self.stay_in_filter();
        self.paste(text);
    }

    /// Another text in place of all of it, which Ctrl+Z brings back. Images whose placeholders are still there stay
    pub fn replace(&mut self, text: &str) {
        if text != self.textarea.lines().join("\n") {
            self.edit(|input| {
                input.textarea.select_all();
                input.textarea.insert_str(text);
            });
        }
    }

    /// Attach an image to the input box: insert a [image N] placeholder at the cursor,
    /// editable like any other text, and deleting it means dropping the image. Returns the N in the placeholder
    pub fn attach(&mut self, image: Attachment) -> usize {
        self.images.push(image);
        let number = self.images.len();
        self.textarea.insert_str(format!("[image {number}]"));
        number
    }

    /// Sending failed (e.g. the model can't see images): put the text and images back so the user doesn't retype them.
    /// The placeholders all move after the text, renumbered. A draft that is there meanwhile stays, below it
    pub fn restore(&mut self, submission: Submission) {
        let known = self.images.len();
        let tokens = placeholders(known, submission.images.len());
        let text = match (submission.text.is_empty(), tokens.is_empty()) {
            (_, true) => submission.text,
            (true, false) => tokens,
            (false, false) => format!("{} {tokens}", submission.text),
        };
        self.images.extend(submission.images);
        // Above a command it would be run with it
        if self.shell {
            let command = self.shell_line();
            self.set_shell(false);
            if let Some(command) = command {
                self.textarea.select_all();
                self.textarea.insert_str(format!("!{command}"));
            }
        }
        if self.is_empty() {
            return self.paste(&text);
        }
        self.textarea.move_cursor(CursorMove::Jump(0, 0));
        self.textarea.insert_newline();
        self.textarea.move_cursor(CursorMove::Jump(0, 0));
        self.paste(&text);
    }

    /// The same while the command list is open: it goes into the box that comes back when the list closes, and the
    /// filter stays
    pub fn restore_behind_filter(&mut self, submission: Submission) {
        let Some(before) = self.before().cloned() else {
            return self.restore(submission);
        };
        let DataCursor(_, col) = self.textarea.cursor();
        let filter = self.textarea.lines()[0].clone();
        self.textarea = before;
        self.restore(submission);
        let before = self.textarea.clone();
        let below = before.lines()[1..].iter();
        let lines: Vec<&str> = [filter.as_str()]
            .into_iter()
            .chain(below.map(String::as_str))
            .collect();
        self.textarea = new_textarea();
        self.textarea.insert_str(lines.join("\n"));
        self.textarea
            .move_cursor(CursorMove::Jump(0, u16::try_from(col).unwrap_or(u16::MAX)));
        self.before = Some(before);
    }

    pub fn is_empty(&self) -> bool {
        !self.shell && self.has_no_text()
    }

    fn has_no_text(&self) -> bool {
        self.textarea.lines().iter().all(String::is_empty)
    }

    /// What an empty box says
    pub fn set_placeholder(&mut self, text: &'static str) {
        self.placeholder = text;
    }

    pub fn draft(&self) -> Draft {
        self.draft_of(&self.textarea)
    }

    /// The draft that is there again when the command list closes
    pub fn draft_behind_filter(&self) -> Draft {
        self.draft_of(self.before().unwrap_or(&self.textarea))
    }

    fn draft_of(&self, textarea: &TextArea) -> Draft {
        let DataCursor(row, col) = textarea.cursor();
        Draft {
            text: textarea.lines().join("\n"),
            shell: self.shell,
            cursor: (row, col),
            images: self.images.clone(),
            lines: self.manual_lines,
        }
    }

    /// Replace what's in the box with a draft
    pub fn set_draft(&mut self, draft: Draft) {
        self.browsing = None;
        self.before = None;
        self.textarea = new_textarea();
        self.set_shell(draft.shell);
        self.textarea.insert_str(draft.text);
        let (row, col) = draft.cursor;
        // Jump stops at the ends of the text
        self.textarea.move_cursor(CursorMove::Jump(
            u16::try_from(row).unwrap_or(u16::MAX),
            u16::try_from(col).unwrap_or(u16::MAX),
        ));
        self.images = draft.images;
        self.manual_lines = draft.lines;
    }

    /// The first line, for a command in it. None if an image is part of it: then it's a message
    pub fn first_line(&self) -> Option<&str> {
        let line = &self.textarea.lines()[0];
        (!self.shell && placeholder_ranges(line).is_empty()).then_some(line)
    }

    /// The command list closes without a command: back to the box from before the "/". Returns false, and leaves the
    /// text, if that isn't known, as when the "/" was pasted with more lines
    pub fn cancel_command(&mut self) -> bool {
        let Some(before) = self.before().cloned() else {
            return false;
        };
        self.textarea = before;
        self.before = None;
        true
    }

    /// Take the command on the first line out: the box is as it was before the "/". If that isn't known, only the line
    /// goes, and the rest stays as it is, placeholders and images included, with the cursor at its end
    pub fn take_command(&mut self) -> TakenCommand {
        let taken = TakenCommand {
            textarea: self.textarea.clone(),
            before: self.before.clone(),
        };
        if self.cancel_command() {
            return taken;
        }
        self.before = None;
        let lines = self.textarea.lines();
        // The newline goes too, if there is one
        let chars = lines[0].chars().count() + usize::from(lines.len() > 1);
        self.textarea.move_cursor(CursorMove::Jump(0, 0));
        self.textarea.delete_str(chars);
        self.textarea.move_cursor(CursorMove::Bottom);
        self.textarea.move_cursor(CursorMove::End);
        taken
    }

    /// The command didn't run: it is back
    pub fn put_back(&mut self, taken: TakenCommand) {
        self.textarea = taken.textarea;
        self.before = taken.before;
    }

    /// Plain Up/Down with the input history (oldest first). Returns true when the key was used for the history;
    /// false means it's an ordinary cursor key, for handle_key.
    ///
    /// From an empty box, Up shows the newest entry. While an entry is shown and unedited, Up goes to an older one
    /// only from its first line and Down to a newer one only from its last line, so a multi-line entry can still be
    /// moved around in; Down past the newest entry empties the box again
    pub fn recall(&mut self, up: bool, history: &[String]) -> bool {
        let current = self.textarea.lines().join("\n");
        let browsing = self
            .browsing
            .as_ref()
            .filter(|b| b.text == current && b.index < history.len());
        let next = match browsing {
            // Not browsing: only Up in an empty box starts it
            None => {
                self.browsing = None;
                if !up || !current.is_empty() || history.is_empty() {
                    return false;
                }
                Some(history.len() - 1)
            }
            Some(b) => {
                let DataCursor(row, _) = self.textarea.cursor();
                let last_row = self.textarea.lines().len() - 1;
                match up {
                    true if row != 0 => return false,
                    false if row != last_row => return false,
                    // Already the oldest: nothing further back
                    true if b.index == 0 => return true,
                    true => Some(b.index - 1),
                    false => (b.index + 1 < history.len()).then_some(b.index + 1),
                }
            }
        };
        // Recalled text never brings images back; whatever was attached belonged to the (empty or recalled) box
        self.images.clear();
        self.textarea = new_textarea();
        self.before = None;
        // A command is kept with its "!"
        let entry = next.map(|index| history[index].as_str());
        let command = entry.and_then(|entry| entry.strip_prefix('!'));
        self.set_shell(command.is_some());
        match next {
            Some(index) => {
                // Edited until the command list opens, it closes to the empty box this started from
                self.before = Some(new_textarea());
                // insert_str leaves the cursor at the end of the text
                let text = command.unwrap_or(&history[index]);
                self.textarea.insert_str(text);
                self.browsing = Some(Browsing {
                    index,
                    text: text.to_string(),
                });
            }
            None => self.browsing = None,
        }
        true
    }

    /// Handle a key. Returns what to send when Enter sends, otherwise None
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Submission> {
        if let Some(shell) = self.switches_shell(key) {
            self.set_shell(shell);
            return None;
        }
        self.edit(|input| input.edit_key(key))
    }

    /// The same while the first line is the command list's filter. The keys only reach the filter: not the "/" in front
    /// of it, and not the draft below. Deleting the "/" closes the list
    pub fn handle_filter_key(&mut self, key: KeyEvent) -> Option<Submission> {
        self.stay_in_filter();
        let was = self.textarea.clone();
        let before = self.before().cloned();
        if let Some(submission) = self.handle_key(key) {
            return Some(submission);
        }
        let lines = self.textarea.lines();
        if !is_command(&self.textarea) {
            if let Some(before) = before {
                self.textarea = before;
            }
        } else if lines.len() < was.lines().len() {
            // The draft was pulled up into the filter
            self.textarea = was;
        } else if lines == was.lines() {
            self.stay_in_filter();
        }
        None
    }

    /// Keep the cursor in the filter: on the first line, after the "/"
    fn stay_in_filter(&mut self) {
        let DataCursor(row, col) = self.textarea.cursor();
        if row > 0 {
            self.textarea.move_cursor(CursorMove::Jump(0, u16::MAX));
        } else if col == 0 {
            self.textarea.move_cursor(CursorMove::Jump(0, 1));
        }
    }

    fn edit_key(&mut self, key: KeyEvent) -> Option<Submission> {
        match key.code {
            // Shift+Enter inserts a newline. Alt+Enter is the fallback for terminals that can't tell Shift+Enter apart
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.textarea.insert_newline();
                None
            }
            // Ctrl+J inserts a newline: Ctrl+J sends \n, a different byte from Enter's \r, so every terminal can tell them apart.
            // In raw mode crossterm reports it as Char('j') + CONTROL.
            // TextArea's default for Ctrl+J is "delete to line start", so intercept it here
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.insert_newline();
                None
            }
            KeyCode::Enter => self.submit(),
            // The next two override TextArea's defaults (its Ctrl+U is undo) to match shell / macOS habits.
            // Ctrl+U deletes to the line start. In Zed's terminal Cmd+Backspace sends Ctrl+U
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.delete_line_by_head();
                None
            }
            // Undo moves to Ctrl+Z (in raw mode Ctrl+Z doesn't suspend the program; it arrives as a normal key), and to
            // Ctrl+_, where shells have it. Most terminals send the same byte for that as for Ctrl+7, and crossterm
            // takes it for that. The others name the key, which has the _ on it or not
            KeyCode::Char('z' | '7' | '_' | '-' | '/')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.textarea.undo();
                None
            }
            // An image placeholder acts as one unit: with the cursor inside it, left/right jump over all of it,
            // and Backspace / Delete remove all of it at once, never leaving half a [image
            KeyCode::Left if key.modifiers.is_empty() && self.skip_placeholder(false) => None,
            KeyCode::Right if key.modifiers.is_empty() && self.skip_placeholder(true) => None,
            KeyCode::Backspace if self.delete_placeholder(false) => None,
            KeyCode::Delete if self.delete_placeholder(true) => None,
            // Ctrl+W deletes a word: starting inside a placeholder it deletes the whole placeholder; otherwise TextArea's default behaviour
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if !self.delete_placeholder(false) {
                    self.textarea.input(key);
                }
                None
            }
            // It would be a tab like Tab's, and nobody means that
            KeyCode::BackTab => None,
            // Other keys go to TextArea's default mapping: typing, deleting, arrow keys, and
            // Ctrl+A/E line start/end, Ctrl+K delete to line end, Ctrl+W / Alt+Backspace delete a word, Ctrl+R redo, etc.
            _ => {
                self.textarea.input(key);
                None
            }
        }
    }

    /// Left/right jump over a whole placeholder. forward = to the right. Returns true when the key was handled
    fn skip_placeholder(&mut self, forward: bool) -> bool {
        let DataCursor(row, col) = self.textarea.cursor();
        let Some(range) = placeholder_at(&self.textarea.lines()[row], col, forward) else {
            return false;
        };
        let target = if forward { range.end } else { range.start };
        self.textarea
            .move_cursor(CursorMove::Jump(row as u16, target as u16));
        true
    }

    /// Backspace / Delete on a placeholder removes all of it at once. forward = Delete (removes after the cursor),
    /// false = Backspace (removes before the cursor). Returns true when the key was handled
    fn delete_placeholder(&mut self, forward: bool) -> bool {
        let DataCursor(row, col) = self.textarea.cursor();
        let Some(range) = placeholder_at(&self.textarea.lines()[row], col, forward) else {
            return false;
        };
        // delete_str deletes forward from the cursor, so move the cursor to the start of the placeholder first
        self.textarea
            .move_cursor(CursorMove::Jump(row as u16, range.start as u16));
        self.textarea.delete_str(range.len());
        true
    }

    /// The first line, while the cursor is on it: what the command popup completes. None while the cursor is on a
    /// later line, or while an unedited earlier input is shown, so Up/Down keep going through the history
    pub fn command_line(&self) -> Option<&str> {
        let DataCursor(row, _) = self.textarea.cursor();
        let lines = self.textarea.lines();
        let browsing = self
            .browsing
            .as_ref()
            .is_some_and(|b| b.text == lines.join("\n"));
        (row == 0 && !browsing && !self.shell).then(|| lines[0].as_str())
    }

    /// The word with the cursor in it, if it begins with "@" at the start of a line or after a blank. After `@"` blanks
    /// belong to it, up to the next quote. In a command "@" means something else
    pub fn at_word(&self) -> Option<AtWord> {
        if self.shell {
            return None;
        }
        let DataCursor(row, col) = self.textarea.cursor();
        let line: Vec<char> = self.textarea.lines()[row].chars().collect();
        let begins = |at: &usize| line[*at] == '@' && (*at == 0 || line[*at - 1].is_whitespace());
        // The nearest one before the cursor
        let start = (0..col.min(line.len())).rev().find(begins)?;
        let quoted = line.get(start + 1) == Some(&'"') && col > start + 1;
        let first = start + 1 + usize::from(quoted);
        let ends = |c: &char| match quoted {
            true => *c == '"',
            false => c.is_whitespace(),
        };
        let found = line[first..].iter().position(ends).map(|len| first + len);
        let (last, end) = match (found, quoted) {
            (Some(quote), true) => (quote, quote + 1),
            // Nobody knows how much of the line belongs to it
            (None, true) => (col, col),
            (found, false) => (found.unwrap_or(line.len()), found.unwrap_or(line.len())),
        };
        (col <= last).then(|| AtWord {
            row,
            start,
            end,
            text: line[first..last].iter().collect(),
            cursor: col - first,
        })
    }

    /// Take the word out, with the cursor in its place
    pub fn take_word(&mut self, word: &AtWord) {
        let column = |at: usize| u16::try_from(at).unwrap_or(u16::MAX);
        let start = CursorMove::Jump(column(word.row), column(word.start));
        self.textarea.move_cursor(start);
        self.textarea.delete_str(word.end - word.start);
    }

    /// Put this in at the cursor, with a blank after it
    pub fn insert_word(&mut self, text: &str) {
        let DataCursor(row, col) = self.textarea.cursor();
        let next = self.textarea.lines()[row].chars().nth(col);
        self.textarea.insert_str(text);
        match next.is_some_and(char::is_whitespace) {
            true => self.textarea.move_cursor(CursorMove::Forward),
            false => self.textarea.insert_char(' '),
        }
    }

    /// The cursor's column in its line, in characters
    pub fn cursor_column(&self) -> usize {
        self.textarea.cursor().1
    }

    /// Take all the text and clear the input box (the images go along). Blank content isn't sent
    pub fn submit(&mut self) -> Option<Submission> {
        if self
            .textarea
            .lines()
            .iter()
            .all(|line| line.trim().is_empty())
        {
            return None;
        }
        self.before = None;
        // mem::replace: put in a new empty TextArea and take out the old one whole (taking ownership)
        self.browsing = None;
        self.shell = false;
        let old = std::mem::replace(&mut self.textarea, new_textarea());
        let raw = old.into_lines().join("\n");
        Some(parse_submission(raw, std::mem::take(&mut self.images)))
    }

    /// Total height the input box needs (including borders), at most max_height.
    /// Grows with the content (3 to 6 rows); if the user dragged it taller, the larger of the two.
    /// The command list's filter doesn't count: the box keeps the height it had
    pub fn height(&self, width: u16, max_height: u16) -> u16 {
        let before = self.before().filter(|_| self.covered && self.filtering);
        let auto =
            visual_lines(before.unwrap_or(&self.textarea), width).clamp(MIN_LINES, AUTO_MAX_LINES);
        let lines = auto.max(self.manual_lines.unwrap_or(0));
        (lines + BORDER_ROWS).min(max_height)
    }

    /// Whether the mouse is on the top border row
    pub fn on_top_border(&self, pos: Position) -> bool {
        pos.y == self.area.y && pos.x >= self.area.x && pos.x < self.area.right()
    }

    pub fn is_resizing(&self) -> bool {
        self.resizing
    }

    /// Clear top-border hover when a control sitting on the border (the usage meter) owns the pointer
    pub fn clear_top_hover(&mut self) {
        self.top_hover = false;
    }

    /// Handle the mouse: hover highlights the top border, dragging the top border resizes. Returns true when the event was used
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        // Whatever the event, update the hover state first
        self.top_hover = self.on_top_border(pos);

        match mouse.kind {
            // Nothing to see there, and scrolling can move the cursor
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.covered && self.area.contains(pos) =>
            {
                true
            }
            MouseEventKind::Down(MouseButton::Left) if self.top_hover => {
                self.resizing = true;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if self.resizing => {
                // The bottom edge stays, the top border follows the mouse: new total height = bottom edge - mouse row
                let height = self.area.bottom().saturating_sub(mouse.row);
                let lines = height.saturating_sub(BORDER_ROWS).max(MIN_LINES);
                self.manual_lines = Some(lines);
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.resizing => {
                self.resizing = false;
                true
            }
            // Wheel over the input box: scroll its own content, 3 lines per notch.
            // TextArea::scroll moves the visible area; if the cursor is pushed out, it moves back into view
            MouseEventKind::ScrollUp if self.area.contains(pos) => {
                self.textarea.scroll((-WHEEL_LINES, 0));
                true
            }
            MouseEventKind::ScrollDown if self.area.contains(pos) => {
                self.textarea.scroll((WHEEL_LINES, 0));
                true
            }
            _ => false,
        }
    }

    /// The real cursor's position on screen. Call it after render, because render computes the scroll position
    pub fn cursor_position(&self, area: Rect) -> Option<Position> {
        // The text is drawn inside the border (and padding)
        let inner = self.textarea.block().map_or(area, |b| b.inner(area));
        // screen_cursor: the cursor's row and column in the whole wrapped text
        let cursor = self.textarea.screen_cursor();
        // scroll_offset: the row and column of the whole text at the top left of the visible area
        let (top_row, top_col) = self.textarea.scroll_offset();

        // The difference = the cursor's position in the visible area; None if it's scrolled out
        let row = cursor.row.checked_sub(top_row.into())?;
        let col = cursor.col.checked_sub(top_col.into())?;
        if row >= inner.height.into() || inner.width == 0 {
            return None;
        }
        // When a line is exactly full, the cursor's column equals the width and falls outside the box;
        // keep it on the last cell for now (TextArea doesn't wrap an extra line for it)
        let col = col.min(usize::from(inner.width) - 1);
        Some(Position::new(inner.x + col as u16, inner.y + row as u16))
    }
}

/// Total rows after wrapping the text at this width.
/// TextArea doesn't expose this number, so use a copy: move its cursor to the end,
/// draw it once into a scratch Buffer (so it wraps at this width); the cursor row + 1 is the total
fn visual_lines(textarea: &TextArea<'static>, width: u16) -> u16 {
    let mut probe = textarea.clone();
    probe.move_cursor(CursorMove::Bottom);
    probe.move_cursor(CursorMove::End);
    let area = Rect::new(0, 0, width, BORDER_ROWS + 1);
    (&probe).render(area, &mut Buffer::empty(area));
    probe.screen_cursor().row as u16 + 1
}

/// An image placeholder in the text, e.g. [image 1]
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[image (\d+)\]").expect("the placeholder regex is invalid"));

/// The placeholders of `count` images that come after the first `known`, separated by spaces
fn placeholders(known: usize, count: usize) -> String {
    (known + 1..=known + count)
        .map(|n| format!("[image {n}]"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Character ranges of all placeholders in a line (columns from 0, matching the cursor position)
fn placeholder_ranges(line: &str) -> Vec<Range<usize>> {
    PLACEHOLDER
        .find_iter(line)
        .map(|found| {
            let start = line[..found.start()].chars().count();
            let end = start + found.as_str().chars().count();
            start..end
        })
        .collect()
}

/// The placeholder the cursor touches. forward = look at the character to the right of the cursor (Delete / move right),
/// otherwise the one to the left (Backspace / move left).
/// A cursor right at the start of a placeholder touches it going right, right at its end touches it going left
fn placeholder_at(line: &str, col: usize, forward: bool) -> Option<Range<usize>> {
    placeholder_ranges(line).into_iter().find(|range| {
        if forward {
            range.start <= col && col < range.end
        } else {
            range.start < col && col <= range.end
        }
    })
}

/// Swap the placeholders in the text for the real images: the placeholders' positions decide the image order,
/// and a deleted placeholder means that image is dropped (it still exists, but nothing references it, so it goes away with this send)
fn parse_submission(raw: String, images: Vec<Attachment>) -> Submission {
    let mut attached = Vec::new();
    for captures in PLACEHOLDER.captures_iter(&raw) {
        let number: usize = captures[1].parse().unwrap_or(0);
        if let Some(image) = number.checked_sub(1).and_then(|i| images.get(i)) {
            attached.push(image.clone());
        }
    }
    Submission {
        text: PLACEHOLDER.replace_all(&raw, "").trim().to_string(),
        images: attached,
    }
}

/// Implemented for &mut: render records where it was drawn, so mouse events can check positions
impl Widget for &mut InputBox {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.area = area;
        // &TextArea already implements Widget, so hand it over. Covered, an empty one is drawn, so the real one keeps
        // its scroll position
        if self.covered {
            new_textarea().render(area, buf);
        } else {
            self.textarea.render(area, buf);
        }
        // Placeholders get their own colour. TextArea can only colour whole lines, so after drawing find [image N] in the cells and recolour it
        let inner = self
            .textarea
            .block()
            .map_or(area, |block| block.inner(area));
        if !self.shell {
            color_placeholders(inner, buf);
        } else if !self.covered
            && inner.width > 0
            && inner.height > 0
            && self.textarea.scroll_offset().0 == 0
        {
            let x = inner.x - SHELL_PROMPT.len() as u16;
            buf.set_string(x, inner.y, SHELL_PROMPT, Style::new().fg(ACCENT).bold());
        }
        // TextArea's own placeholder starts a cell to the right of the text
        if self.has_no_text() && !self.covered && !inner.is_empty() {
            let width = usize::from(inner.width);
            let style = Style::new().fg(MODEL_LABEL);
            let text = match self.shell {
                true => SHELL_PLACEHOLDER,
                false => self.placeholder,
            };
            let text = truncate_description(text, width);
            buf.set_stringn(inner.x, inner.y, text, width, style);
        }

        // While hovered or dragged, the top border row becomes a heavy line in the accent colour.
        // The corners are ┍ ┑ (thin vertical, heavy horizontal) so they join the thin vertical borders below
        if (self.top_hover || self.resizing) && area.width >= 2 {
            let y = area.y;
            for x in area.left()..area.right() {
                let symbol = if x == area.left() {
                    "┍"
                } else if x == area.right() - 1 {
                    "┑"
                } else {
                    "━"
                };
                buf[(x, y)].set_symbol(symbol).set_fg(ACCENT);
            }
        }
    }
}

/// The most cells a placeholder can take ("[image " + some digits + "]"); only this much needs checking in the cells
const MAX_PLACEHOLDER_WIDTH: u16 = 24;

/// Colour the [image N] placeholders on screen in the accent colour.
/// Search the drawn cells directly: placeholders are all ASCII, one cell per character;
/// starting from a "[" cell, join a short run and if the regex recognises it, change the foreground of those cells
fn color_placeholders(area: Rect, buf: &mut Buffer) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if buf[(x, y)].symbol() != "[" {
                continue;
            }
            let end = (x + MAX_PLACEHOLDER_WIDTH).min(area.right());
            let text: String = (x..end).map(|i| buf[(i, y)].symbol()).collect();
            let Some(found) = PLACEHOLDER.find(&text) else {
                continue;
            };
            if found.start() != 0 {
                continue;
            }
            for i in 0..found.end() as u16 {
                let cell = &mut buf[(x + i, y)];
                // Only the foreground changes; modifiers like the selection and cursor reverse stay
                cell.set_style(cell.style().fg(ACCENT));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn image(width: u32) -> Attachment {
        Attachment {
            mime: "image/png",
            data: format!("image-{width}"),
            width,
            height: 10,
        }
    }

    #[test]
    fn a_draft_moves_to_another_box() {
        let mut input = InputBox::default();
        input.paste("/update\nsee ");
        input.attach(image(1));
        input.paste(" and ");
        input.attach(image(2));
        input.paste("\nthänks");
        input.manual_lines = Some(9);
        assert_eq!(input.first_line(), Some("/update"));
        input.take_command();
        assert_eq!(text(&input), "see [image 1] and [image 2]\nthänks");
        assert_eq!(cursor(&input), (1, 6));
        // An image makes the line part of a message
        assert_eq!(input.first_line(), None);
        input.textarea.move_cursor(CursorMove::Jump(0, 4));

        let mut other = InputBox::default();
        other.paste("something else");
        other.set_draft(input.draft());
        assert_eq!(text(&other), text(&input));
        assert_eq!(cursor(&other), (0, 4));
        assert_eq!(other.manual_lines, Some(9));
        let sent = other.submit().unwrap();
        assert_eq!(sent.images.len(), 2);
        assert_eq!(sent.images[1].data, "image-2");

        // Only the command: an empty box is left
        input.set_draft(Draft {
            text: "/update".into(),
            ..Draft::default()
        });
        input.take_command();
        assert_eq!(text(&input), "");
        // A cursor that isn't in the text stops at its end
        input.set_draft(Draft {
            text: "ab".into(),
            cursor: (7, 70_000),
            ..Draft::default()
        });
        assert_eq!(cursor(&input), (0, 2));
    }

    fn text(input: &InputBox) -> String {
        input.textarea.lines().join("\n")
    }

    fn cursor(input: &InputBox) -> (usize, usize) {
        let DataCursor(row, col) = input.textarea.cursor();
        (row, col)
    }

    #[test]
    fn placeholder_moves_as_a_unit() {
        let mut input = InputBox::default();
        input.paste("ab");
        input.attach(image(100));
        assert_eq!(text(&input), "ab[image 1]");
        // Cursor after a placeholder: left jumps over the whole thing and lands on "["
        input.handle_key(key(KeyCode::Left));
        assert_eq!(cursor(&input), (0, 2));
        // Further left is an ordinary single cell
        input.handle_key(key(KeyCode::Left));
        assert_eq!(cursor(&input), (0, 1));
        // Right jumps from the start of a placeholder to after it
        input.handle_key(key(KeyCode::Right));
        input.handle_key(key(KeyCode::Right));
        assert_eq!(cursor(&input), (0, 11));
    }

    #[test]
    fn cursor_inside_a_placeholder() {
        let mut input = InputBox::default();
        input.attach(image(100));
        input.paste("x");
        assert_eq!(text(&input), "[image 1]x");
        // Cursor in the middle of a placeholder: right jumps after it, left before it
        input.textarea.move_cursor(CursorMove::Jump(0, 4));
        input.handle_key(key(KeyCode::Right));
        assert_eq!(cursor(&input), (0, 9));
        input.textarea.move_cursor(CursorMove::Jump(0, 4));
        input.handle_key(key(KeyCode::Left));
        assert_eq!(cursor(&input), (0, 0));
        // Backspace in the middle also deletes all of it
        input.textarea.move_cursor(CursorMove::Jump(0, 4));
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(text(&input), "x");
        assert_eq!(cursor(&input), (0, 0));
    }

    #[test]
    fn backspace_and_delete_remove_the_whole_placeholder() {
        let mut input = InputBox::default();
        input.paste("ab");
        input.attach(image(100));
        // Cursor at the end of a placeholder: one Backspace deletes all of it
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(text(&input), "ab");
        assert_eq!(cursor(&input), (0, 2));
        // Another Backspace is an ordinary single cell
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(text(&input), "a");

        // Delete: with the cursor at the start of a placeholder it deletes all of it, the cursor stays put
        let mut input = InputBox::default();
        input.attach(image(100));
        input.paste("x");
        // Left first jumps before x, then over the whole placeholder
        input.handle_key(key(KeyCode::Left));
        assert_eq!(cursor(&input), (0, 9));
        input.handle_key(key(KeyCode::Left));
        assert_eq!(cursor(&input), (0, 0));
        input.handle_key(key(KeyCode::Delete));
        assert_eq!(text(&input), "x");
        assert_eq!(cursor(&input), (0, 0));
    }

    #[test]
    fn delete_word_starting_in_a_placeholder() {
        let mut input = InputBox::default();
        input.paste("ab ");
        input.attach(image(100));
        // Ctrl+W: cursor at the end of a placeholder, one press deletes the whole placeholder and leaves the "ab " before it
        input.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(text(&input), "ab ");
        // Not on a placeholder: the usual word delete
        input.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(text(&input), "");
    }

    #[test]
    fn placeholder_is_colored() {
        let mut input = InputBox::default();
        input.paste("ab ");
        input.attach(image(100));
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        (&mut input).render(area, &mut buf);
        // Row 1 is the content row; text starts at column 2 (1 cell of border + 1 cell of padding)
        let line: String = (2..14).map(|x| buf[(x, 1)].symbol()).collect();
        assert_eq!(line, "ab [image 1]");
        // Normal text isn't coloured; the placeholder is in the accent colour from start to end
        assert_ne!(buf[(2, 1)].style().fg, Some(ACCENT));
        assert_eq!(buf[(5, 1)].style().fg, Some(ACCENT));
        assert_eq!(buf[(13, 1)].style().fg, Some(ACCENT));
    }

    #[test]
    fn attach_then_submit() {
        let mut input = InputBox::default();
        input.paste("look at this");
        // The placeholder goes in at the cursor, numbered from 1
        assert_eq!(input.attach(image(100)), 1);
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.text, "look at this");
        assert_eq!(submission.images.len(), 1);
        assert_eq!(submission.images[0].width, 100);
        // Cleared once sent
        assert!(input.handle_key(key(KeyCode::Enter)).is_none());
    }

    #[test]
    fn only_images_can_be_sent() {
        let mut input = InputBox::default();
        input.attach(image(100));
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.text, "");
        assert_eq!(submission.images.len(), 1);
    }

    #[test]
    fn placeholders_decide_images_and_order() {
        // The image referenced first comes first; deleted placeholders and made-up numbers don't count
        let submission = parse_submission(
            "see [image 2] and [image 1], and [image 9]".to_string(),
            vec![image(100), image(200)],
        );
        assert_eq!(submission.text, "see  and , and");
        let widths: Vec<_> = submission.images.iter().map(|i| i.width).collect();
        assert_eq!(widths, vec![200, 100]);

        // The same image can be referenced twice
        let twice = parse_submission("[image 1] [image 1]".to_string(), vec![image(100)]);
        assert_eq!(twice.images.len(), 2);
        assert_eq!(twice.text, "");

        // Placeholder deleted: the image is dropped with this send
        let dropped = parse_submission("never mind".to_string(), vec![image(100)]);
        assert!(dropped.images.is_empty());
        assert_eq!(dropped.text, "never mind");
    }

    #[test]
    fn restore_puts_everything_back() {
        let mut input = InputBox::default();
        input.paste("look");
        input.attach(image(100));
        input.attach(image(200));
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.images.len(), 2);

        // Sending failed (e.g. the current model can't see images): put it back, and sending again gives the same thing
        input.restore(submission);
        let again = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(again.text, "look");
        let widths: Vec<_> = again.images.iter().map(|i| i.width).collect();
        assert_eq!(widths, vec![100, 200]);
    }

    #[test]
    fn restore_goes_above_a_draft_and_keeps_its_images() {
        let mut input = InputBox::default();
        input.paste("draft ");
        input.attach(image(100));
        input.restore(Submission {
            text: "/review".into(),
            images: vec![image(200)],
        });
        assert_eq!(text(&input), "/review [image 2]\ndraft [image 1]");
        assert_eq!(cursor(&input), (0, 17));
        let sent = input.submit().unwrap();
        let widths: Vec<_> = sent.images.iter().map(|i| i.width).collect();
        assert_eq!(widths, vec![200, 100]);
    }

    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Up/Down the way App does it: the history first, the input box's own handling if the history didn't want it
    fn arrow(input: &mut InputBox, history: &[String], up: bool) {
        if !input.recall(up, history) {
            input.handle_key(key(if up { KeyCode::Up } else { KeyCode::Down }));
        }
    }

    #[test]
    fn up_and_down_go_through_history() {
        let history = entries(&["one", "two", "three"]);
        let mut input = InputBox::default();
        // Down in an empty box isn't history
        assert!(!input.recall(false, &history));
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "three");
        // The cursor goes to the end
        assert_eq!(cursor(&input), (0, 5));
        arrow(&mut input, &history, true);
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "one");
        // Nothing older: stays on the oldest
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "one");
        arrow(&mut input, &history, false);
        assert_eq!(text(&input), "two");
        arrow(&mut input, &history, false);
        assert_eq!(text(&input), "three");
        // Past the newest: back to an empty box
        arrow(&mut input, &history, false);
        assert_eq!(text(&input), "");
        assert!(!input.recall(false, &history));
        // An empty history leaves Up alone
        let mut input = InputBox::default();
        assert!(!input.recall(true, &[]));
    }

    #[test]
    fn multi_line_entries_move_the_cursor_first() {
        let history = entries(&["older", "a\nb\nc"]);
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "a\nb\nc");
        assert_eq!(cursor(&input), (2, 1));
        // Up moves within the entry until the first line, then goes to the older entry
        arrow(&mut input, &history, true);
        assert_eq!(cursor(&input).0, 1);
        arrow(&mut input, &history, true);
        assert_eq!(cursor(&input).0, 0);
        assert_eq!(text(&input), "a\nb\nc");
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "older");
        // Down to the multi-line one lands at its end (last line), so the next Down leaves it
        arrow(&mut input, &history, false);
        assert_eq!(cursor(&input), (2, 1));
        // From the first line, Down moves the cursor down instead
        input.textarea.move_cursor(CursorMove::Top);
        arrow(&mut input, &history, false);
        assert_eq!((text(&input).as_str(), cursor(&input).0), ("a\nb\nc", 1));
        arrow(&mut input, &history, false);
        arrow(&mut input, &history, false);
        assert_eq!(text(&input), "");
    }

    #[test]
    fn editing_ends_browsing() {
        let history = entries(&["one", "two"]);
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        input.handle_key(key(KeyCode::Char('!')));
        assert_eq!(text(&input), "two!");
        // Edited: Up and Down are ordinary cursor keys now
        assert!(!input.recall(true, &history));
        assert!(!input.recall(false, &history));
        assert_eq!(text(&input), "two!");
        // Pasting and attaching count as edits too
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        input.paste(" more");
        assert!(!input.recall(true, &history));
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        input.attach(image(100));
        assert!(!input.recall(true, &history));
        // Cleared by hand: Up starts again from the newest
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "one");
        input.handle_key(key(KeyCode::Backspace));
        input.handle_key(key(KeyCode::Backspace));
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(text(&input), "");
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "two");
    }

    #[test]
    fn the_command_line_is_the_first_line_while_the_cursor_is_on_it() {
        let mut input = InputBox::default();
        input.paste("/mo");
        assert_eq!(input.command_line(), Some("/mo"));
        // The cursor on a later line hides the first line
        input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        input.paste("more");
        assert_eq!(input.command_line(), None);
        input.textarea.move_cursor(CursorMove::Top);
        assert_eq!(input.command_line(), Some("/mo"));
        // A recalled entry isn't offered until it's edited
        let history = entries(&["/config"]);
        let mut input = InputBox::default();
        arrow(&mut input, &history, true);
        assert_eq!(input.command_line(), None);
        input.handle_key(key(KeyCode::Backspace));
        assert_eq!(input.command_line(), Some("/confi"));
    }

    #[test]
    fn recalled_text_sends_without_images() {
        let history = entries(&["look"]);
        let mut input = InputBox::default();
        // An image attached and its placeholder deleted again: the box is empty, the image is gone with the recall
        input.attach(image(100));
        input.handle_key(key(KeyCode::Backspace));
        arrow(&mut input, &history, true);
        let submission = input.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(submission.text, "look");
        assert!(submission.images.is_empty());
        // Sent: no longer browsing, Up from the empty box starts over
        arrow(&mut input, &history, true);
        assert_eq!(text(&input), "look");
    }

    #[test]
    fn ctrl_z_undoes_and_ctrl_underscore_however_the_terminal_names_it() {
        for name in ['z', '7', '_', '-', '/'] {
            let mut input = InputBox::default();
            input.paste("some words");
            input.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
            assert_eq!(text(&input), "some ");
            input.handle_key(KeyEvent::new(KeyCode::Char(name), KeyModifiers::CONTROL));
            assert_eq!(text(&input), "some words");
        }
    }

    #[test]
    fn a_word_with_an_at_begins_after_a_blank_and_ends_at_one() {
        // The cursor is at the "|"
        let word = |text: &str| {
            let mut input = InputBox::default();
            let (before, after) = text.split_once('|').unwrap();
            input.paste(&format!("{before}{after}"));
            let row = before.matches('\n').count() as u16;
            let column = before.rsplit('\n').next().unwrap().chars().count() as u16;
            input.textarea.move_cursor(CursorMove::Jump(row, column));
            let word = input.at_word();
            word.map(|word| (word.at(), word.text, word.cursor))
        };
        let is = |row, start, text: &str, cursor| Some(((row, start), text.to_string(), cursor));
        assert_eq!(word("@|"), is(0, 0, "", 0));
        assert_eq!(word("look at @src/u|"), is(0, 8, "src/u", 5));
        assert_eq!(word("a\n看 @s|rc and"), is(1, 2, "src", 1));
        assert_eq!(word("@\"my f| and"), is(0, 0, "my f", 4));
        assert_eq!(word("@\"my f|ile\" and"), is(0, 0, "my file", 4));
        for other in [
            "kui@host|",
            "|@src",
            "@src |",
            "(@src|",
            "@\"my file\" |",
            "a|",
        ] {
            assert_eq!(word(other), None, "{other}");
        }
    }

    #[test]
    fn a_word_gives_way_to_what_was_chosen() {
        let mut input = InputBox::default();
        input.paste("see @sr and go");
        input.textarea.move_cursor(CursorMove::Jump(0, 6));
        let word = input.at_word().unwrap();
        input.take_word(&word);
        input.insert_word("@src/ui.rs");
        assert_eq!(text(&input), "see @src/ui.rs and go");
        assert_eq!(cursor(&input), (0, 15));
        input.textarea.move_cursor(CursorMove::End);
        input.insert_word("@a");
        assert_eq!(text(&input), "see @src/ui.rs and go@a ");
    }

    #[test]
    fn a_text_in_place_of_another_keeps_its_images_and_can_be_undone() {
        let mut input = InputBox::default();
        input.paste("one ");
        input.attach(image(1));
        input.attach(image(2));
        input.replace("two\n[image 2]");
        assert_eq!(text(&input), "two\n[image 2]");
        assert_eq!(cursor(&input), (1, 9));
        while text(&input) != "one [image 1][image 2]" {
            assert!(input.textarea.undo());
        }
        input.replace("");
        assert!(input.is_empty());
        input.replace("only [image 2]");
        let sent = input.submit().unwrap();
        assert_eq!((sent.text.as_str(), sent.images.len()), ("only", 1));
        assert_eq!(sent.images[0].width, 2);
    }

    fn press(input: &mut InputBox, text: &str) {
        for c in text.chars() {
            input.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn an_exclamation_mark_typed_first_makes_a_command_line() {
        let mut input = InputBox::default();
        press(&mut input, "!ls !x");
        assert!(input.is_shell() && !input.is_empty());
        assert_eq!(text(&input), "ls !x");
        assert_eq!(input.shell_line().as_deref(), Some("ls !x"));
        // Nothing in it is for capy
        input.set_draft(Draft {
            text: "/bin/ls @src".into(),
            shell: true,
            cursor: (0, 12),
            ..Draft::default()
        });
        assert_eq!((input.first_line(), input.command_line()), (None, None));
        assert_eq!(input.at_word(), None);
        // Backspace at the start takes the "!" away, and only that
        input.textarea.move_cursor(CursorMove::Head);
        input.handle_key(key(KeyCode::Backspace));
        assert!(!input.is_shell());
        assert_eq!(text(&input), "/bin/ls @src");
        press(&mut input, "!");
        assert!(input.is_shell());

        // Elsewhere, and pasted, it is only a character
        for typed in [false, true] {
            let mut input = InputBox::default();
            match typed {
                true => press(&mut input, "wow!"),
                false => input.paste("!rm\nand more"),
            }
            assert!(!input.is_shell() && input.shell_line().is_none());
        }
        // An image is for the model
        let mut input = InputBox::default();
        input.attach(image(1));
        input.textarea.move_cursor(CursorMove::Head);
        press(&mut input, "!");
        assert_eq!(text(&input), "![image 1]");
    }

    #[test]
    fn a_command_comes_back_with_its_exclamation_mark() {
        let history = ["hello".to_string(), " !important".into(), "!ls -l".into()];
        let mut input = InputBox::default();
        assert!(input.recall(true, &history));
        assert_eq!((text(&input).as_str(), input.is_shell()), ("ls -l", true));
        assert!(input.recall(true, &history));
        assert_eq!(
            (text(&input).as_str(), input.is_shell()),
            (" !important", false)
        );
        assert!(input.recall(false, &history));
        assert!(input.is_shell());
        assert!(input.recall(false, &history));
        assert!(input.is_empty());
    }

    /// A message that wasn't sent goes above what is there, and nobody may run it
    #[test]
    fn a_message_that_comes_back_is_never_a_part_of_a_command() {
        let mut input = InputBox::default();
        press(&mut input, "!ls");
        input.restore(Submission {
            text: "fix it".into(),
            images: Vec::new(),
        });
        assert!(!input.is_shell());
        assert_eq!(text(&input), "fix it\n!ls");
    }

    #[test]
    fn a_command_line_looks_different() {
        let mut input = InputBox::default();
        let draw = |input: &mut InputBox| {
            let area = Rect::new(0, 0, 30, 5);
            let mut buf = Buffer::empty(area);
            input.render(area, &mut buf);
            let row: String = (0..30).map(|x| buf[(x, 1)].symbol()).collect();
            (row, buf[(0, 1)].fg, input.cursor_position(area).unwrap())
        };
        press(&mut input, "!");
        let (row, border, cursor) = draw(&mut input);
        assert_eq!(
            (row.as_str(), border),
            ("│ ! Run a command yourself,… │", ACCENT)
        );
        assert_eq!(cursor, Position::new(4, 1));
        press(&mut input, "ls");
        assert_eq!(draw(&mut input).0, "│ ! ls                       │");
        input.set_shell(false);
        assert_eq!(draw(&mut input).0, "│ ls                         │");
    }
}
