//! The session's part in the sandbox (sandbox.rs, docs/design/sandbox.md): only the user opens something, with `/allow`. What is open in a thread is in its journal, so it is open again after a
//! resume. The model hears of what the user opens or closes meanwhile with its next request.

use super::{ApprovalPolicy, CommandError, CommandResult, ErrorCode, Event, Response, Session};
use crate::llm::UserContent;
use crate::sandbox::{Ask, Opening, State, Until, What};
use crate::thread::journal::UserMessage;
use crate::thread::{Record, RecordBody};

const NEW: &str = "New: commands now stay inside this project. /sandbox shows what is open";
const NO_PROJECT: &str = "No project here, so your files are closed. Start capy in a project folder, or open one with \
                          /allow";

/// What the session keeps besides the sandbox itself
#[derive(Default)]
pub(super) struct Access {
    /// What the model hasn't heard of yet
    pub news: Vec<String>,
    /// An older capy wrote this thread, and the user hasn't been told what is new
    pub is_new: bool,
}

/// What the user opens for one turn, or switches off: `capy -p --allow`
pub(super) fn whom(policy: ApprovalPolicy) -> Ask {
    match policy {
        ApprovalPolicy::Ask => Ask::User,
        _ => Ask::Nobody,
    }
}

fn refuse(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::InvalidParams, message)
}

/// `for reading until this reply ends`
fn how(opening: &Opening) -> String {
    let until = opening.until.words();
    match (opening.what.starts_with('/'), opening.write) {
        (false, _) => until.to_string(),
        (true, false) => format!("for reading {until}"),
        (true, true) => format!("for reading and writing {until}"),
    }
}

impl Session {
    /// Fold in a record of a thread that is opened again
    pub(super) fn restore_access(&mut self, record: &Record) {
        match &record.body {
            RecordBody::Access { opening, closed } if opening.until == Until::Thread => {
                match closed {
                    true => drop(self.sandbox.close(opening)),
                    false => self.sandbox.restore(opening.clone()),
                }
            }
            RecordBody::Sandbox { on } => {
                self.access.is_new = false;
                if on.is_some() {
                    self.sandbox.set(*on);
                }
            }
            _ => {}
        }
    }

    /// What the user should know when the thread is opened
    pub(super) fn sandbox_warnings(&self) -> Vec<String> {
        let Some(info) = self.sandbox.info().filter(|_| self.child.is_none()) else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        if let Some(problem) = info.problem {
            warnings.push(format!(
                "⚠ {problem}. It opens nothing until it is repaired"
            ));
        }
        match info.state {
            State::On if self.access.is_new => warnings.push(NEW.to_string()),
            State::On if info.project.is_none() => warnings.push(NO_PROJECT.to_string()),
            State::Unavailable if self.sandbox.is_inside_another() => {
                warnings.push("No sandbox of its own: capy already runs inside one".to_string());
            }
            State::Unavailable if cfg!(target_os = "macos") => {
                let reason = info.reason.unwrap_or_default();
                warnings.push(format!(
                    "⚠ No sandbox: {reason}. Commands can reach all your files"
                ));
            }
            _ => {}
        }
        warnings
    }

    /// The thread has a journal from here on: what was opened before that belongs into it
    pub(super) fn record_openings(&mut self) {
        let Some(info) = self.sandbox.info().filter(|_| self.child.is_none()) else {
            return;
        };
        if let Some(on) = self.sandbox.set_in_thread() {
            self.record(RecordBody::Sandbox { on: Some(on) });
        }
        // The model can't know of these otherwise. Those of this thread are in the news already
        let lasting = info.open.iter().filter(|o| o.until > Until::Thread);
        let lasting: Vec<String> = lasting.map(|o| self.named(o)).collect();
        if !lasting.is_empty() && self.sandbox.has_rules() {
            let news = format!("Open to you besides this project: {}.", lasting.join(", "));
            self.access.news.insert(0, news);
        }
        for opening in info.open {
            if opening.until == Until::Thread {
                let closed = false;
                self.record(RecordBody::Access { opening, closed });
            }
        }
    }

    pub(super) fn open_in_thread(&self) -> Vec<Opening> {
        let open = self
            .sandbox
            .info()
            .map(|info| info.open)
            .unwrap_or_default();
        let in_thread = open.into_iter().filter(|o| o.until == Until::Thread);
        in_thread.collect()
    }

    /// `~/code/shared (write)`
    fn named(&self, opening: &Opening) -> String {
        let shown = self.sandbox.show_text(&opening.what);
        match opening.write {
            true => format!("{shown} (write)"),
            false => shown,
        }
    }

    /// A turn starts: an old thread's user has seen the notice
    pub(super) fn sandbox_seen(&mut self) {
        if std::mem::take(&mut self.access.is_new) && self.sandbox.info().is_some() {
            self.record(RecordBody::Sandbox { on: None });
        }
    }

    pub(super) fn sandbox_changed(&mut self) {
        if let Some(sandbox) = self.sandbox.info() {
            self.emit(Event::SandboxChanged { sandbox });
        }
    }

    /// The turn is over, and with it what was open for it. A sub-agent shares its thread's
    pub(super) fn access_ended(&mut self) {
        if self.child.is_none() && self.sandbox.end_turn() {
            self.sandbox_changed();
        }
    }

    /// What the model should hear before it goes on
    pub(super) fn take_news(&mut self) -> Option<String> {
        let news = std::mem::take(&mut self.access.news);
        let text = "[This message is from capy, not from the user]";
        (!news.is_empty()).then(|| format!("{text}\n\n{}", news.join("\n")))
    }

