//! `!` in the input box: a command of the user's own (docs/design/production.md, section 10).
//!
//! It runs here, in the user's terminal's environment and outside the sandbox. The session only gets the result, for the
//! thread and the model. Its row in the message area is there from the start; the session's event about it finds that
//! row by the command's id, and other windows make theirs from the event.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::messages::MessageList;
use super::tasks::clock;
use super::toast::ToastKind;
use super::{App, Sent};
use crate::sandbox::notes;
use crate::session::{Command, MAX_OUTPUT_CHARS, UserCommand};
use crate::shell::{Exit, Shell};

/// How often its output is looked at while it runs
const LOOK: Duration = Duration::from_millis(100);
/// When capy quits: longer than a command gets to stop by itself, and then to be killed
const LAST: Duration = Duration::from_secs(3);

const WAIT_FOR_REPLY: &str = "Wait for the reply, or press Esc to stop it. Then run the command";
pub(super) const WAIT_FOR_COMMAND: &str = "Wait for the command, or press Esc to stop it";
const OLD_CANT_RUN: &str = "This thread's background process is an older capy that can't take in a command. It switches \
                            to this version when it is idle";
const BY_THE_USER: &str = "was stopped by the user";

/// The one that runs
pub(super) struct Running {
    id: String,
    command: String,
    shell: Arc<Shell>,
    since: Instant,
    exit: oneshot::Receiver<Exit>,
    /// The seconds and the characters that its row shows
    shown: (u64, u64),
    stopped: bool,
}

/// `! cargo test`, as the first line of its row
fn title(command: &str) -> String {
    let first = command.lines().next().unwrap_or_default();
    let more = if first.len() < command.len() {
        " …"
    } else {
        ""
    };
    format!("! {first}{more}")
}

/// What the row says once it is over
fn state(command: &UserCommand) -> String {
    let lines = match command.output.trim_end().lines().count() {
        0 => "no output".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    };
    match (&command.ended, command.exit_code) {
        (Some(ended), _) => {
            let ended = ended.strip_prefix("was ").unwrap_or(ended);
            format!("✗ {} · {lines}", ended.replace('\n', " "))
        }
        (None, Some(0) | None) => lines,
        (None, Some(code)) => format!("✗ exit code {code} · {lines}"),
    }
}

/// Show one that is over, in its row if it has one
pub(super) fn show(messages: &mut MessageList, command: &UserCommand) {
    let text = format!("{}\n{}", title(&command.command), state(command));
    let output = command.output.clone();
    messages.set_command(&command.id, text, output, true);
}

impl App {
    /// Enter in the command line. The line stays when it can't run now
    pub(super) fn run_command_line(&mut self) {
        let Some(command) = self.input.shell_line() else {
            return;
        };
        let why = match () {
            () if !self.can("command") => Some(OLD_CANT_RUN),
            () if self.running.is_some() => Some(WAIT_FOR_REPLY),
            () if self.own_command.is_some() => Some(WAIT_FOR_COMMAND),
            () if self.sending() => Some(super::STILL_SENDING),
            () => None,
        };
        if let Some(why) = why {
            return self.toast.show(ToastKind::Error, why);
        }
        if let Err(e) = self.start_command(command.clone()) {
            return self.toast.show(ToastKind::Error, format!("{e:#}"));
        }
        // With its `!`, so that it comes back as a command
        self.inputs.record(&format!("!{command}"));
        self.input.clear();
    }

    fn start_command(&mut self, command: String) -> anyhow::Result<()> {
        // Reading its output needs to know the runtime
        let _inside = self.runtime.enter();
        let root = &self.client.snapshot.workspace_root;
        let (shell, pipe) = Shell::spawn(&command, root)?;
        let (over, exit) = oneshot::channel();
        let (runs, news) = (shell.clone(), self.news.clone());
        tokio::spawn(async move {
            let _ = over.send(runs.run(pipe).await);
            news.notify_one();
        });
        let id = uuid::Uuid::now_v7().to_string();
        let text = format!("{}\n{}", title(&command), clock(0));
        self.messages.set_command(&id, text, String::new(), false);
        self.own_command = Some(Running {
            id,
            command,
            shell,
            since: Instant::now(),
            exit,
            shown: (0, 0),
            stopped: false,
        });
        Ok(())
    }

    /// Esc or Ctrl+C. The second time it is killed
    pub(super) fn stop_command(&mut self) {
        let Some(running) = &mut self.own_command else {
            return;
        };
        let _inside = self.runtime.enter();
        match std::mem::replace(&mut running.stopped, true) {
            false => running.shell.stop_gently(),
            true => running.shell.stop(),
        };
    }

    /// Bring its row up to date. Returns whether anything changed
    pub(super) fn update_command(&mut self) -> bool {
        let Some(running) = &mut self.own_command else {
            return false;
        };
        if let Ok(exit) = running.exit.try_recv() {
            self.command_ended(exit);
            return true;
        }
        let output = running.shell.output();
        let elapsed = running.since.elapsed();
        let now = (elapsed.as_secs(), output.chars());
        if std::mem::replace(&mut running.shown, now) == now {
            return false;
        }
        let time = clock(elapsed.as_millis() as u64);
        let text = format!("{}\n{time}", title(&running.command));
        let output = output.text(MAX_OUTPUT_CHARS);
        self.messages.set_command(&running.id, text, output, false);
        true
    }

    /// When to look again
    pub(super) fn next_command_look(&self) -> Option<Duration> {
        self.own_command.as_ref().map(|_| LOOK)
    }

    pub(super) fn command_seconds(&self) -> Option<u64> {
        let running = self.own_command.as_ref()?;
        Some(running.since.elapsed().as_secs())
    }

    /// It is over: into the thread with it
    fn command_ended(&mut self, exit: Exit) {
        let Some(running) = self.own_command.take() else {
            return;
        };
        let output = running.shell.output().text(MAX_OUTPUT_CHARS);
        let said = running.shell.notes(&output, exit);
        let add = |text: String, note: &String| notes::added(text, note);
        let output = said.iter().fold(output, add);
        let (exit_code, ended) = match exit {
            _ if running.stopped => (None, Some(BY_THE_USER)),
            Exit::Code(code) => (Some(code), None),
            Exit::Signal => (None, Some("was ended by a signal")),
            Exit::Terminal => (
                None,
                Some("was stopped, as it wanted to use the terminal, which only capy can here"),
            ),
        };
        let command = UserCommand {
            id: running.id,
            command: running.command,
            output,
            exit_code,
            ended: ended.map(str::to_string),
        };
        show(&mut self.messages, &command);
        self.deliver(&Command::UserRan(command), Sent::UserRan);
    }

    /// capy quits: stop it, and keep what it printed until then
    pub(super) fn leave_command(&mut self) {
        self.stop_command();
        let Some(running) = &mut self.own_command else {
            return;
        };
        let exit = async { tokio::time::timeout(LAST, &mut running.exit).await };
        if let Ok(Ok(exit)) = self.runtime.block_on(exit) {
            self.command_ended(exit);
        }
    }
}

#[cfg(test)]
#[path = "user_command_tests.rs"]
mod tests;
