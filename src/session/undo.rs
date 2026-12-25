//! `/undo` and `/redo` (docs/design/undo.md): the user takes back their last message and everything after it.
//!
//! Nothing is removed from the journal. A `turns_undone` record says from which turn on the records before it don't
//! count any more, and a `turns_redone` record takes that back. What the session keeps in memory of the conversation is
//! made from the journal again after each of them, the way a thread that is opened again is, so there is one way to get
//! it right.
//!
//! The question comes first: `undo.preview` says what would happen, with a token. `undo.apply` only does it when the
//! same question would still have the same answer.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::waiting::image;
use super::{
    CommandError, CommandResult, ErrorCode, Event, ImageIn, Response, Session, compaction::Gauge,
    shown_text,
};
use crate::llm::ToolCall;
use crate::tasks::{StoppedBy, TaskInfo, TaskState};
use crate::thread::journal::{
    self, Did, Stays, TurnsRedone, TurnsUndone, Undone, UserMessage, UserPart,
};
use crate::thread::{self, Record, RecordBody};
use crate::tools;

/// What `/undo` would do: the reply to `undo.preview`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UndoPreview {
    /// It and everything after it goes
    pub turn: u64,
    /// The beginning of the message
    pub shown: String,
    /// What happens to the files
    pub files: Vec<UndoFile>,
    /// Files that stay as they are, although something changed them
    pub stays: Vec<Stays>,
    /// Ignored files that a command changed. Nothing is known but their name
    #[serde(default)]
    pub ignored: Vec<Ran>,
    /// What the user approved, and can't be taken back
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub commits: Vec<Commit>,
    /// The branch was switched: from, to
    #[serde(default)]
    pub branch: Option<(String, String)>,
    /// Commands whose changes weren't recorded
    #[serde(default)]
    pub unrecorded: Option<Unrecorded>,
    /// Background tasks and sub-agents that are stopped
    #[serde(default)]
    pub tasks: Vec<UndoTask>,
    /// A command ran, so there may be more that capy doesn't know of
    #[serde(default)]
    pub unchecked: bool,
    /// For `undo.apply`
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoFile {
    /// Relative to the project if it is in it
    pub path: String,
    pub how: How,
    /// The command that changed it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// It is new
    Gone,
    /// It was deleted
    Returns,
    /// To what it was. Also what a newer capy may add
    #[serde(other)]
    Back,
}

