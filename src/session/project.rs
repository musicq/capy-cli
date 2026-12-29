//! Journal records to events: the one function both live events and replayed ones go through (design 4.5).
//!
//! The session writes a durable record first and emits what this projection makes of the written record, and a
//! resumed thread's journal is fed through the same projection. So a client that draws a replayed thread sees
//! exactly the events a client watching it live saw.
//!
//! What is not projected: results capy added when a turn was cancelled (`synthetic: "cancelled"`), because live
//! clients never get an event for them either (they mark unfinished calls when `turn_ended` arrives), and record
//! types this capy doesn't know.

use std::collections::HashMap;

use super::{AnsweredBy, CallInfo, Event, ModelInfo, Outcome, Refused};
use crate::llm::{self, Model, Price, Registry, ToolCall, ToolResult};
use crate::sandbox::notes::Note;
use crate::thread::journal::StoredToolResult;
use crate::thread::{ApprovalBy, Record, RecordBody, Synthetic, TurnOutcome};
use crate::tools;

/// Turns records into events. Keeps the tool calls seen so far, to describe their results
pub struct Projector {
    registry: &'static Registry,
    /// Models a session uses that may not be in the registry (a scripted test model, `capy -p -m`): found first
    models: Vec<&'static Model>,
    calls: HashMap<String, ToolCall>,
    /// Whether this thread is written to disk; `thread_started` tells clients
    pub saved: bool,
}

impl Projector {
    pub fn new(registry: &'static Registry, models: Vec<&'static Model>) -> Self {
        Self {
            registry,
            models,
            calls: HashMap::new(),
            saved: false,
        }
    }

