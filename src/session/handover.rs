//! The session's part in a daemon upgrade (daemon/upgrade.rs, docs/design/daemon.md, section 5.5).
//!
//! The next image rebuilds the thread from its journal. Before that this session has to hold still: [`Freeze`] finds
//! it idle, syncs the journal, sends the clients away with `closing {reason: "upgrade"}` and refuses whatever would
//! change something from then on. All of that happens in one step of the session, so a message is either taken before
//! it (then there is a turn, and no upgrade now) or refused. The few things the journal doesn't hold go along in
//! [`Carry`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use super::{
    ClosingReason, Command, CommandError, Envelope, ErrorCode, Event, Handle, Inbox, Level,
    Session, Show,
};
use crate::sandbox::Opening;

/// What the next image can't read from the journal. It goes through a file that another version of capy reads: only
/// add fields
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Carry {
    /// The model in use, `provider/id`. Only a thread without a message needs it: others have it in the journal
    pub model: Option<String>,
    /// The effort chosen for each model, by `provider/id`
    pub efforts: BTreeMap<String, String>,
    /// The last approval id given out, so a late answer to an old approval never fits a new one
    pub last_approval: u64,
    /// The sandbox was switched in this thread, and what is open in it. Also only for a thread without a message
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<Opening>,
    /// What the model hasn't heard of the sandbox yet
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub news: Vec<String>,
    /// What the clients that come back should hear
    #[serde(skip)]
    pub announce: Option<Announce>,
}

/// The answer to a request to freeze
#[derive(Debug, PartialEq)]
pub enum Freeze {
    /// The session holds still until it is thawed or the process is replaced
    Frozen {
        carry: Carry,
        /// How many clients with a screen were sent away
        clients: usize,
    },
    /// A turn or a background task runs, or the session is ending: another time
    Busy,
    /// The conversation is only in this process's memory (`[threads] persist = false`, or its journal couldn't be
    /// written), so it would be lost
    InMemory,
    /// The journal couldn't be synced
    Failed(String),
}

/// A notice for the clients that were attached before the switch: the first `clients` that attach get it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    pub clients: usize,
    pub level: Level,
    pub text: String,
}

impl Handle {
    /// Make the session hold still so that the process can be replaced
    pub async fn freeze(&self) -> Freeze {
        let (reply, answer) = oneshot::channel();
        if self.send(Inbox::Freeze(reply)).is_err() {
            return Freeze::Busy;
        }
        answer.await.unwrap_or(Freeze::Busy)
    }

    /// The process wasn't replaced: go on. `problem` is for the clients that were sent away
    pub fn thaw(&self, problem: Option<Announce>) {
        let _ = self.send(Inbox::Thaw(problem));
    }

    /// Show every client a toast
    pub fn notify(&self, level: Level, text: String) {
        let _ = self.send(Inbox::Notice { level, text });
    }
}

pub(super) fn notice(level: Level, text: String) -> Event {
    Event::Notice {
        level,
        show: Show::Toast,
        text,
    }
}

/// Commands that would be lost, or undone, if the process were replaced right after them
pub(super) fn changes_something(command: &Command) -> bool {
    matches!(
        command,
        Command::TurnSend(_)
            | Command::TurnSteer(_)
            | Command::TurnQueue(_)
            | Command::ThreadCompact { .. }
            | Command::UserRan(_)
            | Command::QueueTake { .. }
            | Command::UndoApply { .. }
            | Command::UndoRedo { .. }
            | Command::TaskStop { .. }
            | Command::SetModel { .. }
            | Command::AccessAllow { .. }
            | Command::AccessClose { .. }
            | Command::SandboxSet { .. }
            | Command::DaemonShutdown { .. }
    )
}

pub(super) fn upgrading() -> CommandError {
    CommandError::new(
        ErrorCode::Upgrading,
        "capy's background process is switching to another version; try again in a moment",
    )
}

