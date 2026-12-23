//! The session's part in compaction (docs/design/compaction.md): it decides when, says what there is to summarize, and
//! puts the checkpoint in the place of the conversation. The agent makes the requests, so the session goes on
//! answering clients, and whatever stops the agent stops a compaction too.
//!
//! `/compact` is a turn without a user message ([`TurnKind::Compact`]). So everything that depends on a running turn
//! works as it is: cancelling, messages that wait, clients that attach, and a process that stays while it runs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::{
    ApprovalPolicy, CommandError, CommandResult, ContextInfo, ErrorCode, Event, Response, Session,
};
use crate::agent::Next;
use crate::compact::{self, Parts, Plan, Trigger, TurnKind};
use crate::llm::{Message, UserContent};
use crate::skills;
use crate::tasks::TaskState;
use crate::thread::journal::CompactionRecord;
use crate::thread::{Record, RecordBody};
use crate::tools;

/// The compaction the agent works on
pub(super) struct Compacting {
    pub trigger: Trigger,
    pub started: Instant,
    /// The messages at the end that stay
    keep: usize,
    tokens_before: u64,
}

/// How much of the context window the conversation takes, by the provider's own count. Without one it is estimated
#[derive(Default)]
pub(super) struct Gauge {
    measured: Option<Measured>,
}

struct Measured {
    /// The last complete request with its reply
    tokens: u64,
    /// So many messages are in that number
    messages: usize,
    /// Which model counted, `provider/id`. Another one counts differently
    model: String,
}

impl Session {
    /// thread.compact
    pub(super) fn compact(&mut self, focus: Option<String>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        let keep = compact::unanswered(&self.history, self.checkpoint);
        let from = usize::from(self.checkpoint);
        let replaced = &self.history[from..self.history.len() - keep];
        if compact::estimate_all(replaced) < compact::LEAST_TO_REPLACE {
            return Err(CommandError::new(
                ErrorCode::NothingToCompact,
                "Nothing to compact yet",
            ));
        }
        let turn = self.begin_turn(Some(TurnKind::Compact), self.approval, None);
        if let Some(running) = &mut self.running {
            running.focus = focus.filter(|focus| !focus.trim().is_empty());
        }
        self.start_run();
        Ok(Response::Turn { turn })
    }

    /// What the agent does next. It has reported everything so far, so the conversation is complete here
    pub(super) fn next_step(&mut self) -> Next {
        let Some(running) = &self.running else {
            return Next::Stop;
        };
        if running.kind == Some(TurnKind::Compact) {
            return match running.compacted {
                false => self.start_compaction(Trigger::Manual),
                true => Next::Stop,
            };
        }
        self.tell_about_tasks();
        self.deliver_steers();
        Next::Go {
            messages: self.history.clone(),
            max_tokens: self.reply_limit(),
        }
    }

    fn start_compaction(&mut self, trigger: Trigger) -> Next {
        let model = self.running_model();
        let keep = compact::unanswered(&self.history, self.checkpoint);
        let messages = self.history[..self.history.len() - keep].to_vec();
        let (used, _) = self.used();
        let system = compact::tokens(self.prompt.render(model).len());
        // What stays isn't in the request
        let kept = compact::estimate_all(&self.history[self.history.len() - keep..]);
        let size = used.saturating_sub(kept);
        let room = model.context_window.map(|w| compact::room(w, size));
        let has_images = messages.iter().any(|message| match &**message {
            Message::User(content) => super::has_image(content),
            Message::ToolResult(result) => !result.images.is_empty(),
            Message::Assistant(_) => false,
        });
        let Some(running) = &mut self.running else {
            return Next::Stop;
        };
        let wanted_tokens = compact::summary_tokens(running.effort, model.max_tokens);
        running.compacting = Some(Compacting {
            trigger,
            started: Instant::now(),
            keep,
            tokens_before: used,
        });
        let plan = Plan {
            messages,
            again: self.checkpoint,
            focus: running.focus.clone(),
            size,
            system,
            window: model.context_window,
            max_tokens: room.map_or(wanted_tokens, |room| {
                wanted_tokens.min(room.try_into().unwrap_or(u32::MAX))
            }),
            wanted_tokens,
            as_text: has_images && !model.vision
                || room.is_some_and(|room| room < compact::LEAST_ROOM),
            without_thinking: false,
        };
        self.emit(Event::CompactionStarted {
            trigger,
            tokens_before: used,
        });
        Next::Compact(Box::new(plan))
    }

    /// The agent has the summary, or a reason why there is none
    pub(super) fn compacted(&mut self, result: Result<String, String>) {
        let Some(running) = &mut self.running else {
            return;
        };
        let Some(compacting) = running.compacting.take() else {
            return;
        };
        running.compacted = true;
        match result {
            Ok(summary) => self.put_checkpoint(compacting, summary),
            Err(reason) => running.error = Some(reason),
        }
    }

