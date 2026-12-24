//! Turns the session's events into what the message area shows.
//!
//! A model request grows on screen like this:
//! the input box says what the request is doing (waiting, thinking, writing) and for how long. Thinking stays out of
//! the message area -> reply text (shown as it arrives) -> one entry per tool call (the result is filled in when it
//! comes back)

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::messages::{MessageList, Role};
use super::retry::{self, Retry};
use super::tasks::clock;
use super::usage_meter::format_short;
use crate::compact::Trigger;
use crate::llm::{RetryInfo, StopReason};
use crate::session::{CallInfo, EndReason, InProgress, Outcome};

/// What the turn does now, for the input box's top border
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The request is sent and nothing came back yet: connecting to the server, or it hasn't started
    Waiting,
    /// The model thinks; the thinking isn't shown
    Thinking,
    /// Reply text streams in
    Writing,
    /// The model writes a call of this tool: its arguments stream in
    Calling(String),
    /// This tool runs
    Running(String),
}

#[derive(Default)]
pub struct TurnView {
    /// What the turn does now, and since when: the request's start, or the tool's.
    /// None between those, and while nothing runs
    phase: Option<(Phase, Instant)>,
    /// The conversation is being summarized: since when
    compacting_since: Option<Instant>,
    /// The provider was busy or out of reach, and the request is sent again
    retry: Option<Retry>,
    /// Reply text being streamed: (message index, text received)
    text: Option<(usize, String)>,
    /// Tool calls already started in this request: message index and tool name, in order.
    /// The name is kept so a call that never completes still says which tool it was (a folded run counts calls by name)
    started_tools: Vec<(usize, String)>,
    /// Tool calls without a result yet: call id -> (message index, the call's title)
    running_tools: HashMap<String, (usize, String)>,
    /// The command that runs now: call id, since when, and the seconds shown
    command: Option<(String, Instant, u64)>,
}

impl TurnView {
    /// A model request starts
    pub fn request_start(&mut self) {
        self.phase = Some((Phase::Waiting, Instant::now()));
        self.compacting_since = None;
        self.text = None;
        self.started_tools.clear();
    }

    /// The last request failed, and capy waits before the next one; or None: that is over
    pub fn retry(&mut self, retry: Option<RetryInfo>) {
        if retry.is_some() {
            // The line about it says more
            self.phase = None;
        }
        self.retry = retry.map(Retry::new);
    }

    pub fn retry_shown(&self) -> Option<retry::Shown> {
        self.retry.as_ref().map(Retry::shown)
    }

    /// The model thinks in this request
    pub fn thinking(&mut self) {
        self.set_phase(Phase::Thinking);
    }

    /// What the request does now. It keeps its start time; outside a request nothing changes
    fn set_phase(&mut self, phase: Phase) {
        if let Some((now, _)) = &mut self.phase {
            *now = phase;
        }
    }

    /// This client attached in the middle of a turn: show the request being streamed as far as it is. After a
    /// reconnect a part of it is on screen already and only grows. It can't be of an earlier request: that one's
    /// reply was replayed and closed it
    pub fn catch_up(&mut self, messages: &mut MessageList, progress: &InProgress) {
        if let Some(tool) = &progress.tool {
            let ago = Duration::from_millis(tool.elapsed_ms);
            self.tool_started(tool.call_id.clone(), ago);
        }
        self.compacting_since = progress.compacting.as_ref().and_then(|compacting| {
            Instant::now().checked_sub(Duration::from_millis(compacting.elapsed_ms))
        });
        self.retry(progress.retry.clone());
        if progress.request.is_none() {
            return;
        }
        let since = Instant::now().checked_sub(Duration::from_millis(progress.elapsed_ms));
        self.phase = since.map(|since| (Phase::Waiting, since));
        if progress.thinking {
            self.thinking();
        }
        if !progress.partial_text.is_empty() {
            if let Some((_, shown)) = &mut self.text {
                shown.clear();
            }
            self.text_delta(messages, progress.partial_text.clone());
        }
        for name in progress.started_tools.iter().skip(self.started_tools.len()) {
            self.tool_call_start(messages, name.clone());
        }
        if let Some(name) = progress.started_tools.last() {
            self.set_phase(Phase::Calling(name.clone()));
        }
    }

    /// What the turn does now, and for how many seconds. None hides the status
    pub fn phase(&self) -> Option<(&Phase, u64)> {
        let (phase, since) = self.phase.as_ref()?;
        Some((phase, since.elapsed().as_secs()))
    }

    /// The model starts to summarize the conversation
    pub fn compaction_started(&mut self) {
        self.phase = None;
        self.compacting_since = Some(Instant::now());
    }

