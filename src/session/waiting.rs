//! Messages the user sends while a turn runs (docs/design/background-tasks.md).
//!
//! - `turn.steer`: for the running turn. The agent asks for news before every model request ([`AgentEvent::Step`]) and
//!   gets it then, after the tool results so far.
//! - `turn.queue`: for after it, one turn each.
//!
//! When a turn completes, what is left of the steers starts the next turn (all of them together), and after them the
//! first of the queue. When a turn is cancelled or fails, nothing more is sent: the messages are held until a client
//! takes them back. The session decides all of this in one place, one event at a time, so a message is either part of
//! a turn or still waiting, whatever happens at the same moment.
//!
//! They are journalled when they come in, so they outlive this process. A thread that is opened again holds them.
//!
//! [`AgentEvent::Step`]: crate::agent::AgentEvent::Step

use serde::{Deserialize, Serialize};

use super::{
    CommandError, CommandResult, ErrorCode, Event, ImageIn, Response, Session, TurnSend, shown_text,
};
use crate::llm::UserContent;
use crate::thread::journal::{UserPart, WaitingRecord, load_image};
use crate::thread::store::BlobStore;
use crate::thread::{Record, RecordBody};

/// Longest text of a message in lists. All of it comes with `queue.take`
const LISTED_CHARS: usize = 2000;
/// How many messages that were taken back can be asked for again
const REMEMBERED: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    Steer,
    /// Also what a newer capy may add: later is always safe
    #[serde(other)]
    Queue,
}

/// A waiting message as clients see it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingMessage {
    pub id: u64,
    pub mode: WaitMode,
    /// As the screen shows a message: images as labels. Cut when it is very long
    pub shown: String,
    /// It won't be sent any more, because its turn was cancelled or failed, or capy stopped. Take it back
    #[serde(default)]
    pub held: bool,
}

struct Entry {
    id: u64,
    mode: WaitMode,
    held: bool,
    /// As the user sent it
    send: TurnSend,
    shown: String,
    /// What the model gets. Empty in a message from before this process, which is held
    content: Vec<UserContent>,
}

#[derive(Default)]
pub(super) struct Waiting {
    /// In the order they came
    messages: Vec<Entry>,
    /// Taken back lately
    taken: Vec<Entry>,
    last_id: u64,
}

impl Waiting {
    /// In the order they will be sent, the held ones first
    pub fn list(&self) -> Vec<WaitingMessage> {
        let mut entries: Vec<&Entry> = self.messages.iter().collect();
        entries.sort_by_key(|entry| (!entry.held, entry.mode == WaitMode::Queue));
        let listed = |entry: &&Entry| WaitingMessage {
            id: entry.id,
            mode: entry.mode,
            shown: match entry.shown.char_indices().nth(LISTED_CHARS) {
                Some((end, _)) => format!("{}…", &entry.shown[..end]),
                None => entry.shown.clone(),
            },
            held: entry.held,
        };
        entries.iter().map(listed).collect()
    }

    /// The message with this client id, if it waits or waited
    fn known(&self, client_msg_id: Option<&String>) -> Option<u64> {
        let id = client_msg_id?;
        let all = self.messages.iter().chain(&self.taken);
        let mut same = all.filter(|entry| entry.send.client_msg_id.as_ref() == Some(id));
        same.next().map(|entry| entry.id)
    }

    /// Whether there is something to say to the running turn
    pub fn steers(&self) -> bool {
        let steers = |entry: &Entry| !entry.held && entry.mode == WaitMode::Steer;
        self.messages.iter().any(steers)
    }

    /// Take the first one of this kind that is to be sent
    fn next(&mut self, mode: WaitMode) -> Option<Entry> {
        let mut all = self.messages.iter();
        let at = all.position(|entry| !entry.held && entry.mode == mode)?;
        Some(self.messages.remove(at))
    }

    /// Fold in a record of a thread that is opened again
    pub fn restore(&mut self, record: &Record, blobs: Option<&BlobStore>) {
        match &record.body {
            RecordBody::MessageWaiting(message) => {
                self.last_id = self.last_id.max(message.id);
                let send = TurnSend {
                    client_msg_id: message.client_msg_id.clone(),
                    images: message
                        .images
                        .iter()
                        .filter_map(|part| image(part, blobs?))
                        .collect(),
                    expand_skills: message.expand_skills,
                    ..TurnSend::text(message.text.clone())
                };
                self.messages.push(Entry {
                    id: message.id,
                    mode: message.mode,
                    held: true,
                    shown: shown_text(&send.text, &send.images),
                    send,
                    content: Vec::new(),
                });
            }
            RecordBody::MessageTaken { id } => self.messages.retain(|entry| entry.id != *id),
            RecordBody::UserMessage(message) => {
                self.messages
                    .retain(|entry| Some(entry.id) != message.waiting);
            }
            _ => {}
        }
    }
}

