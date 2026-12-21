//! The agent loop: one user turn = possibly several model requests.
//!
//! The user says something -> request the model -> the model asks to call tools -> run them, add the results to the history -> request the model again -> ...
//! The turn only ends when the model stops calling tools. That's the essential difference between a coding agent and a chatbot.
//!
//! The agent runs in a tokio background task and only knows llm's unified types, not which vendor is behind them;
//! it doesn't know the UI's components either, and only tells the UI what happens (AgentEvent) through a channel

use std::sync::mpsc::Sender;

use anyhow::{anyhow, bail};
use tokio::sync::oneshot;

use crate::llm::{
    self, AssistantMessage, Context, Message, Model, StopReason, StreamEvent, ToolCall, ToolResult,
};
use crate::tools;

/// What the agent tells the UI
pub enum AgentEvent {
    /// A model request starts (the UI can show "thinking")
    RequestStart,
    /// A delta of the model's reply: some text, some thinking, a tool call starting. Only for live display in the UI
    Stream(StreamEvent),
    /// The model replied with a message. The UI stores it in its history for the next turn
    Reply(AssistantMessage),
    /// About to run a tool that changes files or runs commands; ask the user to approve.
    /// The UI answers through reply: true allows, false denies. oneshot is a channel that sends exactly once, just right for asking one question
    Approve {
        call: ToolCall,
        reply: oneshot::Sender<bool>,
    },
    /// A tool finished running. Also goes into the history
    ToolResult(ToolResult),
    /// Something went wrong; the turn ends early
    Error(String),
    /// The turn is over
    Done,
}

/// Run one turn. The last entry of history is the message the user just sent
pub async fn run_turn(model: &'static Model, history: Vec<Message>, events: Sender<AgentEvent>) {
    if let Err(e) = turn(model, history, &events).await {
        // {:#} prints the whole cause chain of an anyhow error
        let _ = events.send(AgentEvent::Error(format!("{e:#}")));
    }
    let _ = events.send(AgentEvent::Done);
}

async fn turn(
    model: &'static Model,
    history: Vec<Message>,
    events: &Sender<AgentEvent>,
) -> anyhow::Result<()> {
    let provider = llm::provider_for(&model.api);
    let mut ctx = Context {
        system: system_prompt(),
        messages: history,
        tools: tools::specs(),
    };

    loop {
        emit(events, AgentEvent::RequestStart)?;
        // Forward the deltas to the UI as they arrive; Done is the complete reply
        let mut stream = provider.stream(model, &ctx);
        let reply = loop {
            match stream.next().await {
                Some(Ok(StreamEvent::Done(reply))) => break reply,
                Some(Ok(event)) => emit(events, AgentEvent::Stream(event))?,
                Some(Err(e)) => return Err(e),
                None => bail!("the connection closed before the reply was complete"),
            }
        };
        ctx.messages.push(Message::Assistant(reply.clone()));
        emit(events, AgentEvent::Reply(reply.clone()))?;

        let calls: Vec<_> = reply.tool_calls().cloned().collect();
        if calls.is_empty() {
            return Ok(());
        }
        // When the output was cut off, the last tool call's arguments may be half-written; when refused, the reply shouldn't go on at all.
        // Neither runs, and the turn ends here. Every tool call must have a result (or the next API request fails),
        // so each call gets an explanation
        if matches!(reply.stop, StopReason::MaxTokens | StopReason::Refusal) {
            for call in &calls {
                let result = ToolResult {
                    call_id: call.id.clone(),
                    content: "Not run: the reply was cut off or refused, so the tool call may be incomplete".to_string(),
                    is_error: true,
                };
                emit(events, AgentEvent::ToolResult(result))?;
            }
            return Ok(());
        }

        // Run them one by one, add every result to the history, then request again with the results
        if !run_calls(&calls, &mut ctx.messages, events).await? {
            return Ok(());
        }
    }
}