impl Session {
    pub(super) fn freeze(&mut self) -> Freeze {
        // A background task belongs to this process, and the next version couldn't take it over
        if self.running.is_some() || self.shutdown || self.has_tasks() {
            return Freeze::Busy;
        }
        if let Some(journal) = &mut self.thread.journal {
            if !journal.is_persistent() {
                return Freeze::InMemory;
            }
            if let Err(e) = journal.sync() {
                return Freeze::Failed(format!("couldn't sync the journal: {e}"));
            }
            // Only a cache for listings
            if let Err(e) = journal.write_meta() {
                tracing::warn!("couldn't write meta.json: {e}");
            }
        }
        self.frozen = true;
        let clients = self.approvers();
        self.emit(Event::Closing {
            reason: ClosingReason::Upgrade,
            reconnect: true,
        });
        self.subscribers.clear();
        Freeze::Frozen {
            carry: self.carry(),
            clients,
        }
    }

    pub(super) fn thaw(&mut self, problem: Option<Announce>) {
        self.frozen = false;
        self.announce = problem;
    }

    fn carry(&self) -> Carry {
        Carry {
            model: Some(self.model.name()),
            efforts: self
                .efforts
                .iter()
                .map(|((provider, id), effort)| (format!("{provider}/{id}"), effort.to_string()))
                .collect(),
            last_approval: self.next_approval,
            sandbox: self.sandbox.set_in_thread(),
            open: self.open_in_thread(),
            news: self.access.news.clone(),
            announce: None,
        }
    }

    /// Go on where the previous image stopped. A model or effort this version doesn't have is left out
    pub(super) fn take_over(&mut self, carry: Carry) {
        if self.thread.journal.is_none()
            && let Some(model) = carry.model.and_then(|name| self.projector.find(&name))
        {
            self.model = model;
        }
        if self.thread.journal.is_none() {
            self.sandbox.set(carry.sandbox);
            for opening in carry.open {
                self.sandbox.restore(opening);
            }
        }
        self.access.news = carry.news;
        for (name, effort) in carry.efforts {
            let Some(model) = self.projector.find(&name) else {
                continue;
            };
            if let Some(&level) = model.efforts.iter().find(|&&level| level == effort) {
                self.efforts.insert((&model.provider, &model.id), level);
            }
        }
        self.next_approval = self.next_approval.max(carry.last_approval);
        self.announce = carry.announce;
    }

