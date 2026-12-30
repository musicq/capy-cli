//! Ctrl+G: the message in the user's own editor (docs/design/production.md, section 10).
//!
//! The editor gets the terminal as a shell would give it, in capy's own process group. So whatever is pressed for all of
//! the group (Ctrl+C, Ctrl+Z) reaches capy too: the first is the editor's alone, and with the second both are suspended,
//! or the shell would wait for a capy that waits for its editor.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use ratatui::crossterm::event;
use rustix::process::{Pid, Signal, kill_process};
use rustix::stdio::stdin;
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use tokio::process::Command;

use super::toast::ToastKind;
use super::{App, screen};
use crate::signals;

/// How long an editor may take to end when capy has to
const PATIENCE: Duration = Duration::from_millis(500);

/// What happened while the editor runs
enum Happened {
    Ended(io::Result<ExitStatus>),
    Suspended,
    News,
    Signal,
}

impl App {
    /// Let the user write the message in their editor. The terminal has been given back. The thread goes on meanwhile
    pub(super) fn edit_message(&mut self) {
        let name = |name: &str| std::env::var(name).ok();
        let editor = editor(name);
        match self.in_editor(&editor, &self.input.draft().text) {
            Ok(Some(text)) => self.input.replace(&text),
            Ok(None) => {}
            Err(why) => {
                let text = format!("{why}. Your message is as it was");
                self.toast.show(ToastKind::Error, text);
            }
        }
    }

    /// What is in the file afterwards. None: capy has to end. The error is for the user
    fn in_editor(&mut self, editor: &str, text: &str) -> Result<Option<String>, String> {
        let file =
            Message::write(text).map_err(|e| format!("Couldn't write a file for it: {e}"))?;
        let Some(status) = self
            .run_editor(editor, &file.path())
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if let Some(why) = failure(editor, status) {
            return Err(why);
        }
        file.read().map(Some)
    }

    fn run_editor(&mut self, editor: &str, file: &Path) -> io::Result<Option<ExitStatus>> {
        // It may leave the terminal in any state when it crashes, and capy would take that for the usual one
        let settings = tcgetattr(stdin()).ok();
        // From here on a stop signal waits for this loop
        let mut stops = screen::stops(&self.runtime)?;
        let interrupts = signals::leave_interrupts();
        let started = {
            // spawn() needs to know its runtime
            let _inside = self.runtime.enter();
            // Through a shell, as git does it: the variable may have arguments (`code --wait`)
            let mut shell = Command::new("sh");
            shell.arg("-c").arg(script(editor));
            shell.arg("sh").arg(file);
            crate::start::alone(|| shell.spawn())
        };
        let mut child = started?;
        let ended = loop {
            let happened = self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = signals::wait() => Happened::Signal,
                    status = child.wait() => Happened::Ended(status),
                    _ = stops.recv() => Happened::Suspended,
                    () = self.client.changed() => Happened::News,
                }
            });
            match happened {
                Happened::Ended(status) => break status.map(Some),
                Happened::Suspended => screen::suspend(&self.runtime),
                // Nobody sees it yet. But it must not pile up
                Happened::News => drop(self.receive_events()),
                Happened::Signal => {
                    let pid = child.id().and_then(|id| Pid::from_raw(id.try_into().ok()?));
                    if let Some(pid) = pid {
                        let _ = kill_process(pid, Signal::TERM);
                    }
                    let ended = async { tokio::time::timeout(PATIENCE, child.wait()).await };
                    let _ = self.runtime.block_on(ended);
                    break Ok(None);
                }
            }
        };
        drop(interrupts);
        if let Some(settings) = settings {
            // With this, what was typed for the editor and not read by it is gone
            let _ = tcsetattr(stdin(), OptionalActions::Flush, &settings);
        }
        // And what capy had read already when the editor started. Without a terminal this would never end
        while !signals::came() && event::poll(Duration::ZERO).unwrap_or(false) {
            if event::read().is_err() {
                break;
            }
        }
        ended
    }
}

/// The user's editor, as a piece of a shell command
fn editor(variable: impl Fn(&str) -> Option<String>) -> String {
    let set = |name: &&str| variable(name).filter(|value| !value.trim().is_empty());
    let found = ["VISUAL", "EDITOR"].iter().find_map(set);
    found.unwrap_or_else(|| "vi".to_string())
}

/// What the shell runs. It becomes the editor (`env`, as there may be variables before the program), so that signals get
/// there. As its parent, Linux's shell would take a Ctrl+C in the editor for its own and end by it when the editor is
/// done, and what was written would be lost. In Vim one presses that often.
///
/// It has to stay when the variable is more than one command. Then it has at least something to do at Ctrl+C
fn script(editor: &str) -> String {
    match editor.contains([';', '&', '|', '(', '`', '\n']) {
        false => format!("exec env {editor} \"$1\""),
        true => format!("trap : INT; {editor} \"$1\""),
    }
}

