//! `/update`: restart the TUI into the staged version, in place (design section 6.2, steps 3 and 4).
//!
//! The old client writes what only it knows (the draft in the input box, the scroll position, which rows are open…)
//! to `run/ui-<pid>.json`, restores the terminal and `exec`s `<capy home>/current/capy attach <thread> --restore-ui
//! <file>`: same pid, same terminal. The new client opens the thread as `capy attach` does, puts the state back and
//! deletes the file.
//!
//! A thread in a background process doesn't notice, also in the middle of a turn. One that this process hosts would lose
//! its running turn, so then `/update` refuses until it is over. Between turns the journal is complete on disk, and
//! `exec` itself releases the thread's lock (it is closed on exec), so the session isn't closed first. That way a failed
//! `exec` comes back to a TUI that lost nothing.
//!
//! The command line and the file are an interface between versions: any older capy may restart into this one. (Before
//! phase 3 it was `-r <thread> --restore-ui <file>`, which still works)

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use semver::Version;
use serde::{Deserialize, Serialize};

use super::input::Draft;
use super::messages::{Role, View};
use super::toast::ToastKind;
use super::usage_meter::UsageView;
use super::user_command::WAIT_FOR_COMMAND;
use super::{App, Host};
use crate::attachment::Attachment;
use crate::paths::{self, Home};
use crate::session::{Command, ImageIn};
use crate::thread::ThreadId;
use crate::update::{self, Notice};

/// The state file's format. Raise it only for a change an older or newer reader would get wrong; new optional
/// fields don't need it
const FORMAT: u32 = 1;

/// `/update` during a turn that would stop with this process
pub const TURN_RUNNING: &str =
    "Update after this turn finishes: without a background process, restarting would stop it.";
pub const TASKS_RUNNING: &str =
    "A background task is still running, and restarting would stop it. Try again when it is done.";
/// The same with sub-agents among them
pub const AGENTS_RUNNING: &str =
    "Agents are still running, and restarting would stop them. Try again when they are done.";
/// `/update` during a turn of a thread that only its process knows: nobody could find it again
pub const NOT_SAVED: &str =
    "Update after this turn finishes: this conversation is not saved, so restarting would lose it.";

/// What the old client hands to the new one
#[derive(Debug, Serialize, Deserialize)]
pub struct UiState {
    format: u32,
    /// exec keeps the pid, so a file with another one is a leftover
    pid: u32,
    /// The version that wrote it. (Not "version": the updater keeps every version a `run/*.json` names there)
    from: String,
    /// The thread to go on with. None: a new one
    #[serde(default)]
    thread: Option<ThreadId>,
    /// There was a conversation, but it isn't on disk
    #[serde(default)]
    unsaved: bool,
    /// `provider/id` and effort in use, for a new thread. A saved thread knows its own
    #[serde(default)]
    model: Option<(String, Option<String>)>,
    #[serde(default)]
    draft: String,
    /// It is a command line, begun with `!`
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shell: bool,
    /// Row and column in characters
    #[serde(default)]
    cursor: (usize, usize),
    /// What the draft's [image N] stand for, in order
    #[serde(default)]
    images: Vec<ImageIn>,
    /// The input box's height if it was dragged, in text rows
    #[serde(default)]
    input_lines: Option<u16>,
    #[serde(default)]
    view: View,
    #[serde(default)]
    usage_view: UsageView,
}

/// A restart that was asked for: everything is written, the TUI only has to leave the terminal
pub struct Restart {
    version: Version,
    exe: PathBuf,
    args: Vec<OsString>,
    file: PathBuf,
}

/// Replace this process with the command. Returns only if that failed
pub fn exec(exe: &Path, args: &[OsString]) -> io::Error {
    let line = std::iter::once(exe.into()).chain(args.iter().cloned());
    // The next program would neither know of them nor wait for them
    let _stopped = crate::undo::git::stop_all();
    let result = crate::exec::arguments(line.collect()).and_then(|args| crate::exec::execv(&args));
    match result {
        Ok(never) => match never {},
        Err(e) => e,
    }
}

