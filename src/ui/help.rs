//! `/help`: the keys, the commands, and what a message can begin with

use super::App;
use super::commands;
use super::palette::{Page, TextPage};

/// Every key that is worth knowing, with what it does. The README has the same table (a test compares them)
const KEYS: &[(&str, &str)] = &[
    ("Enter", "Send. During a reply the message goes into it"),
    ("Tab", "During a reply: send the message after it"),
    ("Shift+Enter, Ctrl+J", "New line. Alt+Enter too"),
    ("Esc", "Stop the reply, or your own command"),
    ("Ctrl+C", "Quit. While your own command runs: stop it"),
    ("↑ ↓", "What you sent before, when the box is empty"),
    (
        "PgUp PgDn",
        "Scroll the conversation, as the mouse wheel does",
    ),
    ("Ctrl+G", "Write the message in your editor"),
    ("Ctrl+V", "Attach the image in the clipboard"),
    ("Ctrl+Z, Ctrl+R", "Undo and redo what you typed"),
    ("Ctrl+A, Ctrl+E", "To the start or the end of the line"),
    ("Ctrl+W", "Delete a word"),
    (
        "Ctrl+U, Ctrl+K",
        "Delete to the start or the end of the line",
    ),
];

/// What the first character can do
const FIRST: &[(&str, &str)] = &[
    ("/", "Commands and your skills"),
    ("@", "A file of the project, anywhere in the message"),
    (
        "!",
        "Run a command yourself, outside the sandbox. The model sees it with your next message",
    ),
];

fn table<'a>(heads: [&str; 2], rows: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut text = format!("| {} | {} |\n| --- | --- |\n", heads[0], heads[1]);
    for (name, what) in rows {
        text += &format!("| `{name}` | {what} |\n");
    }
    text
}

fn keys() -> String {
    table(["Key", "What it does"], KEYS.iter().copied())
}

fn page() -> String {
    let commands = table(["Command", "What it does"], commands::listed());
    let first = table(["Type", "For"], FIRST.iter().copied());
    format!("{}\n{commands}\n{first}", keys())
}

impl App {
    pub(super) fn open_help(&mut self) {
        self.open_page(Page::Text(TextPage::new("Help", page())));
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::super::tests::*;
    use super::*;

    #[test]
    fn the_readme_has_the_same_keys() {
        let readme = include_str!("../../README.md");
        assert!(readme.contains(&keys()), "README.md needs:\n{}", keys());
    }

    #[test]
    fn it_opens_during_a_reply_and_has_every_command() {
        let mut app = App::new().unwrap();
        let _tx = start_turn(&mut app);
        typed(&mut app, "/help");
        key(&mut app, KeyCode::Enter);
        for width in [100, 60] {
            let shown = screen(&mut app, width, 90).join("\n");
            for text in ["Help", "Ctrl+G", "/undo", "/help", "outside the"] {
                assert!(shown.contains(text), "{text}:\n{shown}");
            }
            assert!(!shown.contains("/md"));
        }
        key(&mut app, KeyCode::Esc);
        assert!(app.page.is_none() && app.running.is_some());
        app.input.clear();
        // Nothing is bound to a question mark
        key(&mut app, KeyCode::Char('?'));
        assert!(app.page.is_none());
        assert_eq!(app.input.draft().text, "?");
    }

    /// The keys of the input box that its own tests don't press
    #[test]
    fn the_keys_for_the_line_do_what_the_page_says() {
        let mut app = App::new().unwrap();
        typed(&mut app, "one two three");
        let mut after = |keys: &str| {
            for c in keys.chars() {
                app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
            }
            let draft = app.input.draft();
            (draft.text, draft.cursor.1)
        };
        assert_eq!(after("w"), ("one two ".into(), 8));
        assert_eq!(after("z"), ("one two three".into(), 13));
        assert_eq!(after("r"), ("one two ".into(), 8));
        assert_eq!(after("a"), ("one two ".into(), 0));
        assert_eq!(after("e"), ("one two ".into(), 8));
        assert_eq!(after("ak"), (String::new(), 0));
        assert_eq!(after("zeu"), (String::new(), 0));
    }
}