    /// The same during a turn, as a message of its own
    pub(super) fn tell_access(&mut self) {
        let shown = self.access.news.join("\n");
        if let Some(text) = self.take_news() {
            let message = UserMessage {
                turn: self.turns,
                client_msg_id: None,
                shown,
                content: Vec::new(),
                waiting: None,
                tasks: Vec::new(),
                from_capy: true,
            };
            self.add_message(message, vec![UserContent::Text(text)]);
        }
    }

    fn opened(&mut self, opening: &Opening) {
        if opening.until == Until::Thread && self.thread.journal.is_some() {
            let opening = opening.clone();
            let closed = false;
            self.record(RecordBody::Access { opening, closed });
        }
        self.sandbox_changed();
    }

    pub(super) fn allow(
        &mut self,
        what: &str,
        write: bool,
        until: Until,
        sure: bool,
    ) -> CommandResult {
        self.needs_sandbox()?;
        let what = self.sandbox.parse(what).map_err(refuse)?;
        let shown = self.sandbox.show(&what);
        self.sandbox.may_open(&what, write).map_err(refuse)?;
        match &what {
            What::Path(path) if path.symlink_metadata().is_err() && !write => {
                return Err(refuse(format!("There is no {shown}")));
            }
            What::Variable(name) if std::env::var_os(name).is_none() => {
                return Err(refuse(format!(
                    "{shown} isn't set in the environment that capy was started in"
                )));
            }
            _ => {}
        }
        if self.sandbox.is_whole_home(&what) && !sure {
            return Err(CommandError::new(
                ErrorCode::Unsure,
                format!(
                    "That opens all your files but keys. Send /allow {shown} once more to do it"
                ),
            ));
        }
        // The page would show it as closed for longer than it is
        let opening = self.sandbox.open(&what, write, until).map_err(refuse)?;
        self.opened(&opening);
        let news = format!("The user opened {shown} {}.", how(&opening));
        self.access.news.push(news);
        self.sandbox_reply(Some(opening))
    }

    pub(super) fn close_access(&mut self, what: String, until: Until) -> CommandResult {
        let open = self
            .sandbox
            .info()
            .map(|info| info.open)
            .unwrap_or_default();
        let opening = open
            .into_iter()
            .find(|o| o.what == what && o.until == until);
        let opening =
            opening.ok_or_else(|| CommandError::new(ErrorCode::Stale, "it isn't open any more"))?;
        self.sandbox.close(&opening).map_err(refuse)?;
        let shown = self.sandbox.show_text(&opening.what);
        if until == Until::Thread && self.thread.journal.is_some() {
            let closed = true;
            self.record(RecordBody::Access { opening, closed });
        }
        self.access
            .news
            .push(format!("The user closed {shown} again."));
        self.sandbox_changed();
        self.sandbox_reply(None)
    }

    pub(super) fn switch_sandbox(&mut self, on: bool) -> CommandResult {
        self.needs_sandbox()?;
        if self.sandbox.has_rules() != on {
            self.sandbox.set(Some(on));
            if self.thread.journal.is_some() {
                self.record(RecordBody::Sandbox { on: Some(on) });
            }
            self.access.news.push(match on {
                true => "The user switched the sandbox on again: what is outside this project is closed to you.",
                false => "The user switched the sandbox off in this thread: nothing is closed to you now.",
            }.to_string());
            self.sandbox_changed();
        }
        self.sandbox_reply(None)
    }

    /// Where the system has none, nothing is closed and there is nothing to open
    fn needs_sandbox(&self) -> Result<(), CommandError> {
        let info = self.sandbox.info();
        let reason = match &info {
            None => "it was started without one",
            Some(info) if info.state != State::Unavailable => return Ok(()),
            Some(_) if self.sandbox.has_rules() => return Ok(()),
            Some(info) => info.reason.as_deref().unwrap_or_default(),
        };
        Err(refuse(format!(
            "No sandbox here: {reason}. Nothing is closed"
        )))
    }

    pub(super) fn sandbox_reply(&self, opened: Option<Opening>) -> CommandResult {
        let sandbox = self.sandbox.info();
        let sandbox = sandbox.ok_or_else(|| refuse("No sandbox here"))?;
        Ok(Response::Sandbox {
            sandbox,
            opened: opened.map(|opening| Opening {
                what: self.sandbox.show_text(&opening.what),
                ..opening
            }),
            mcp: crate::mcp::servers().len(),
        })
    }

    /// What `capy -p` opens for the turn that is about to start
    pub(super) fn open_for_turn(
        &mut self,
        openings: &[Opening],
        no_sandbox: bool,
    ) -> Result<(), CommandError> {
        if self.sandbox.info().is_none() {
            return Ok(());
        }
        let mut all = Vec::new();
        for opening in openings {
            let what = self.sandbox.parse(&opening.what).map_err(refuse)?;
            self.sandbox
                .may_open(&what, opening.write)
                .map_err(refuse)?;
            all.push((what, opening.write));
        }
        if no_sandbox {
            self.sandbox.set_off_once();
        }
        for (what, write) in all {
            self.sandbox
                .open(&what, write, Until::Once)
                .map_err(refuse)?;
        }
        if !openings.is_empty() || no_sandbox {
            self.sandbox_changed();
        }
        Ok(())
    }

    /// For the checkpoint of a compaction, and nothing if there is nothing to say
    pub(super) fn open_so_far(&self) -> Vec<String> {
        let info = self.sandbox.info().filter(|_| self.sandbox.has_rules());
        let open = info.map(|info| info.open).unwrap_or_default();
        open.iter().map(|opening| self.named(opening)).collect()
    }
}