/// Read the state file named on the command line. The error says why it can't be used
pub fn read(file: &Path) -> anyhow::Result<UiState> {
    let bytes = std::fs::read(file)?;
    let state: UiState = serde_json::from_slice(&bytes).context("the file is damaged")?;
    if state.format != FORMAT {
        anyhow::bail!("it was written in format {}", state.format);
    }
    if state.pid != std::process::id() {
        anyhow::bail!("it was left by another capy process");
    }
    Ok(state)
}

/// The state was used (or can't be): delete the file, but only the one an update of this very process writes. The
/// path comes from the command line, and anything else there isn't ours
pub fn discard(file: &Path) {
    let ours = Home::from_env().map(|home| home.ui_state_file(std::process::id()));
    if ours.as_deref() == Some(file) {
        let _ = std::fs::remove_file(file);
    }
}

impl App {
    /// Why `/update` has to wait. With nothing staged it doesn't: it says so
    pub(super) fn cannot_update_yet(&self) -> Option<&'static str> {
        self.cannot_restart()
            .filter(|_| self.updates.staged().is_some())
    }

    /// Why this client can't restart now
    fn cannot_restart(&self) -> Option<&'static str> {
        if self.own_command.is_some() {
            return Some(WAIT_FOR_COMMAND);
        }
        // Only a background process keeps them while this one is replaced
        if matches!(self.host, Host::Embedded(_)) && self.leaving_stops_tasks() {
            let agents = self.tasks.iter().any(|task| task.agent.is_some());
            return Some(if agents {
                AGENTS_RUNNING
            } else {
                TASKS_RUNNING
            });
        }
        self.running.as_ref()?;
        match (&self.host, self.thread) {
            (Host::Embedded(_), _) => Some(TURN_RUNNING),
            (Host::Daemon(_), Some((_, true))) => None,
            (Host::Daemon(_), _) => Some(NOT_SAVED),
        }
    }

    /// `/update`, or a click on the update label: leave the TUI to restart into the staged version. A draft in the input
    /// box goes along
    pub(super) fn update_and_restart(&mut self) -> Result<(), String> {
        let Some(version) = self.updates.staged() else {
            return Err(self.updates.nothing_staged());
        };
        if let Some(why) = self.cannot_restart() {
            return Err(why.to_string());
        }
        let restart = self
            .prepare_restart(&version)
            .map_err(|e| format!("Couldn't restart into capy {version}: {e:#}"))?;
        self.restart = Some(restart);
        self.exit = true;
        Ok(())
    }

    /// Everything that can fail while the TUI is still up: does the new version start, can the state be written
    fn prepare_restart(&self, version: &Version) -> anyhow::Result<Restart> {
        let ctx = self.updates.context().context("no capy home")?;
        let exe = update::preflight(ctx, version)?;
        let home = Home::new(&ctx.home);
        let file = home.ui_state_file(std::process::id());
        let state = self.ui_state();
        home.ensure_private_dir(&home.run_dir())
            .and_then(|()| paths::write_private_atomic(&file, &serde_json::to_vec(&state)?))
            .context("the state of the input box couldn't be saved")?;
        let mut args: Vec<OsString> = Vec::new();
        if let Some(id) = state.thread {
            args.extend(["attach".into(), id.to_string().into()]);
        }
        args.extend(["--restore-ui".into(), file.clone().into()]);
        Ok(Restart {
            version: version.clone(),
            exe,
            args,
            file,
        })
    }

    fn ui_state(&self) -> UiState {
        // The command list isn't open after the restart: only what was in the box before its "/" goes along
        let draft = match self.filtering() {
            true => self.input.draft_behind_filter(),
            false => self.input.draft(),
        };
        let thread = self.thread.filter(|(_, saved)| *saved).map(|(id, _)| id);
        UiState {
            format: FORMAT,
            pid: std::process::id(),
            from: update::running_version().to_string(),
            thread,
            unsaved: thread.is_none() && self.thread.is_some(),
            model: thread
                .is_none()
                .then(|| (self.model.name(), self.model.effort.map(str::to_string))),
            draft: draft.text,
            shell: draft.shell,
            cursor: draft.cursor,
            images: draft.images.iter().map(Attachment::to_wire).collect(),
            input_lines: draft.lines,
            view: self.messages.view(),
            usage_view: self.usage_meter.view,
        }
    }

    /// Put back what the version before the restart left. The thread is already on screen
    pub(super) fn restore_ui(&mut self, state: UiState) {
        self.splash.skip();
        // An image of a kind this version doesn't take would shift the numbers of the ones after it, so then
        // none come back; their placeholders in the text are dropped when it is sent
        let images: Option<Vec<Attachment>> = state
            .images
            .into_iter()
            .map(Attachment::from_wire)
            .collect();
        self.input.set_draft(Draft {
            text: state.draft,
            shell: state.shell,
            cursor: state.cursor,
            images: images.unwrap_or_default(),
            lines: state.input_lines,
        });
        self.usage_meter.view = state.usage_view;
        match (state.thread, self.thread) {
            // Rows and lines are counted in the thread, so they mean nothing in another one
            (Some(old), Some((now, _))) if old == now => self.messages.restore_view(&state.view),
            (None, None) => {
                if let Some((model, effort)) = state.model
                    && (model != self.model.name() || effort.as_deref() != self.model.effort)
                {
                    // No longer configured: the startup model it is
                    let _ = self.request(Command::SetModel {
                        model,
                        effort,
                        save: false,
                    });
                }
            }
            _ => {}
        }
        if state.unsaved {
            self.messages.push_local(
                Role::Assistant,
                "The conversation before the update wasn't saved, so this is a new thread"
                    .to_string(),
            );
        }
        let now = update::running_version().to_string();
        if state.from != now {
            self.toast
                .show(ToastKind::Success, format!("Updated to capy {now}"));
        }
    }

    /// Whether the TUI ended to restart rather than to quit
    pub(super) fn is_restarting(&self) -> bool {
        self.restart.is_some()
    }

    /// The terminal is restored: become the new version. `exec` returns only if that failed; then the App is ready
    /// to run again, with the error on screen
    pub(super) fn restart(&mut self, exec: impl FnOnce(&Path, &[OsString]) -> io::Error) {
        let Some(restart) = self.restart.take() else {
            return;
        };
        // They are this process's children, and the new version starts its own. A daemon keeps its servers
        let own_servers = matches!(self.host, Host::Embedded(_));
        if own_servers {
            self.runtime.block_on(crate::mcp::shutdown());
        }
        let error = exec(&restart.exe, &restart.args);
        let _ = std::fs::remove_file(&restart.file);
        if own_servers {
            crate::mcp::restart(self.runtime.handle());
        }
        self.exit = false;
        self.splash.skip();
        self.toast.show(
            ToastKind::Error,
            format!("Couldn't restart into capy {}: {error}", restart.version),
        );
    }

    /// Show the update watcher's news: the label (drawn from `updates`), a toast once, and for an install capy
    /// doesn't update itself a line that stays. Returns whether anything changed
    pub(super) fn receive_updates(&mut self) -> bool {
        let (mut changed, tell) = self.updates.receive();
        match tell {
            Some(Notice::Staged(version)) => {
                let how = format!("“↑ {version}” or type /update");
                let text = if self.cannot_restart().is_some() {
                    format!("capy {version} is ready. After this turn, click {how}.")
                } else {
                    format!("capy {version} is ready. Click {how}.")
                };
                self.toast.show(ToastKind::Success, text);
            }
            Some(Notice::Hint(text)) => {
                self.toast.show(ToastKind::Success, text.clone());
                self.update_hint = Some(text);
            }
            None => {}
        }
        // Not into the middle of a turn: a line between two tool calls would split their run
        if self.running.is_none()
            && let Some(text) = self.update_hint.take()
        {
            self.messages
                .push_local(Role::Assistant, format!("↑ {text}"));
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
#[path = "restart_tests.rs"]
mod tests;
