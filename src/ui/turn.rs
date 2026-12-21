//! Turns the agent's events into what the message area shows.
//!
//! A model request grows on screen like this:
//! while waiting and thinking, the input box's top border shows "thinking Ns" and the thinking stays out of the message area
//! -> reply text (shown as it arrives) -> one entry per tool call (the result is filled in when it comes back)

use std::collections::HashMap;
use std::time::Instant;

use super::messages::{MessageList, Role};
use crate::llm::{AssistantMessage, StopReason, StreamEvent, ToolCall, ToolResult};
use crate::tools;

#[derive(Default)]
pub struct TurnView {
    /// The request was sent and nothing visible has come out yet (waiting, or thinking): since when.
    /// During this time "thinking" is shown above the input box
    thinking_since: Option<Instant>,
    /// Reply text being streamed: (message index, text received)
    text: Option<(usize, String)>,
    /// Tool calls already started in this request: message index and tool name, in order.
    /// The name is kept so a call that never completes still says which tool it was (a folded run counts calls by name)
    started_tools: Vec<(usize, String)>,
    /// Tool calls without a result yet: call id -> (message index, the call)
    running_tools: HashMap<String, (usize, ToolCall)>,
}

impl TurnView {
    /// A model request starts
    pub fn request_start(&mut self) {
        self.thinking_since = Some(Instant::now());
        self.text = None;
        self.started_tools.clear();
    }

    /// The status to show above the input box: seconds spent thinking so far. None = not thinking now
    pub fn thinking_seconds(&self) -> Option<u64> {
        Some(self.thinking_since?.elapsed().as_secs())
    }

    pub fn stream(&mut self, messages: &mut MessageList, event: StreamEvent) {
        match event {
            // The thinking isn't shown (it's too long); the "thinking" above the input is the only sign.
            // The full thinking is in Reply; App stores it in the history and it's sent back unchanged next time
            StreamEvent::ThinkingDelta(_) => {}
            StreamEvent::TextDelta(delta) => {
                self.thinking_since = None;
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
            StreamEvent::ToolCallStart { name } => {
                self.thinking_since = None;
                let index = messages.push(Role::Tool, format!("{name} …"));
                self.started_tools.push((index, name));
            }
            // Usage is accumulated by App before events reach TurnView
            StreamEvent::Usage(_) => {}
            // Done never reaches the UI: when the agent gets it, it sends Reply
            StreamEvent::Done(_) => {}
        }
    }

    /// The complete reply of one request arrived: add notices like truncation, replace tool calls with full descriptions
    pub fn reply(&mut self, messages: &mut MessageList, reply: &AssistantMessage) {
        self.thinking_since = None;

        let mut text = reply.text();
        if let Some(notice) = stop_notice(&reply.stop) {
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
        for (i, call) in reply.tool_calls().enumerate() {
            let description = tools::describe(call);
            let index = match started.get(i) {
                Some(&(index, _)) => {
                    messages.set_text(index, description);
                    index
                }
                None => messages.push(Role::Tool, description),
            };
            self.running_tools
                .insert(call.id.clone(), (index, call.clone()));
        }
        // Tool calls started in the stream but missing from the reply (Claude drops earlier ones when another model takes over after a refusal)
        for (index, name) in started.iter().skip(reply.tool_calls().count()) {
            messages.set_text(*index, format!("{name}\n✗ abandoned"));
            messages.finish(*index);
        }
    }

    /// Ask the user to approve a tool call. The question itself is in the approval panel below; here we only mark the state
    pub fn ask_approval(&mut self, messages: &mut MessageList, call: &ToolCall) {
        if let Some((index, _)) = self.running_tools.get(&call.id) {
            let text = format!("{}\nwaiting for you (see below)", tools::describe(call));
            messages.set_text(*index, text);
        }
    }

    /// The user answered: remove the question and show a state until the result comes back
    pub fn answered(&mut self, messages: &mut MessageList, call_id: &str, allowed: bool) {
        if let Some((index, call)) = self.running_tools.get(call_id) {
            let state = if allowed { "running…" } else { "denied" };
            messages.set_text(*index, format!("{}\n{state}", tools::describe(call)));
        }
    }

    /// The user pressed Esc to cancel this turn. Returns the ids of tool calls without a result:
    /// the history must get results for them, or the next API request fails
    pub fn cancel(&mut self, messages: &mut MessageList) -> Vec<String> {
        self.thinking_since = None;
        let mut unfinished = Vec::new();
        for (id, (index, call)) in self.running_tools.drain() {
            messages.set_text(index, format!("{}\n✗ cancelled", tools::describe(&call)));
            messages.finish(index);
            unfinished.push(id);
        }
        // Tool calls still being written (arguments not complete) get marked too
        for (index, name) in &self.started_tools {
            messages.set_text(*index, format!("{name}\n✗ cancelled"));
            messages.finish(*index);
        }
        messages.push(Role::Assistant, "⚠ cancelled".to_string());
        messages.fold_tool_runs();
        *self = TurnView::default();
        unfinished
    }

    /// A tool result came back; fill it in under its call
    pub fn tool_result(&mut self, messages: &mut MessageList, result: &ToolResult) {
        if let Some((index, call)) = self.running_tools.remove(&result.call_id) {
            let summary = tools::summarize(&call, result);
            messages.set_text(index, format!("{}\n{summary}", tools::describe(&call)));
            messages.finish(index);
            if let Some(detail) = tools::detail(&call, result) {
                messages.set_detail(index, detail);
            }
        }
    }

    pub fn error(&mut self, messages: &mut MessageList, error: &str) {
        self.thinking_since = None;
        messages.push(Role::Assistant, format!("⚠ request failed: {error}"));
    }

    /// The turn is over (after an error too: the agent always sends Done last).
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
        StopReason::MaxTokens => Some("the reply was too long and got cut off".to_string()),
        StopReason::Refusal => Some("the model refused to answer".to_string()),
        StopReason::Other(reason) => Some(format!("the reply ended abnormally: {reason}")),
    }
}