    /// The model goes on with the summary. The conversation before it stays on screen
    pub fn compacted(
        &mut self,
        messages: &mut MessageList,
        trigger: Trigger,
        focus: Option<String>,
        summary: String,
        tokens: (u64, u64),
    ) {
        self.compacting_since = None;
        let by_itself = match trigger {
            Trigger::Manual => "",
            Trigger::Auto | Trigger::Overflow | Trigger::Other => " automatically",
        };
        let (before, after) = (format_short(tokens.0), format_short(tokens.1));
        let text = format!("Compacted{by_itself} · {before} → ~{after} tokens");
        let index = messages.push(Role::Divider, text);
        let focus = focus.map(|focus| format!("*Focus: {focus}*\n\n"));
        messages.set_detail(index, focus.unwrap_or_default() + &summary);
    }

    /// `/compact` ended without a summary. `why` is for the user
    pub fn not_compacted(&mut self, messages: &mut MessageList, outcome: Outcome, why: &str) {
        let what = match outcome {
            Outcome::Cancelled => "cancelled".to_string(),
            Outcome::Interrupted => "interrupted: capy stopped before it finished".to_string(),
            Outcome::Failed | Outcome::Completed => {
                format!("failed: {}", why.trim_end_matches('.'))
            }
        };
        let text = format!("⚠ Compaction {what}. Nothing changed.");
        messages.push(Role::Warning, text);
        self.done(messages);
    }

    pub fn compacting_seconds(&self) -> Option<u64> {
        Some(self.compacting_since?.elapsed().as_secs())
    }

    /// How long until a time that is shown changes
    pub fn next_second(&self) -> Option<Duration> {
        let command = self.command.as_ref().map(|(_, since, _)| *since);
        let phase = self.phase.as_ref().map(|(_, since)| *since);
        let waiting = self.compacting_since.or(phase);
        let status = waiting.or(command).map(|since| {
            let elapsed = since.elapsed();
            Duration::from_secs(elapsed.as_secs() + 1) - elapsed
        });
        let retry = self.retry.as_ref().and_then(Retry::next_second);
        status.into_iter().chain(retry).min()
    }

    /// A piece of reply text. The thinking isn't shown (it's too long, and the session doesn't send it); the
    /// "thinking" above the input is the only sign
    pub fn text_delta(&mut self, messages: &mut MessageList, delta: String) {
        self.set_phase(Phase::Writing);
        match &mut self.text {
            Some((index, text)) => {
                text.push_str(&delta);
                messages.set_text(*index, text.clone());
            }
            None => {
                let index = messages.push(Role::Assistant, delta.clone());
                self.text = Some((index, delta));
            }
        }
    }

    /// A tool call has started; its arguments are still on the way
    pub fn tool_call_start(&mut self, messages: &mut MessageList, name: String) {
        self.set_phase(Phase::Calling(name.clone()));
        let index = messages.push(Role::Tool, format!("{name} …"));
        self.started_tools.push((index, name));
    }

    /// The complete reply of one request arrived: add notices like truncation, replace tool calls with full descriptions
    pub fn reply(
        &mut self,
        messages: &mut MessageList,
        reply_text: &str,
        stop: &StopReason,
        tool_calls: &[CallInfo],
    ) {
        // The calls run next, or the turn ends
        self.phase = None;

        let mut text = reply_text.to_string();
        if let Some(notice) = stop_notice(stop) {
            text.push_str(&format!("\n\n⚠ {notice}"));
        }
        match self.text.take() {
            Some((index, _)) => messages.set_text(index, text),
            None if !text.is_empty() => {
                messages.push(Role::Assistant, text);
            }
            None => {}
        }

        // Calls already shown as "tool name ..." while streaming get the full description; others get a new entry
        let started = std::mem::take(&mut self.started_tools);
        for (i, call) in tool_calls.iter().enumerate() {
            let index = match started.get(i) {
                Some(&(index, _)) => {
                    messages.set_text(index, call.title.clone());
                    index
                }
                None => messages.push(Role::Tool, call.title.clone()),
            };
            self.running_tools
                .insert(call.id.clone(), (index, call.title.clone()));
        }
        // Tool calls started in the stream but missing from the reply (Claude drops earlier ones when another model takes over after a refusal)
        for (index, name) in started.iter().skip(tool_calls.len()) {
            messages.set_text(*index, format!("{name}\n✗ abandoned"));
            messages.finish(*index);
        }
    }

    /// Ask the user to approve a tool call. The question itself is in the approval panel below; here we only mark the state
    pub fn ask_approval(&mut self, messages: &mut MessageList, call_id: &str) {
        if let Some((index, title)) = self.running_tools.get(call_id) {
            let text = format!("{title}\nwaiting for you (see below)");
            messages.set_text(*index, text);
        }
    }

    /// The user answered: remove the question and show a state until the result comes back
    pub fn answered(&mut self, messages: &mut MessageList, call_id: &str, allowed: bool) {
        if let Some((index, title)) = self.running_tools.get(call_id) {
            let state = if allowed { "running…" } else { "denied" };
            messages.set_text(*index, format!("{title}\n{state}"));
        }
    }

    /// The turn was cancelled (Esc). The session gives the calls without a result their "cancelled" results;
    /// here they're only marked
    pub fn cancel(&mut self, messages: &mut MessageList) {
        self.stop(messages, "cancelled");
        messages.push(Role::Assistant, "⚠ cancelled".to_string());
        self.done(messages);
    }