/// A file, and the command that ran when it changed
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ran {
    pub path: String,
    pub ran: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unrecorded {
    pub count: usize,
    /// For the user
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoTask {
    pub id: u64,
    pub command: String,
    #[serde(default)]
    pub agent: bool,
}

/// The records of a thread, and which of them count
pub(super) struct Past {
    pub records: Vec<Record>,
    pub counts: Vec<bool>,
    pub turns: Vec<Option<u64>>,
}

impl Past {
    pub fn new(records: Vec<Record>) -> Self {
        Self {
            counts: journal::counting(&records),
            turns: journal::turns(&records),
            records,
        }
    }

    /// The records that count
    pub fn counting(&self) -> impl Iterator<Item = &Record> {
        let records = self.records.iter().zip(&self.counts);
        records.filter(|(_, counts)| **counts).map(|(r, _)| r)
    }

    /// Those of this turn and later ones
    fn since(&self, turn: u64) -> impl Iterator<Item = &Record> {
        let records = self.records.iter().zip(&self.counts).zip(&self.turns);
        records
            .filter(move |((_, counts), of)| **counts && **of >= Some(turn))
            .map(|((record, _), _)| record)
    }

    /// The user's messages in this turn
    fn messages(&self, turn: u64) -> impl Iterator<Item = &UserMessage> {
        self.records.iter().filter_map(move |r| match &r.body {
            RecordBody::UserMessage(m) if m.turn == turn && is_users(m) => Some(m),
            _ => None,
        })
    }

    /// The last turn that has a message of the user's
    fn last_turn(&self) -> Option<u64> {
        let turns = self.counting().filter_map(|record| match &record.body {
            RecordBody::UserMessage(m) if is_users(m) => Some(m.turn),
            _ => None,
        });
        turns.last()
    }

    /// How the line on the screen names what goes
    fn title(&self, turn: u64) -> String {
        let first = self.messages(turn).next();
        first
            .map(|m| journal::title_from(&m.shown))
            .unwrap_or_default()
    }

    /// The tool calls that ran in this turn and later ones
    fn calls(&self, turn: u64) -> Vec<ToolCall> {
        let mut ran = std::collections::HashSet::new();
        for record in self.since(turn) {
            if let RecordBody::ToolResult(result) = &record.body
                && !result.is_error
            {
                ran.insert((result.turn, result.call_id.as_str()));
            }
        }
        let replies = self.since(turn).filter_map(|record| match &record.body {
            RecordBody::AssistantMessage { turn, message, .. } => Some((*turn, message)),
            _ => None,
        });
        let calls = replies.flat_map(|(turn, message)| {
            let calls = message.to_message();
            let calls: Vec<ToolCall> = calls.tool_calls().cloned().collect();
            calls.into_iter().map(move |call| (turn, call))
        });
        calls
            .filter(|(turn, call)| ran.contains(&(*turn, call.id.as_str())))
            .map(|(_, call)| call)
            .collect()
    }

    /// The tasks and sub-agents that were started in this turn or later
    fn tasks(&self, turn: u64) -> Vec<u64> {
        let started = self.since(turn).filter_map(|record| match &record.body {
            RecordBody::TaskStarted(task) | RecordBody::AgentStarted(task) => Some(task.id),
            _ => None,
        });
        started.collect()
    }
}

fn stale(message: &str) -> CommandError {
    CommandError::new(ErrorCode::Stale, message)
}

impl Session {
    pub(super) fn past(&self) -> Result<Past, CommandError> {
        let journal = self.thread.journal.as_ref();
        let records = journal.map_or(Ok(Vec::new()), |journal| journal.records());
        let problem = |e: thread::Error| {
            let text = format!("Couldn't read this thread: {e}");
            CommandError::new(ErrorCode::Other, text)
        };
        Ok(Past::new(records.map_err(problem)?))
    }

    /// undo.preview
    pub(super) fn preview_undo(&mut self, turn: Option<u64>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        self.drain_tasks();
        let past = self.past()?;
        Ok(Response::Undo(Box::new(self.look(&past, turn)?)))
    }

    fn look(&mut self, past: &Past, turn: Option<u64>) -> Result<UndoPreview, CommandError> {
        let nothing = || CommandError::new(ErrorCode::NothingToUndo, "Nothing to take back");
        let turn = turn.or_else(|| past.last_turn()).ok_or_else(nothing)?;
        // Not one that is gone already
        let counts = |record: &Record| matches!(&record.body, RecordBody::UserMessage(m) if m.turn == turn && is_users(m));
        if !past.counting().any(counts) {
            return Err(nothing());
        }
        let calls = past.calls(turn);
        let ran = calls.iter().filter(|call| call.name == "bash").count();
        let mut preview = UndoPreview {
            turn,
            shown: past.title(turn),
            files: Vec::new(),
            stays: self.changed_files(&calls),
            ignored: Vec::new(),
            commands: self.approved(past, turn, &calls),
            commits: Vec::new(),
            branch: None,
            unrecorded: (ran > 0).then(|| Unrecorded {
                count: ran,
                why: "this capy doesn't record it".into(),
            }),
            tasks: self.tasks_to_stop(past, turn),
            unchecked: ran > 0,
            token: String::new(),
        };
        preview.token = token(&preview);
        Ok(preview)
    }

    fn changed_files(&self, calls: &[ToolCall]) -> Vec<Stays> {
        let mut stays: Vec<Stays> = Vec::new();
        for call in calls {
            let path = call.arguments.get("path").and_then(|p| p.as_str());
            let (Some(path), "edit_file" | "write_file") = (path, call.name.as_str()) else {
                continue;
            };
            if stays.iter().all(|known| known.path != path) {
                stays.push(Stays {
                    path: path.to_string(),
                    why: "capy has no copy of it".into(),
                });
            }
        }
        stays
    }

    /// What the user allowed. A file tool's own changes are listed as files
    fn approved(&self, past: &Past, turn: u64, calls: &[ToolCall]) -> Vec<String> {
        let mut commands = Vec::new();
        for record in past.since(turn) {
            let RecordBody::Approval {
                call_id,
                allowed: true,
                ..
            } = &record.body
            else {
                continue;
            };
            let call = calls.iter().find(|call| call.id == *call_id);
            let call = call.filter(|call| !matches!(&*call.name, "edit_file" | "write_file"));
            commands.extend(call.map(|call| {
                let command = call.arguments.get("command").and_then(|c| c.as_str());
                match command {
                    Some(command) if call.name == "bash" => journal::title_from(command),
                    _ => tools::describe(call),
                }
            }));
        }
        commands
    }

    fn tasks_to_stop(&self, past: &Past, turn: u64) -> Vec<UndoTask> {
        let tasks = past.tasks(turn).into_iter();
        let tasks = tasks.filter_map(|id| self.background.tasks.get(id));
        tasks
            .filter(|task| task.state == TaskState::Running)
            .map(|task: TaskInfo| UndoTask {
                id: task.id,
                command: journal::title_from(&task.command),
                agent: task.agent.is_some(),
            })
            .collect()
    }

    /// undo.apply
    pub(super) async fn undo(&mut self, turn: u64, token: String) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        self.drain_tasks();
        let past = self.past()?;
        // Sent again after a reconnect: it was done
        let done = past.records.iter().rev().find_map(|r| match &r.body {
            RecordBody::TurnsUndone(undone) if undone.token == token => Some((r.seq, undone.turn)),
            _ => None,
        });
        if let Some((_, turn)) = done.filter(|(seq, _)| self.undone.last() == Some(*seq)) {
            return Ok(self.text_of(&past, turn));
        }
        let preview = self.look(&past, Some(turn));
        let preview = preview.ok().filter(|preview| preview.token == token);
        let Some(preview) = preview else {
            return Err(stale("Something changed in the meantime"));
        };
        for task in &preview.tasks {
            let tasks = self.background.tasks.clone();
            tasks.stop_and_wait(task.id, StoppedBy::User).await;
        }
        self.drain_tasks();
        let did = Did {
            stays: preview.stays,
            ..Did::default()
        };
        let text = self.text_of(&past, turn);
        self.record_all(vec![
            RecordBody::UserMessage(note(turn, &preview.shown)),
            RecordBody::TurnsUndone(TurnsUndone {
                turn,
                shown: preview.shown,
                token,
                did,
            }),
        ]);
        self.conversation_changed();
        Ok(text)
    }

    /// undo.redo. `undone`: the seq of the event that the client saw
    pub(super) fn redo(&mut self, undone: Option<u64>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        let past = self.past()?;
        let mut redone = past.records.iter().filter_map(|r| match &r.body {
            RecordBody::TurnsRedone(redone) => Some(redone.undone),
            _ => None,
        });
        // Sent again after a reconnect
        if undone.is_some() && redone.any(|seq| Some(seq) == undone) {
            return Ok(Response::Empty {});
        }
        let Some(last) = self.undone.last() else {
            return Err(CommandError::new(
                ErrorCode::NothingToUndo,
                "Nothing to put back",
            ));
        };
        if self.undone.redoable().is_none() {
            return Err(stale("/redo only works until the next message"));
        }
        if undone.is_some_and(|seq| seq != last) {
            return Err(stale("Something changed in the meantime"));
        }
        let of = past.records.iter().find_map(|record| match &record.body {
            RecordBody::TurnsUndone(undone) if record.seq == last => Some(undone),
            _ => None,
        });
        let shown = of.map(|undone| undone.shown.clone()).unwrap_or_default();
        self.record_all(vec![RecordBody::TurnsRedone(TurnsRedone {
            undone: last,
            shown,
            did: Did::default(),
        })]);
        self.conversation_changed();
        Ok(Response::Empty {})
    }

    /// Records that belong together, in one write
    fn record_all(&mut self, bodies: Vec<RecordBody>) {
        let written = match &mut self.thread.journal {
            None => return,
            Some(journal) => match journal.append_all(bodies.clone()) {
                Ok(records) => records,
                Err(e) => {
                    self.lose_journal(&e);
                    let journal = self.thread.journal.as_mut();
                    let retried = journal.and_then(|journal| journal.append_all(bodies).ok());
                    retried.unwrap_or_default()
                }
            },
        };
        for record in written {
            self.recorded(&record, Some(record.seq));
        }
    }

    /// What was typed in this turn, as it goes back into an input box
    fn text_of(&self, past: &Past, turn: u64) -> Response {
        let blobs = super::journal_blobs(&self.thread);
        let mut texts: Vec<String> = Vec::new();
        let mut images: Vec<ImageIn> = Vec::new();
        for message in past.messages(turn) {
            let attached = message.content.iter();
            let attached: Vec<ImageIn> = attached
                .filter(|part| matches!(part, UserPart::Image { .. }))
                .filter_map(|part| image(part, blobs?))
                .collect();
            // The screen shows the text and then a label for each image
            let labels = shown_text("", &attached);
            let text = message.shown.strip_suffix(&labels);
            let text = text.map(|text| text.strip_suffix(' ').unwrap_or(text));
            texts.push(match text {
                Some(text) if !labels.is_empty() => text.to_string(),
                _ => message.shown.clone(),
            });
            images.extend(attached);
        }
        texts.retain(|text| !text.is_empty());
        Response::Taken {
            text: texts.join("\n"),
            images,
        }
    }

    /// Turns were taken back or put back: the conversation is what the journal says now
    fn conversation_changed(&mut self) {
        self.activity += 1;
        let Ok(past) = self.past() else {
            // It was read a moment ago
            tracing::error!("couldn't read the journal after an undo");
            return;
        };
        if let Some(journal) = &mut self.thread.journal {
            journal.recount(&past.records);
        }
        self.take_up(&past);
        self.full = false;
        self.auto = Default::default();
        self.background.wake = None;
        if !self.history.is_empty() {
            self.tell_context();
        }
    }

    /// The conversation as these records have it
    pub(super) fn take_up(&mut self, past: &Past) {
        if let Some(blobs) = super::journal_blobs(&self.thread) {
            self.history = journal::rebuild_history(&past.records, blobs);
        }
        let compaction = |record: &Record| matches!(record.body, RecordBody::Compaction(_));
        self.checkpoint = past.counting().any(compaction);
        self.gauge = Gauge::default();
        self.restore_gauge(past.counting());
        self.background.untold = untold(past);
    }
}

/// Not one in which capy says something to the model
fn is_users(message: &UserMessage) -> bool {
    message.tasks.is_empty() && !message.from_capy && !message.note
}

/// Tasks that ended without the model hearing of it, or hearing of it in a turn that was taken back
pub(super) fn untold(past: &Past) -> Vec<u64> {
    let undone = Undone::of(&past.records);
    let mut untold = Vec::new();
    let mut current = 0;
    for (record, counts) in past.records.iter().zip(&past.counts) {
        match &record.body {
            RecordBody::TurnStarted { turn, .. } => current = *turn,
            RecordBody::UserMessage(message) if *counts => {
                untold.retain(|id| !message.tasks.contains(id));
            }
            RecordBody::TaskEnded(task) | RecordBody::AgentEnded { task, .. } if *counts => {
                // The model has the result of its own `task` call, unless that was taken back
                let known = task.stopped_by == Some(StoppedBy::Model);
                if !known || undone.has(current, record.seq) {
                    untold.push(task.id);
                }
            }
            _ => {}
        }
    }
    untold
}

/// For the user, when a turn runs
pub const STILL_WORKING: &str = "capy is still working. Esc stops it, then /undo";

/// The same answer to the same question gives the same token
fn token(preview: &UndoPreview) -> String {
    let text = serde_json::to_vec(preview).unwrap_or_default();
    let hash = Sha256::digest(text);
    hash[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// What a capy that doesn't know `turns_undone` shows, and tells the model
fn note(turn: u64, shown: &str) -> UserMessage {
    let text = format!(
        "[This message is from capy, not from the user]\n\nThe user took back their message \"{shown}\" and everything \
         that came after it. The files are as they were before it, except for those that the user changed too. Go on as \
         if it had not been said, and look at a file again before you change it."
    );
    UserMessage {
        turn,
        client_msg_id: None,
        shown: format!("(capy) Taken back from “{shown}” on"),
        content: vec![UserPart::Text { text }],
        waiting: None,
        tasks: Vec::new(),
        from_capy: true,
        note: true,
    }
}

impl Session {
    /// The user's messages that count, in the order they were sent, and whether each is theirs or about tasks
    pub(super) fn messages_that_count(&self) -> impl Iterator<Item = (&String, bool)> {
        self.log
            .iter()
            .filter_map(|envelope| match &envelope.event {
                Event::UserMessage {
                    turn,
                    shown,
                    tasks,
                    note: false,
                    from_capy,
                    ..
                } if !self.is_undone(*turn, envelope.seq) => {
                    Some((shown, tasks.is_empty() && !from_capy))
                }
                _ => None,
            })
    }

    fn is_undone(&self, turn: u64, seq: Option<u64>) -> bool {
        seq.is_some_and(|seq| self.undone.has(turn, seq))
    }
}