/// Execute one reply's tool calls in order. Returns `Ok(false)` when the user denies an action and
/// the turn should stop early.
async fn run_calls(
    calls: &[ToolCall],
    messages: &mut Vec<Message>,
    events: &Sender<AgentEvent>,
) -> anyhow::Result<bool> {
    for (i, call) in calls.iter().enumerate() {
        // Dry-run before approval so the user isn't prompted for an edit that is doomed to fail.
        if let Some(result) = tools::check(call).await {
            messages.push(Message::ToolResult(result.clone()));
            emit(events, AgentEvent::ToolResult(result))?;
            continue;
        }
        if tools::needs_approval(&call.name) && !ask(events, call).await? {
            // The user denied: don't run this one or the rest, end the turn and wait for the user to say what next.
            // Every tool call must have a result or the next API request fails, so the skipped ones get one too
            for (j, skipped) in calls[i..].iter().enumerate() {
                let content = if j == 0 {
                    "The user denied this action"
                } else {
                    "Not run: the user denied an earlier action"
                };
                let result = ToolResult {
                    call_id: skipped.id.clone(),
                    content: content.to_string(),
                    is_error: true,
                };
                emit(events, AgentEvent::ToolResult(result))?;
            }
            return Ok(false);
        }
        let result = tools::run(call).await;
        messages.push(Message::ToolResult(result.clone()));
        emit(events, AgentEvent::ToolResult(result))?;
    }
    Ok(true)
}

/// Ask the user whether to run this tool call. If the UI closes without answering, treat it as denied
async fn ask(events: &Sender<AgentEvent>, call: &ToolCall) -> anyhow::Result<bool> {
    let (reply, answer) = oneshot::channel();
    emit(
        events,
        AgentEvent::Approve {
            call: call.clone(),
            reply,
        },
    )?;
    Ok(answer.await.unwrap_or(false))
}

/// Send to the UI. If the UI is already gone, stop working
fn emit(events: &Sender<AgentEvent>, event: AgentEvent) -> anyhow::Result<()> {
    events.send(event).map_err(|_| anyhow!("the UI is closed"))
}

fn system_prompt() -> String {
    let cwd = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    format!(
        "You are wren, a coding agent running in the user's terminal.\n\
         Working directory: {cwd}\n\
         Use the tools to look at the actual files instead of guessing. \
         Read a file before editing it, and prefer edit_file for changes to existing files. \
         Relative paths are relative to the working directory. \
         Keep answers concise, and reply in the same language as the user."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::UserContent;
    use serde_json::json;

    #[tokio::test]
    async fn dry_run_failure_skips_approval() {
        let call = ToolCall {
            id: "call_1".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({
                "path": "no/such/wren-test-file.rs",
                "edits": [{"old_string": "a", "new_string": "b"}],
            }),
        };
        let mut messages = Vec::new();
        let (tx, rx) = std::sync::mpsc::channel();

        let keep_going = run_calls(&[call], &mut messages, &tx).await.unwrap();
        assert!(keep_going);

        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::ToolResult(result) => {
                assert_eq!(result.call_id, "call_1");
                assert!(result.is_error);
                assert!(result.content.starts_with("Error: file not found:"));
            }
            AgentEvent::Approve { .. } => panic!("failed dry run should not ask for approval"),
            _ => panic!("unexpected event"),
        }
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            Message::ToolResult(result) => {
                assert_eq!(result.call_id, "call_1");
                assert!(result.is_error);
            }
            _ => panic!("expected ToolResult pushed into ctx.messages"),
        }
    }

    /// Really calls DeepSeek: needs the network and DEEPSEEK_API_KEY, and costs money, so it doesn't run normally.
    /// Run it by hand: cargo test live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_tool_loop() {
        let model = llm::find(llm::DEFAULT_MODEL).unwrap();
        let question = "Read Cargo.toml and tell me the package name. Answer with just the name.";
        let history = vec![Message::User(vec![UserContent::Text(question.to_string())])];
        let (tx, rx) = std::sync::mpsc::channel();
        run_turn(model, history, tx).await;

        let mut used_tool = false;
        let mut answer = String::new();
        for event in rx.try_iter() {
            match event {
                AgentEvent::RequestStart => println!("-> request the model"),
                AgentEvent::Stream(_) => {}
                AgentEvent::Reply(reply) => {
                    for call in reply.tool_calls() {
                        println!("  call {}", tools::describe(call));
                    }
                    answer = reply.text();
                }
                AgentEvent::ToolResult(result) => {
                    used_tool = true;
                    println!(
                        "  result {} bytes, is_error={}",
                        result.content.len(),
                        result.is_error
                    );
                }
                AgentEvent::Approve { .. } => panic!("this question shouldn't need approval"),
                AgentEvent::Error(e) => panic!("error: {e}"),
                AgentEvent::Done => println!("✓ turn over"),
            }
        }
        println!("answer: {answer}");
        assert!(used_tool, "the model should read the file first");
        assert!(answer.contains("wren"));
    }
}