    /// A model by `provider/id`: the session's own first, then the registry
    pub fn find(&self, name: &str) -> Option<&'static Model> {
        self.models
            .iter()
            .copied()
            .find(|model| model.name() == name)
            .or_else(|| self.registry.find(name))
    }

    /// The event a record stands for, or None when clients aren't told about it
    pub fn project(&mut self, record: &Record) -> Option<Event> {
        Some(match &record.body {
            RecordBody::ThreadStarted(started) => Event::ThreadStarted {
                id: started.id,
                saved: self.saved,
            },
            RecordBody::TurnStarted {
                turn,
                model,
                effort,
                kind,
            } => Event::TurnStarted {
                turn: *turn,
                model: model.clone(),
                effort: effort.clone(),
                kind: *kind,
            },
            RecordBody::Compaction(compaction) => Event::Compacted {
                trigger: compaction.trigger,
                focus: compaction.focus.clone(),
                summary: compaction.summary.clone(),
                tokens_before: compaction.tokens_before,
                tokens_after: compaction.tokens_after,
            },
            RecordBody::UserMessage(message) => Event::UserMessage {
                turn: message.turn,
                shown: message.shown.clone(),
                client_msg_id: message.client_msg_id.clone(),
                waiting: message.waiting,
                tasks: message.tasks.clone(),
                commands: message.commands.clone(),
                from_capy: message.from_capy,
                note: message.note,
            },
            RecordBody::UserCommand(command) => Event::UserCommand(command.clone()),
            RecordBody::AssistantMessage { message, .. } => {
                let reply = message.to_message();
                let tool_calls = reply
                    .tool_calls()
                    .map(|call| CallInfo {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        title: tools::describe(call),
                    })
                    .collect();
                for call in reply.tool_calls() {
                    self.calls.insert(call.id.clone(), call.clone());
                }
                Event::Reply {
                    text: reply.text(),
                    stop: message.stop.clone(),
                    tool_calls,
                }
            }
            RecordBody::Usage {
                model,
                usage,
                web_requests,
                agent,
                ..
            } => {
                let found = self.find(model);
                Event::Usage {
                    model: model.clone(),
                    id: found.map_or_else(|| model_id(model), |m| m.id.clone()),
                    usage: (*usage).into(),
                    web_requests: *web_requests,
                    price: found.map_or(Price::default(), |m| m.price),
                    agent: *agent,
                }
            }
            RecordBody::ToolResult(stored) => {
                if stored.synthetic == Some(Synthetic::Cancelled) {
                    return None;
                }
                let result = display_result(stored);
                let call = self.calls.get(&stored.call_id);
                Event::ToolResult {
                    call_id: stored.call_id.clone(),
                    is_error: stored.is_error,
                    summary: call.map(|call| tools::summarize(call, &result)),
                    detail: call.and_then(|call| tools::detail(call, &result)),
                    closed: call.map_or_else(Vec::new, |call| closed(call, &result)),
                }
            }
            RecordBody::Approval {
                approval_id,
                call_id,
                allowed,
                by,
                ..
            } => Event::ApprovalResolved {
                approval_id: approval_id.unwrap_or_default(),
                call_id: call_id.clone(),
                allowed: *allowed,
                by: match by {
                    ApprovalBy::Policy => AnsweredBy::Policy,
                    ApprovalBy::Client | ApprovalBy::Other => AnsweredBy::Client,
                },
            },
            RecordBody::TurnEnded {
                turn,
                outcome,
                error,
                reason,
                changes,
            } => Event::TurnEnded {
                reason: *reason,
                changes: changes.clone(),
                turn: *turn,
                outcome: match outcome {
                    TurnOutcome::Completed => Outcome::Completed,
                    TurnOutcome::Cancelled => Outcome::Cancelled,
                    TurnOutcome::Interrupted => Outcome::Interrupted,
                    TurnOutcome::Failed | TurnOutcome::Other => Outcome::Failed,
                },
                error: error.clone(),
            },
            RecordBody::ModelChanged { model, effort } => Event::ModelChanged {
                model: self.model_info(model, effort.clone()),
            },
            RecordBody::TaskStarted(task) => Event::TaskStarted { task: task.clone() },
            RecordBody::TaskEnded(task) => Event::TaskEnded { task: task.clone() },
            RecordBody::AgentStarted(task) => Event::TaskStarted { task: task.clone() },
            RecordBody::AgentEnded { task, .. } => Event::TaskEnded { task: task.clone() },
            // What /undo needs. Clients hear of it when they ask
            RecordBody::FileStep(_) | RecordBody::UndoStarted(_) | RecordBody::UndoStopped(_) => {
                return None;
            }
            RecordBody::TurnsUndone(undone) => Event::TurnsUndone {
                turn: undone.turn,
                shown: undone.shown.clone(),
                did: undone.did.clone(),
            },
            RecordBody::TurnsRedone(redone) => Event::TurnsRedone {
                undone: redone.undone,
                shown: redone.shown.clone(),
                did: redone.did.clone(),
            },
            // Clients hear of these through `queue_changed`
            RecordBody::MessageWaiting(_)
            | RecordBody::MessageTaken { .. }
            // And of these through `sandbox_changed`
            | RecordBody::Access { .. }
            | RecordBody::Sandbox { .. }
            | RecordBody::Unknown => return None,
        })
    }

    /// A model as clients show it, from its name and effort. A model no longer configured keeps its name
    pub fn model_info(&self, name: &str, effort: Option<String>) -> ModelInfo {
        match self.find(name) {
            Some(model) => ModelInfo {
                provider: model.provider.clone(),
                id: model.id.clone(),
                effort,
                efforts: model
                    .efforts
                    .iter()
                    .map(|level| level.to_string())
                    .collect(),
                vision: model.vision,
            },
            None => ModelInfo {
                provider: name.split_once('/').map_or("", |(p, _)| p).to_string(),
                id: model_id(name),
                effort,
                efforts: Vec::new(),
                vision: false,
            },
        }
    }
}

/// What the sandbox kept from a call, for `capy -p`
fn closed(call: &ToolCall, result: &ToolResult) -> Vec<Refused> {
    let refused = |what: &String, write: bool, never: &Option<String>| Refused {
        what: what.clone(),
        write,
        never: never.clone(),
    };
    let mut all = Vec::new();
    for note in tools::notes_of(call, result) {
        match note {
            Note::Closed {
                what,
                write,
                never,
                others,
            } => {
                all.push(refused(&what, write, &never));
                all.extend(others.iter().map(|other| refused(other, write, &never)));
            }
            Note::Hidden(name) => all.push(refused(&name, false, &None)),
            Note::NotRun(_) | Note::Changed(..) | Note::InPipe(..) => {}
        }
    }
    all
}

/// The id part of `provider/id`
fn model_id(name: &str) -> String {
    name.split_once('/').map_or(name, |(_, id)| id).to_string()
}

/// The result as the tool summaries need it: the text, and as many images as it had (only their number shows)
fn display_result(stored: &StoredToolResult) -> ToolResult {
    ToolResult {
        call_id: stored.call_id.clone(),
        content: stored.content.clone(),
        is_error: stored.is_error,
        images: stored
            .images
            .iter()
            .map(|image| llm::Image {
                mime: image.mime.clone(),
                data: String::new(),
            })
            .collect(),
    }
}