    fn put_checkpoint(&mut self, compacting: Compacting, summary: String) {
        let Compacting {
            trigger,
            keep,
            tokens_before,
            ..
        } = compacting;
        let Some(running) = &self.running else {
            return;
        };
        let (turn, focus) = (running.turn, running.focus.clone());
        let model = running.model;
        // `/compact` is a turn of its own; anything else is in the middle of one
        let goes_on = running.kind.is_none();
        let end = self.history.len() - keep;
        let first = running.first_message.min(end);
        let images = self.history[first..end]
            .iter()
            .filter_map(|message| match &**message {
                Message::User(content) => Some(content),
                _ => None,
            })
            .flatten()
            .filter(|part| goes_on && model.vision && matches!(part, UserContent::Image { .. }))
            .cloned()
            .collect();
        let words = self.users_words(keep);
        let checkpoint = compact::checkpoint(Parts {
            skills: self.skills_called(&words),
            words,
            summary: summary.clone(),
            messages: self.history[..end].to_vec(),
            again: self.checkpoint,
            tasks: self.running_tasks(),
            images,
            // With a new message the model starts on that
            running: goes_on && keep == 0,
            window: model.context_window,
        });
        let history = compact::apply(&self.history, checkpoint.clone(), keep);
        self.gauge = Gauge::default();
        let tokens_after = self.fixed_tokens() + compact::estimate_all(&history);
        let record = CompactionRecord {
            turn,
            trigger,
            model: model.name(),
            focus,
            summary,
            content: Vec::new(),
            keep,
            tokens_before,
            tokens_after,
        };
        self.durable(
            |journal| journal.compaction(record.clone(), &checkpoint),
            || RecordBody::Compaction(record.clone()),
        );
        self.history = history;
        self.checkpoint = true;
        if let Some(running) = &mut self.running {
            // The turn's messages are in the checkpoint now, or right after it
            running.first_message = usize::from(first == end);
        }
        self.tell_context();
    }

    /// What the user typed, oldest first, without the last `keep` messages (some of those may be capy's)
    fn users_words(&self, keep: usize) -> Vec<String> {
        let messages = self
            .log
            .iter()
            .filter_map(|envelope| match &envelope.event {
                Event::UserMessage { shown, tasks, .. } => Some((shown, tasks.is_empty())),
                _ => None,
            });
        let mut messages: Vec<_> = messages.collect();
        messages.truncate(messages.len().saturating_sub(keep));
        messages
            .into_iter()
            .filter(|(_, from_user)| *from_user)
            .map(|(shown, _)| shown.clone())
            .collect()
    }

    /// Each skill once, at the place of its last call
    fn skills_called(&self, words: &[String]) -> Vec<(String, PathBuf)> {
        let mut called: Vec<(String, PathBuf)> = Vec::new();
        for text in words {
            let call = skills::parse_invocation(text, &self.skills, crate::ui::is_builtin_command);
            if let Some((skill, _)) = call {
                called.retain(|(name, _)| *name != skill.name);
                called.push((skill.name.clone(), skill.path.clone()));
            }
        }
        called
    }

    /// From the tasks themselves: a summary can be wrong about what still runs
    fn running_tasks(&self) -> Vec<(u64, String, String)> {
        let tasks = self.background.tasks.list().into_iter();
        tasks
            .filter(|task| task.state == TaskState::Running)
            .map(|task| (task.id, task.outcome(), task.command.replace('\n', " ")))
            .collect()
    }

    /// Tokens in the context window with the next request, and whether that is a rough estimate
    pub(super) fn used(&self) -> (u64, bool) {
        match &self.gauge.measured {
            Some(measured) => {
                let later = self.history.get(measured.messages..).unwrap_or_default();
                let tokens = measured.tokens + compact::estimate_all(later);
                (tokens, measured.model != self.running_model().name())
            }
            None => (
                self.fixed_tokens() + compact::estimate_all(&self.history),
                true,
            ),
        }
    }

    pub(super) fn context(&self) -> ContextInfo {
        let (used, estimated) = self.used();
        ContextInfo {
            used,
            estimated,
            window: self.running_model().context_window,
            at: None,
        }
    }

    pub(super) fn tell_context(&mut self) {
        let context = self.context();
        self.emit(Event::Context(context));
    }

    /// The most a reply may take. DeepSeek refuses a request that asks for more than is left
    fn reply_limit(&self) -> Option<u32> {
        let model = self.running_model();
        let limit = model.max_tokens?;
        let room = compact::room(model.context_window?, self.used().0);
        // With less than that it is better to hear that there is no room
        let room = room.max(compact::LEAST_ROOM);
        Some(limit.min(room.try_into().unwrap_or(u32::MAX)))
    }

    /// The system prompt and the tools
    fn fixed_tokens(&self) -> u64 {
        let policy = self.running.as_ref().map_or(self.approval, |r| r.policy);
        let web = crate::llm::REGISTRY.web.is_some();
        let tools = tools::specs(web, policy == ApprovalPolicy::Ask);
        compact::estimate_fixed(&self.prompt.render(self.running_model()), &tools)
    }

    /// A reply is complete and in the history: the provider said how much there is now
    pub(super) fn measured(&mut self, tokens: Option<u64>) {
        if let Some(tokens) = tokens {
            self.gauge.measured = Some(Measured {
                tokens,
                messages: self.history.len(),
                model: self.running_model().name(),
            });
        }
    }

    /// The last count of a resumed thread, if the conversation is still the one that was counted
    pub(super) fn restore_gauge(&mut self, records: &[Record]) {
        let mut turn_model = None;
        let mut last = None;
        for record in records {
            match &record.body {
                RecordBody::TurnStarted { model, .. } => turn_model = Some(model),
                RecordBody::AssistantMessage { context_tokens, .. } => {
                    last = context_tokens.zip(turn_model);
                }
                RecordBody::Compaction(_) => last = None,
                _ => {}
            }
        }
        let reply = |message: &Arc<Message>| matches!(**message, Message::Assistant(_));
        if let Some((tokens, model)) = last
            && let Some(at) = self.history.iter().rposition(reply)
        {
            self.gauge.measured = Some(Measured {
                tokens,
                messages: at + 1,
                model: model.clone(),
            });
        }
    }
}
