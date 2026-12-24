//! What stays on the terminal after the TUI is gone: how to go on with the thread.

use std::ffi::OsString;
use std::path::Path;

use ratatui::crossterm::style::{Color, Stylize};

use super::theme::ACCENT;
use crate::paths::Home;
use crate::thread::{ThreadId, ThreadStore};

#[derive(Debug, PartialEq, Eq)]
pub struct Goodbye {
    /// The last message didn't reach the thread
    pub unsent: bool,
    /// None: there is nothing to continue
    pub thread: Option<Continue>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Continue {
    /// What opens the thread again
    pub command: String,
    /// Its background process goes on with a reply or a task
    pub running: bool,
}

impl Goodbye {
    /// The lines, with an empty one above and below
    pub fn text(&self, styled: bool) -> String {
        let mut text = String::from("\n");
        if self.unsent {
            text.push_str("Your last message was not sent.\n");
        }
        if let Some(Continue { command, running }) = &self.thread {
            let label = if *running {
                text.push_str("This thread is still running in the background.\n");
                "To go back to it:"
            } else {
                "To continue this thread:"
            };
            if styled {
                let command = command.as_str().with(accent()).bold();
                text.push_str(&format!("{}  {command}\n", label.dim()));
            } else {
                text.push_str(&format!("{label}  {command}\n"));
            }
        }
        text.push('\n');
        text
    }
}

fn accent() -> Color {
    use ratatui::backend::IntoCrossterm;
    ACCENT.into_crossterm()
}

/// Whether to use colours. An empty NO_COLOR doesn't count (no-color.org)
pub fn styled(terminal: bool, no_color: Option<OsString>) -> bool {
    terminal && no_color.is_none_or(|value| value.is_empty())
}

/// The command that opens this very thread, from any directory of the same shell. None: capy couldn't open it.
/// `home`: the user's home directory
pub fn command(store: &ThreadStore, id: ThreadId, home: Option<&Path>) -> Option<String> {
    if !store.exists(id) || !store.meta(id)?.workspace_root.is_dir() {
        return None;
    }
    // Threads started in the same millisecond share their short id
    let name = match store.resolve(&id.short()) {
        Ok(_) => id.short(),
        Err(_) => id.to_string(),
    };
    let root = store.home().root();
    // CAPY_HOME may have been set for this one capy only (`CAPY_HOME=… capy`), which nothing here can tell
    let default = Home::resolve(None, home.map(Into::into));
    if default.is_some_and(|default| default.root() == root) {
        return Some(format!("capy -r {name}"));
    }
    let root = quoted(&root.to_string_lossy());
    Some(format!("CAPY_HOME={root} capy -r {name}"))
}

/// As one word of a shell command
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@".contains(c);
    if word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::SessionPrompt;
    use crate::thread::ThreadStarted;

    fn goodbye(unsent: bool, running: Option<bool>) -> Goodbye {
        let thread = running.map(|running| Continue {
            command: "capy -r 01a2a3e3c463".into(),
            running,
        });
        Goodbye { unsent, thread }
    }

    #[test]
    fn the_lines() {
        assert_eq!(
            goodbye(false, Some(false)).text(false),
            "\nTo continue this thread:  capy -r 01a2a3e3c463\n\n"
        );
        assert_eq!(
            goodbye(false, Some(true)).text(false),
            "\nThis thread is still running in the background.\nTo go back to it:  capy -r 01a2a3e3c463\n\n"
        );
        assert_eq!(
            goodbye(true, Some(false)).text(false),
            "\nYour last message was not sent.\nTo continue this thread:  capy -r 01a2a3e3c463\n\n"
        );
        assert_eq!(
            goodbye(true, None).text(false),
            "\nYour last message was not sent.\n\n"
        );
    }

    #[test]
    fn colours_only_where_they_are_wanted() {
        assert!(styled(true, None) && styled(true, Some("".into())));
        assert!(!styled(true, Some("1".into())) && !styled(false, None));
        let text = goodbye(false, Some(true)).text(true);
        assert!(text.contains("\x1b[2mTo go back to it:"), "{text:?}");
        // The sentence above has the terminal's own colour
        assert!(text.starts_with("\nThis thread is still"), "{text:?}");
        assert!(!goodbye(false, Some(true)).text(false).contains('\x1b'));
    }

    #[test]
    fn the_command_opens_exactly_this_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(Home::new(dir.path().join(".capy")));
        let prompt = SessionPrompt::capture_in(dir.path().to_path_buf()).unwrap();
        let start = |id: ThreadId| {
            let lock = store.lock(id).unwrap();
            store
                .create(&lock, ThreadStarted::new(id, &prompt, &[]))
                .unwrap();
        };
        let id: ThreadId = "0193a5b2-7c3d-7e4f-8a9b-0c1d2e3f4a5b".parse().unwrap();
        let home = Some(dir.path());
        assert_eq!(command(&store, id, home), None);
        start(id);
        let short = command(&store, id, home).unwrap();
        assert_eq!(short, "capy -r 0193a5b27c3d");

        // Another one of the same millisecond
        start("0193a5b2-7c3d-7000-8000-000000000000".parse().unwrap());
        assert_eq!(command(&store, id, home).unwrap(), format!("capy -r {id}"));

        // Not the default place
        for home in [None, Some(Path::new("/elsewhere"))] {
            let command = command(&store, id, home).unwrap();
            let root = quoted(&store.home().root().to_string_lossy());
            assert_eq!(command, format!("CAPY_HOME={root} capy -r {id}"));
        }

        std::fs::remove_dir_all(store.home().thread_dir(id)).unwrap();
        assert_eq!(command(&store, id, home), None);
    }

    #[test]
    fn a_thread_whose_directory_is_gone_is_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let store = ThreadStore::new(Home::new(dir.path().join(".capy")));
        let prompt = SessionPrompt::capture_in(work.clone()).unwrap();
        let id = ThreadId::new();
        let lock = store.lock(id).unwrap();
        store
            .create(&lock, ThreadStarted::new(id, &prompt, &[]))
            .unwrap();
        assert!(command(&store, id, None).is_some());
        std::fs::remove_dir(&work).unwrap();
        assert_eq!(command(&store, id, None), None);
    }

    #[test]
    fn a_path_is_one_word_for_the_shell() {
        assert_eq!(quoted("/tmp/capy-1.x"), "/tmp/capy-1.x");
        assert_eq!(quoted("/my home/$x"), "'/my home/$x'");
        assert_eq!(quoted("it's"), r"'it'\''s'");
        assert_eq!(quoted("~/a"), "'~/a'");
    }
}
