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
    CommandError, CommandResult, ContextInfo, ErrorCode, Event, Level, Response, Room, Session,
    Show,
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

/// Compacting without being told to
#[derive(Default)]
pub(super) struct Auto {
    /// It doesn't free enough, or keeps failing. Until the user compacts, switches the model or opens the thread again
    stopped: bool,
    /// Failures in a row
    failures: u8,
    /// After one, the next try is when the window is this full, in percent
    next: u64,
}

/// After so many failures in a row it stops
const MAX_FAILURES: u8 = 3;
/// How much fuller the window has to be for another try, in points
const NEXT_TRY: u64 = 5;
/// A turn doesn't go on after a failure when the window is this full, in percent
const TOO_FULL: u64 = 95;

/// What has to happen before the next request
enum Due {
    Nothing,
    Compaction(Trigger),
    /// The turn can't go on, and why
    End(String),
}

impl Session {
    /// thread.compact
    pub(super) fn compact(&mut self, focus: Option<String>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        if self.replaced(Trigger::Manual) < compact::LEAST_TO_REPLACE {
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

    /// How many messages at the end stay as they are: the user's, as long as they have no answer. When there is no room
    /// it is only those of this turn. An earlier one may be what doesn't fit
    fn keep(&self, trigger: Trigger) -> usize {
        let keep = compact::unanswered(&self.history, self.checkpoint);
        match (&self.running, trigger) {
            (Some(running), Trigger::Overflow) => {
                keep.min(self.history.len().saturating_sub(running.first_message))
            }
            _ => keep,
        }
    }

    /// Tokens in the messages that a compaction would replace now, besides an earlier checkpoint
    fn replaced(&self, trigger: Trigger) -> u64 {
        let end = self.history.len() - self.keep(trigger);
        let from = usize::from(self.checkpoint).min(end);
        compact::estimate_all(&self.history[from..end])
    }

    /// The window's size, and how full it is in percent
    fn fullness(&self) -> Option<(u64, u64)> {
        let window = self.running_model().context_window?;
        Some((window, self.used().0.saturating_mul(100) / window.max(1)))
    }

    /// The percentage for automatic compaction, while there is any
    fn trigger(&self) -> Option<u8> {
        let on = self.compaction.auto && !self.auto.stopped;
        on.then_some(self.compaction.at)
    }

    fn due(&self) -> Due {
        let Some(running) = &self.running else {
            return Due::Nothing;
        };
        if running.room.full {
            let model = &running.model.id;
            return match self.compaction.auto {
                false => Due::End(format!(
                    "This conversation no longer fits {model}'s context window. Use /compact, or /new."
                )),
                true if running.room.compacted
                    || self.replaced(Trigger::Overflow) < compact::LEAST_TO_REPLACE =>
                {
                    Due::End(self.does_not_fit())
                }
                true => Due::Compaction(Trigger::Overflow),
            };
        }
        // Found out in the turn before. The size of the window may be unknown
        let full = self.full && self.compaction.auto;
        if full && self.replaced(Trigger::Overflow) >= compact::LEAST_TO_REPLACE {
            return Due::Compaction(Trigger::Overflow);
        }
        let Some((at, (window, percent))) = self.trigger().zip(self.fullness()) else {
            return Due::Nothing;
        };
        // With little to replace, what fills the window is something else
        let least = compact::LEAST_TO_REPLACE.max(window / 10);
        match percent >= self.auto.next.max(at.into()) && self.replaced(Trigger::Auto) >= least {
            true => Due::Compaction(Trigger::Auto),
            false => Due::Nothing,
        }
    }

    /// Why the turn ends when even a compacted conversation is too long
    fn does_not_fit(&self) -> String {
        let model = &self.running_model().id;
        let keep = self.keep(Trigger::Overflow);
        let new = compact::estimate_all(&self.history[self.history.len() - keep..]);
        let rest = self.fixed_tokens() + compact::estimate_all(&self.history) - new;
        if new > rest {
            return format!(
                "Your last message is too large for {model}'s context window. Send a shorter one."
            );
        }
        format!(
            "This conversation no longer fits {model}'s context window, and compacting it didn't help. \
             Use /model for a model with a larger window, or /new."
        )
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
        if running.error.is_some() {
            return Next::Stop;
        }
        match self.due() {
            Due::Nothing => {}
            Due::Compaction(trigger) => return self.start_compaction(trigger),
            Due::End(error) => {
                self.fail(error);
                return Next::Stop;
            }
        }
        if let Some(end) = self.agent_limit() {
            return end;
        }
        self.tell_about_tasks();
        self.tell_access();
        self.deliver_steers();
        Next::Go {
            closing: self.is_closing(),
            messages: self.history.clone(),
            max_tokens: self.reply_limit(),
        }
    }

    /// The turn ends with this once the agent is done
    fn fail(&mut self, error: String) {
        if let Some(running) = &mut self.running {
            running.error = Some(error);
        }
    }

    fn start_compaction(&mut self, trigger: Trigger) -> Next {
        let model = self.running_model();
        let keep = self.keep(trigger);
        let messages = self.history[..self.history.len() - keep].to_vec();
        let (used, _) = self.used();
        let system = compact::tokens(self.system().len());
        // What stays isn't in the request
        let kept = compact::estimate_all(&self.history[self.history.len() - keep..]);
        let size = used.saturating_sub(kept);
        let room = model.context_window.map(|w| compact::room(w, size));
        // A request with all of it was too long. One with nearly all of it would be too
        let refused = (trigger == Trigger::Overflow).then_some(used);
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
                || room.is_some_and(|room| room < compact::LEAST_ROOM)
                || refused.is_some_and(|refused| size * 10 > refused * 7),
            refused,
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
            Err(reason) => match compacting.trigger {
                Trigger::Manual => self.fail(reason),
                Trigger::Auto => self.auto_failed(&reason),
                Trigger::Overflow | Trigger::Other => self.fail(self.too_long(&reason)),
            },
        }
    }

    fn too_long(&self, reason: &str) -> String {
        format!(
            "This conversation is too long for {}'s context window, and compacting it failed: {}. \
             Use /compact to try again, or /new.",
            self.running_model().id,
            reason.trim_end_matches('.')
        )
    }

    /// The turn goes on without it as long as there is room
    fn auto_failed(&mut self, reason: &str) {
        let percent = self.fullness().map_or(0, |(_, percent)| percent);
        self.auto.failures += 1;
        self.auto.next = percent + NEXT_TRY;
        self.auto.stopped = self.auto.failures >= MAX_FAILURES;
        if percent >= TOO_FULL {
            if let Some(running) = &mut self.running {
                running.room.full = true;
            }
            return self.fail(self.too_long(reason));
        }
        let then = match self.auto.stopped {
            false => "Going on without it.",
            true => "capy won't try again by itself; /compact does.",
        };
        let reason = reason.trim_end_matches('.');
        self.warn(format!("⚠ Couldn't compact: {reason}. {then}"));
        self.tell_context();
    }

    /// A line in the conversation that isn't part of the thread
    fn warn(&mut self, text: String) {
        self.emit(Event::Notice {
            level: Level::Warn,
            show: Show::Message,
            text,
        });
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
            agents: self.agents_so_far(),
            open: self.open_so_far(),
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
            running.room = Room {
                full: false,
                compacted: true,
            };
        }
        self.full = false;
        self.auto = Auto::default();
        let trigger_tokens = |(window, _): (u64, u64)| window * u64::from(self.compaction.at) / 100;
        let enough = self
            .fullness()
            .is_none_or(|fullness| tokens_after * 2 <= trigger_tokens(fullness));
        if trigger != Trigger::Manual && !enough {
            self.auto.stopped = true;
            self.warn(
                "⚠ Compacting doesn't free enough of the context window any more. \
                 /compact tries again; /new starts fresh."
                    .into(),
            );
        }
        self.tell_context();
    }

    /// What the user typed, oldest first, without the last `keep` messages (some of those may be capy's)
    fn users_words(&self, keep: usize) -> Vec<String> {
        let messages = self
            .log
            .iter()
            .filter_map(|envelope| match &envelope.event {
                Event::UserMessage {
                    shown,
                    tasks,
                    from_capy,
                    ..
                } => Some((shown, tasks.is_empty() && !from_capy)),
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
            .filter(|task| task.state == TaskState::Running && task.agent.is_none())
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
            at: self.trigger(),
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
        let web = crate::llm::REGISTRY.web.is_some();
        let tools = tools::specs(web, self.kit(), self.sandbox.has_rules());
        compact::estimate_fixed(&self.system(), &tools)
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