/// Why what is in the file doesn't count. None: it does
fn failure(editor: &str, status: ExitStatus) -> Option<String> {
    match (status.code(), status.signal()) {
        (Some(0), _) => None,
        // The shell says it like this
        (Some(126 | 127), _) => Some(format!(
            "Couldn't start the editor `{editor}`. $VISUAL or $EDITOR says which one to use"
        )),
        (Some(code), _) => Some(format!("The editor ended with exit code {code}")),
        (None, signal) => Some(format!(
            "The editor was ended by signal {}",
            signal.unwrap_or_default()
        )),
    }
}

/// The file with the message, in a folder that only this user can look into. Both go when this is dropped, with
/// whatever else the editor left there
struct Message {
    dir: PathBuf,
}

impl Message {
    fn write(text: &str) -> io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("capy-{}", uuid::Uuid::now_v7()));
        // Fails if it's there already: then it could be somebody else's
        DirBuilder::new().mode(0o700).create(&dir)?;
        let message = Self { dir };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = options.open(message.path())?;
        file.write_all(text.as_bytes())?;
        // Editors expect one at the end
        if !text.is_empty() && !text.ends_with('\n') {
            file.write_all(b"\n")?;
        }
        Ok(message)
    }

    /// The name tells the editor how to colour it
    fn path(&self) -> PathBuf {
        self.dir.join("message.md")
    }

    /// Without the newline at the end that most editors add
    fn read(&self) -> Result<String, String> {
        let text = fs::read(self.path()).map_err(|e| format!("Couldn't read the file: {e}"))?;
        let text = String::from_utf8(text).map_err(|_| "The file isn't text any more")?;
        let text = text.replace("\r\n", "\n");
        Ok(text.strip_suffix('\n').unwrap_or(&text).to_string())
    }
}

impl Drop for Message {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn visual_comes_before_editor_and_an_empty_one_is_none() {
        let pick = |visual: Option<&str>, editor_: Option<&str>| {
            editor(|name| match name {
                "VISUAL" => visual.map(String::from),
                _ => editor_.map(String::from),
            })
        };
        assert_eq!(pick(Some("code --wait"), Some("nano")), "code --wait");
        assert_eq!(pick(Some(" "), Some("nano")), "nano");
        assert_eq!(pick(None, Some("")), "vi");
    }

    #[test]
    fn a_shell_runs_whatever_the_variable_has() {
        let file = Message::write("").unwrap();
        let run = |editor: &str| {
            let mut shell = std::process::Command::new("sh");
            shell.args(["-c", &script(editor), "sh"]).arg(file.path());
            let output = crate::start::alone(|| shell.output()).unwrap();
            (
                output.status.code(),
                String::from_utf8(output.stdout).unwrap(),
            )
        };
        let path = file.path().display().to_string();
        for (editor, said) in [
            ("printf '%s|' a 'b c'", format!("a|b c|{path}|")),
            ("WORD=x sh -c 'echo $WORD $0'", format!("x {path}\n")),
            ("cd / && echo", format!("{path}\n")),
            ("$(echo echo) -", format!("- {path}\n")),
        ] {
            assert_eq!(run(editor), (Some(0), said), "{editor}");
        }
        assert_eq!(run("no-such-editor -w").0, Some(127));
    }

    #[test]
    fn the_file_is_for_this_user_only_and_nothing_of_it_stays() {
        let file = Message::write("one\ntwo").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&file.dir), mode(&file.path())), (0o700, 0o600));
        assert_eq!(fs::read_to_string(file.path()).unwrap(), "one\ntwo\n");
        assert_eq!(file.read().unwrap(), "one\ntwo");
        // One is the editor's, more are the user's
        fs::write(file.path(), "one\r\n\n\n").unwrap();
        assert_eq!(file.read().unwrap(), "one\n\n");
        fs::write(file.path(), [0xff]).unwrap();
        assert!(file.read().is_err());
        fs::write(file.dir.join(".message.md.swp"), "").unwrap();
        let dir = file.dir.clone();
        drop(file);
        assert!(!dir.exists());
    }

    #[test]
    fn only_an_editor_that_ends_well_counts() {
        let status = ExitStatus::from_raw;
        assert_eq!(failure("vi", status(0)), None);
        assert_eq!(
            failure("vi", status(1 << 8)).unwrap(),
            "The editor ended with exit code 1"
        );
        assert!(
            failure("nope -w", status(127 << 8))
                .unwrap()
                .contains("`nope -w`")
        );
        assert_eq!(
            failure("vi", status(15)).unwrap(),
            "The editor was ended by signal 15"
        );
    }
}