pub(super) fn image(part: &UserPart, blobs: &BlobStore) -> Option<ImageIn> {
    let UserPart::Image {
        mime,
        blob,
        width,
        height,
    } = part
    else {
        return None;
    };
    Some(ImageIn {
        mime: mime.clone(),
        data: load_image(blobs, blob)?,
        width: width.unwrap_or_default(),
        height: height.unwrap_or_default(),
    })
}

impl Session {
    /// turn.steer and turn.queue
    pub(super) fn wait(&mut self, send: TurnSend, mode: WaitMode) -> CommandResult {
        // Sent again after a reconnect: the first one arrived
        if let Some(waiting) = self.waiting.known(send.client_msg_id.as_ref()) {
            return Ok(Response::Waiting { waiting });
        }
        let sent = send.client_msg_id.as_ref();
        if self.running.is_none() || sent.is_some_and(|id| self.sent.contains_key(id)) {
            return self.send(send);
        }
        let (content, shown) = self.prepare(&send)?;
        self.waiting.last_id += 1;
        let id = self.waiting.last_id;
        let images: Vec<UserContent> = content
            .iter()
            .filter(|part| matches!(part, UserContent::Image { .. }))
            .cloned()
            .collect();
        let record = WaitingRecord {
            id,
            mode,
            client_msg_id: send.client_msg_id.clone(),
            text: send.text.clone(),
            expand_skills: send.expand_skills,
            images: Vec::new(),
        };
        self.durable(
            |journal| journal.message_waiting(record.clone(), &images),
            || RecordBody::MessageWaiting(record.clone()),
        );
        self.waiting.messages.push(Entry {
            id,
            mode,
            held: false,
            send,
            shown,
            content,
        });
        self.queue_changed();
        // Only sub-agents run: the model can deal with it now
        if mode == WaitMode::Steer && self.running.as_ref().is_some_and(|turn| turn.waits) {
            self.start_run();
        }
        Ok(Response::Waiting { waiting: id })
    }

    /// queue.take
    pub(super) fn take_back(&mut self, id: u64) -> CommandResult {
        let waiting = &mut self.waiting;
        if let Some(at) = waiting.messages.iter().position(|entry| entry.id == id) {
            let entry = waiting.messages.remove(at);
            if waiting.taken.len() >= REMEMBERED {
                waiting.taken.remove(0);
            }
            waiting.taken.push(entry);
            self.record(RecordBody::MessageTaken { id });
            self.queue_changed();
        }
        let taken = self.waiting.taken.iter().find(|entry| entry.id == id);
        let Some(entry) = taken else {
            return Err(CommandError::new(
                ErrorCode::Stale,
                "this message was already sent",
            ));
        };
        Ok(Response::Taken {
            text: entry.send.text.clone(),
            images: entry.send.images.clone(),
        })
    }

    /// The running turn makes another model request: the steers become part of it
    pub(super) fn deliver_steers(&mut self) {
        let mut any = false;
        while let Some(entry) = self.waiting.next(WaitMode::Steer) {
            self.put_in(entry);
            any = true;
        }
        if any {
            self.queue_changed();
        }
    }

    fn put_in(&mut self, entry: Entry) {
        let client_msg_id = entry.send.client_msg_id;
        self.user_message(client_msg_id, Some(entry.id), &entry.shown, entry.content);
    }

    /// A turn completed: start the next one if a message waits
    pub(super) fn go_on(&mut self) {
        // `capy -p` ends with its turn, and the thread with it
        if self.approval != super::ApprovalPolicy::Ask {
            return self.hold_messages();
        }
        let steer = self.waiting.next(WaitMode::Steer);
        let Some(entry) = steer.or_else(|| self.waiting.next(WaitMode::Queue)) else {
            // Tasks that ended meanwhile come next (wake)
            return;
        };
        self.begin_turn(None, self.approval, self.max_requests);
        self.tell_about_tasks();
        self.tell_about_commands();
        self.put_in(entry);
        self.queue_changed();
        // The other steers go in before its first request
        self.start_run();
    }

    /// Nothing that waits is sent any more, until a client takes it back
    pub(super) fn hold_messages(&mut self) {
        let mut any = false;
        for entry in &mut self.waiting.messages {
            any |= !std::mem::replace(&mut entry.held, true);
        }
        if any {
            self.queue_changed();
        }
    }

    fn queue_changed(&mut self) {
        // A command the model waits for goes to the background, so that it gets the message now
        self.background.tasks.set_steered(self.waiting.steers());
        let messages = self.waiting.list();
        self.emit(Event::QueueChanged { messages });
    }
}