    /// The process that ran the turn stopped. Calls that were running have a result that says so; those still being
    /// written are only known here
    pub fn interrupted(&mut self, messages: &mut MessageList) {
        self.stop(messages, "interrupted");
        messages.push(
            Role::Assistant,
            "⚠ interrupted: capy stopped before this turn finished".to_string(),
        );
        self.done(messages);
    }

    /// Mark the tool calls that won't get a result any more
    fn stop(&mut self, messages: &mut MessageList, how: &str) {
        for (_, (index, title)) in self.running_tools.drain() {
            messages.set_text(index, format!("{title}\n✗ {how}"));
            messages.finish(index);
        }
        // Tool calls still being written (arguments not complete) get marked too
        for (index, name) in &self.started_tools {
            messages.set_text(*index, format!("{name}\n✗ {how}"));
            messages.finish(*index);
        }
    }

    /// A call runs, since `ago`. A shell command can take long: it shows for how long it has
    pub fn tool_started(&mut self, call_id: String, ago: Duration) {
        let call = self.running_tools.get(&call_id);
        // The title starts with the tool's name (tools::describe)
        let name = call.and_then(|(_, title)| title.split_whitespace().next());
        let is_command = name == Some("bash");
        let since = Instant::now().checked_sub(ago);
        let running = Phase::Running(name.unwrap_or("tool").to_string());
        self.phase = since.map(|since| (running, since));
        self.command = since.filter(|_| is_command).map(|at| (call_id, at, 0));
    }

    /// Bring that time up to date. Returns whether it changed
    pub fn tick(&mut self, messages: &mut MessageList) -> bool {
        let Some((call_id, since, shown)) = &mut self.command else {
            return false;
        };
        let elapsed = since.elapsed();
        let Some((index, title)) = self.running_tools.get(call_id) else {
            self.command = None;
            return false;
        };
        if std::mem::replace(shown, elapsed.as_secs()) == elapsed.as_secs() {
            return false;
        }
        let time = clock(elapsed.as_millis() as u64);
        messages.set_text(*index, format!("{title}\n{time}"));
        true
    }

    /// A tool result came back; fill it in under its call. The session summarised it (tools::summarize, detail)
    pub fn tool_result(
        &mut self,
        messages: &mut MessageList,
        call_id: &str,
        summary: Option<String>,
        detail: Option<String>,
    ) {
        if let Some((index, title)) = self.running_tools.remove(call_id) {
            if matches!(self.phase, Some((Phase::Running(_), _))) {
                self.phase = None;
            }
            let summary = summary.unwrap_or_default();
            messages.set_text(index, format!("{title}\n{summary}"));
            messages.finish(index);
            if let Some(detail) = detail {
                messages.set_detail(index, detail);
            }
        }
    }

    /// This call started a sub-agent: its row is no longer the call's, which only says that it started
    pub fn agent_started(
        &mut self,
        messages: &mut MessageList,
        call_id: &str,
        id: u64,
        title: &str,
    ) {
        let index = match self.running_tools.remove(call_id) {
            Some((index, _)) => index,
            None => messages.push(Role::Tool, String::new()),
        };
        messages.set_agent(index, id, title);
        if matches!(self.phase, Some((Phase::Running(_), _))) {
            self.phase = None;
        }
    }

    pub fn error(&mut self, messages: &mut MessageList, error: &str, reason: Option<EndReason>) {
        self.phase = None;
        self.compacting_since = None;
        self.retry = None;
        // Both kinds say it themselves, in whole sentences
        let text = match reason {
            Some(EndReason::ContextFull) => {
                let mut chars = error.chars();
                let first = chars.next().into_iter().flat_map(char::to_uppercase);
                format!("⚠ {}{}", first.collect::<String>(), chars.as_str())
            }
            Some(EndReason::Unavailable) => format!(
                "⚠ {error}. Your message is still in the thread: send “continue” to try again."
            ),
            Some(EndReason::Other) | None => {
                messages.push(Role::Assistant, format!("⚠ request failed: {error}"));
                return;
            }
        };
        messages.push(Role::Error, text);
    }

    /// The turn is over (after an error too: the session always ends a turn with turn_ended).
    /// Its runs of tool calls fold into summary lines now that nobody is watching them progress
    pub fn done(&mut self, messages: &mut MessageList) {
        messages.fold_tool_runs();
        *self = TurnView::default();
    }
}

/// When the reply didn't end normally, add a note saying why
fn stop_notice(stop: &StopReason) -> Option<String> {
    match stop {
        StopReason::EndTurn | StopReason::ToolUse => None,
        // The turn fails, and that says it
        StopReason::ContextFull => None,
        StopReason::MaxTokens => Some("the reply was too long and got cut off".to_string()),
        StopReason::Refusal => Some("the model refused to answer".to_string()),
        StopReason::Other(reason) => Some(format!("the reply ended abnormally: {reason}")),
    }
}