    /// Tell a client that just attached (the last one) what happened while it was away
    pub(super) fn greet(&mut self) {
        let Some(announce) = &mut self.announce else {
            return;
        };
        let Some(client) = self.subscribers.last().filter(|client| client.approvals) else {
            return;
        };
        if announce.clients > 0 {
            announce.clients -= 1;
            let event = notice(announce.level, announce.text.clone());
            // A new queue has room; a client that is gone again doesn't need it
            let _: Result<(), mpsc::error::TrySendError<_>> = client
                .events
                .try_send(std::sync::Arc::new(Envelope { seq: None, event }));
        }
        if announce.clients == 0 {
            self.announce = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{self, scripted};
    use crate::prompt::SessionPrompt;
    use crate::session::{Attach, Config, TurnSend};
    use crate::skills::SkillCatalog;
    use crate::thread::ThreadStore;

    fn config(store: Option<ThreadStore>) -> Config {
        let mut model = scripted::model(r#"{"events":[{"text":"Hi."}]}"#).unwrap();
        model.efforts = &["low", "high"];
        model.effort = Some("low");
        let prompt = SessionPrompt::capture().unwrap();
        let mut config = Config::new(&llm::REGISTRY, prompt, SkillCatalog::default());
        config.model = Box::leak(Box::new(model));
        config.effort = None;
        config.store = store;
        config
    }

    fn screen() -> Attach {
        Attach {
            resume_after: None,
            replay: true,
            approvals: true,
            queue: 100,
        }
    }

    async fn turn(session: &Handle) {
        let mut client = session.attach(screen()).await.unwrap();
        let send = Command::TurnSend(TurnSend::text("hi"));
        session.request(send).await.unwrap();
        while !matches!(
            client.events.recv().await.unwrap().event,
            Event::TurnEnded { .. }
        ) {}
    }

    #[tokio::test]
    async fn a_frozen_session_refuses_what_would_be_lost_until_it_is_thawed() {
        let session = Session::spawn(config(None), &tokio::runtime::Handle::current());
        let mut client = session.attach(screen()).await.unwrap();
        let model = client.snapshot.model.clone();
        let name = format!("{}/{}", model.provider, model.id);
        let set_model = |effort: &str| Command::SetModel {
            model: name.clone(),
            effort: Some(effort.into()),
            save: false,
        };
        session.request(set_model("high")).await.unwrap();
        let Freeze::Frozen { carry, clients } = session.freeze().await else {
            panic!("not frozen");
        };
        assert_eq!(clients, 1);
        assert_eq!(carry.model.as_ref(), Some(&name));
        assert_eq!(carry.efforts[&name], "high");
        let last = async || {
            let mut last = None;
            while let Some(envelope) = client.events.recv().await {
                last = Some(envelope.event.clone());
            }
            last
        };
        let closing = Event::Closing {
            reason: ClosingReason::Upgrade,
            reconnect: true,
        };
        assert_eq!({ last }().await, Some(closing));

        for command in [
            Command::TurnSend(TurnSend::text("hi")),
            set_model("low"),
            Command::DaemonShutdown { force: true },
        ] {
            let error = session.request(command).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::Upgrading);
        }
        session.request(Command::Ping).await.unwrap();
        // It gets no welcome, and tries again
        assert!(session.attach(screen()).await.is_none());

        session.thaw(Some(Announce {
            clients: 1,
            level: Level::Warn,
            text: "still here".into(),
        }));
        let mut print = screen();
        print.approvals = false;
        let mut print = session.attach(print).await.unwrap();
        let mut back = session.attach(screen()).await.unwrap();
        let mut later = session.attach(screen()).await.unwrap();
        let expected = notice(Level::Warn, "still here".into());
        assert_eq!(back.events.recv().await.unwrap().event, expected);
        assert!(print.events.try_recv().is_err() && later.events.try_recv().is_err());
        turn(&session).await;
    }

    #[tokio::test]
    async fn only_an_idle_thread_that_is_on_disk_can_be_handed_over() {
        let session = Session::spawn(config(None), &tokio::runtime::Handle::current());
        turn(&session).await;
        assert_eq!(session.freeze().await, Freeze::InMemory);

        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(crate::paths::Home::new(dir.path().join("h")));
        let mut config = config(Some(store));
        let (manual, _runs) = std::sync::mpsc::channel();
        config.manual = Some(manual);
        let session = Session::spawn(config, &tokio::runtime::Handle::current());
        let send = Command::TurnSend(TurnSend::text("hi"));
        session.request(send).await.unwrap();
        assert_eq!(session.freeze().await, Freeze::Busy);
        session.request(Command::TurnCancel).await.unwrap();
        let frozen = session.freeze().await;
        assert!(matches!(frozen, Freeze::Frozen { clients: 0, .. }));
    }

    #[tokio::test]
    async fn what_was_carried_over_is_taken_up_as_far_as_it_is_known() {
        let mut config = config(None);
        let name = config.model.name();
        config.carry = Some(Carry {
            model: Some("gone/model".into()),
            efforts: [
                (name, "high".to_string()),
                ("gone/model".to_string(), "max".to_string()),
            ]
            .into(),
            last_approval: 9,
            ..Carry::default()
        });
        let session = Session::spawn(config, &tokio::runtime::Handle::current());
        let client = session.attach(screen()).await.unwrap();
        assert_eq!(client.snapshot.model.effort.as_deref(), Some("high"));
        let Freeze::Frozen { carry, .. } = session.freeze().await else {
            panic!("not frozen");
        };
        assert_eq!(carry.last_approval, 9);
    }
}
