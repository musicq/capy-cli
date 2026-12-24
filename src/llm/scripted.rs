//! A test provider that replays a script instead of calling a server.
//!
//! `CAPY_TEST_LLM_SCRIPT=/path/script.jsonl` adds the model `test/scripted` to the registry (and makes it the
//! startup model), so integration tests can run the real binary (`capy -p`, the TUI in tmux) without a network
//! or a key. Each line of the script is one model request: the deltas to stream, optional pauses between them,
//! usage numbers, and how the request ends (a reply with a stop reason, or an error). Requests take the lines
//! in order; running out is an error. A line can also check what capy sent (`expect`).
//! A sub-agent runs at the same time as its thread and as other sub-agents, so a line can name the one it is for
//! (`agent`): every conversation has its own lines, and the order between them doesn't matter.
//! The format is documented in docs/testing.md.
//!
//! The scripts live in a table keyed by model id, not in the provider, because `provider_for` hands out one
//! adapter per protocol. In-process tests register their own script under a fresh id with [`model`], so tests
//! that run in parallel never share one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::bail;
use serde::Deserialize;
use serde_json::Value;

use super::Provider;
use super::http;
use super::model::{Api, Model, Price};
use super::stream::{EventSender, EventStream, StreamEvent};
use super::types::{
    AssistantContent, AssistantMessage, CONTEXT_FULL, Context, Message, StopReason, ToolCall,
    Usage, UserContent,
};

/// The variable that turns the provider on for the real binary.
pub const ENV: &str = "CAPY_TEST_LLM_SCRIPT";
/// The size of its context window in tokens. Without it the size is unknown
const ENV_WINDOW: &str = "CAPY_TEST_LLM_WINDOW";
/// Provider part of every scripted model's name. The env model is `test/scripted`.
const PROVIDER_NAME: &str = "test";
const ENV_ID: &str = "scripted";

pub static PROVIDER: LazyLock<Scripted> = LazyLock::new(|| Scripted);

/// Scripts by model id. A script that failed to load is kept as its error, which every request then reports.
static SCRIPTS: LazyLock<Mutex<HashMap<String, Script>>> = LazyLock::new(Default::default);

pub struct Scripted;

struct Script {
    /// Where the steps came from, for error messages.
    source: String,
    steps: Result<Vec<Step>, String>,
    /// How many steps each conversation has taken: a sub-agent's by its title, the thread's own under None
    taken: HashMap<Option<String>, usize>,
}

/// One script line, parsed and checked.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    /// 1-based line in the script, for error messages. Not part of the JSON.
    #[serde(skip)]
    line: usize,
    /// The title of the sub-agent this line is for. Without it the line is for the thread itself
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    expect: Option<Expect>,
    #[serde(default)]
    events: Vec<Event>,
    /// end_turn, tool_use, max_tokens, refusal, or anything else (kept raw). Default: tool_use when the reply
    /// has tool calls, end_turn otherwise.
    #[serde(default)]
    stop: Option<String>,
    /// End the request with this error instead of a reply, after the events.
    #[serde(default)]
    error: Option<ErrorSpec>,
}

/// What a step streams, in order. Externally tagged, so each is a one-key object: `{"text": "hi"}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    /// A text delta. Consecutive text deltas form one text block.
    Text(String),
    /// A thinking delta. Consecutive thinking deltas form one thinking block (no signature).
    Thinking(String),
    /// A tool call starts. Give the whole `arguments` here, or stream them with `tool_args` deltas.
    ToolCall {
        id: String,
        name: String,
        #[serde(default)]
        arguments: Option<Value>,
    },
    /// A piece of the last tool call's arguments as JSON text. The pieces are parsed when the reply ends.
    ToolArgs(String),
    /// Wait this long before the next event. Ends early (and the request with it) when the receiver is gone.
    PauseMs(u64),
    /// Wait until this file exists, for tests that must not depend on timing. Ends early like a pause.
    WaitForFile(PathBuf),
    /// A usage delta, as the adapters report it.
    Usage(UsageSpec),
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct UsageSpec {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorSpec {
    /// An HTTP status: the error reads like a server's (`test returned 429 Too Many Requests: …`).
    /// Without one, `message` is the error as is, like a connection that fails mid-stream.
    #[serde(default)]
    status: Option<u16>,
    message: String,
    /// The server's `retry-after`, in seconds
    #[serde(default)]
    retry_after: Option<u64>,
}

/// Checks on the request capy sends. A failed check ends the request with an error that says what differed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Expect {
    /// The text of the last user message (its text parts joined), exactly.
    last_user_text: Option<String>,
    /// The last user message's text contains this.
    last_user_contains: Option<String>,
    /// The ids of the tool results after the last assistant message, in order.
    tool_results: Option<Vec<String>>,
    /// One of those tool results contains this text.
    tool_result_contains: Option<String>,
    /// The system prompt contains this.
    system_contains: Option<String>,
    /// These tools are offered (others may be too). An empty list: none at all.
    tools: Option<Vec<String>>,
    /// The number of messages in the history.
    messages: Option<usize>,
    /// The most output tokens the request asks for.
    max_tokens: Option<u32>,
}

/// The model the env variable adds, with its script loaded. None when the variable is unset or empty.
pub fn from_env() -> Option<Model> {
    let path = std::env::var_os(ENV).filter(|path| !path.is_empty())?;
    let path = Path::new(&path);
    let source = format!("{ENV} {}", path.display());
    let steps = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the script ({e})"))
        .and_then(|text| parse(&text));
    register(ENV_ID.into(), source, steps);
    let mut model = new_model(ENV_ID);
    model.base_url = path.display().to_string();
    model.context_window = std::env::var(ENV_WINDOW).ok().and_then(|v| v.parse().ok());
    Some(model)
}

/// A scripted model for in-process tests, with a fresh id so parallel tests don't share a script.
/// The fields can be adjusted (vision, efforts, price) before the model is leaked to `&'static`, but not `id`,
/// which finds the script.
#[cfg(test)]
pub fn model(script: &str) -> anyhow::Result<Model> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = format!("scripted-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let steps = parse(script).map_err(anyhow::Error::msg)?;
    register(id.clone(), "test script".into(), Ok(steps));
    Ok(new_model(&id))
}

/// The same under an id that the test chose, for a script that has to name another model
#[cfg(test)]
pub fn model_named(id: &str, script: &str) -> anyhow::Result<Model> {
    let steps = parse(script).map_err(anyhow::Error::msg)?;
    register(id.into(), "test script".into(), Ok(steps));
    Ok(new_model(id))
}

/// How many requests a script has taken so far, so a test can check that nothing was left over.
#[cfg(test)]
pub fn consumed(model: &Model) -> usize {
    SCRIPTS
        .lock()
        .unwrap()
        .get(&model.id)
        .map_or(0, |script| script.taken.values().sum())
}

fn register(id: String, source: String, steps: Result<Vec<Step>, String>) {
    SCRIPTS.lock().unwrap().insert(
        id,
        Script {
            source,
            steps,
            taken: HashMap::new(),
        },
    );
}

/// No key, vision on, no effort levels, and small round prices so cost estimates are predictable.
fn new_model(id: &str) -> Model {
    Model {
        vision: true,
        price: Price {
            input: Some(1.0),
            output: Some(2.0),
            cache_read: Some(0.1),
            cache_write: Some(1.25),
        },
        ..Model::new(PROVIDER_NAME, id, Api::Scripted)
    }
}

/// Parse a whole script. Blank lines and lines starting with `#` are skipped. Errors name the line.
fn parse(text: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut step: Step =
            serde_json::from_str(line).map_err(|e| format!("line {line_no}: {e}"))?;
        step.line = line_no;
        step.check().map_err(|e| format!("line {line_no}: {e}"))?;
        steps.push(step);
    }
    Ok(steps)
}

impl Step {
    /// Catch mistakes that serde can't, so they fail when the script loads rather than halfway through a test.
    fn check(&self) -> Result<(), String> {
        let mut args_from: Option<bool> = None; // Some(true): the current call got whole arguments
        for event in &self.events {
            match event {
                Event::ToolCall { arguments, .. } => args_from = Some(arguments.is_some()),
                Event::ToolArgs(_) => match args_from {
                    None => return Err("tool_args before any tool_call".into()),
                    Some(true) => {
                        return Err("tool_args for a tool_call that already has arguments".into());
                    }
                    Some(false) => {}
                },
                _ => {}
            }
        }
        if let Some(error) = &self.error {
            if self.stop.is_some() {
                return Err("a step ends with either stop or error, not both".into());
            }
            if let Some(status) = error.status
                && reqwest::StatusCode::from_u16(status).is_err()
            {
                return Err(format!("{status} isn't an HTTP status"));
            }
        }
        Ok(())
    }
}

impl Provider for Scripted {
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream {
        // Take the step and check the request now, while ctx is borrowed; play the stream in a task like
        // the real adapters do
        let step = take(&model.id, ctx.agent.as_deref()).and_then(|(n, step)| {
            if let Some(expect) = &step.expect {
                expect
                    .check(ctx)
                    .map_err(|e| format!("scripted request {n} (line {}): {e}", step.line))?;
            }
            Ok(step)
        });
        let (tx, stream) = EventStream::channel();
        tokio::spawn(async move {
            let result = match step {
                Ok(step) => play(step, &tx).await,
                Err(e) => Err(anyhow::Error::msg(e)),
            };
            if let Err(e) = result {
                tx.error(e).await;
            }
        });
        stream
    }
}

/// The next step of the model's script for this conversation, with its 1-based request number.
fn take(id: &str, agent: Option<&str>) -> Result<(usize, Step), String> {
    let mut scripts = SCRIPTS.lock().unwrap();
    let Some(script) = scripts.get_mut(id) else {
        return Err(format!("no script for {PROVIDER_NAME}/{id}"));
    };
    let steps = script
        .steps
        .as_ref()
        .map_err(|e| format!("{}: {e}", script.source))?;
    let taken = script.taken.entry(agent.map(str::to_string)).or_default();
    let mut own = steps.iter().filter(|step| step.agent.as_deref() == agent);
    let n = *taken + 1;
    let Some(step) = own.nth(*taken).cloned() else {
        let count = steps
            .iter()
            .filter(|step| step.agent.as_deref() == agent)
            .count();
        let (whose, has) = match agent {
            Some(title) => (
                format!(" of the agent {title:?}"),
                format!("{count} for it"),
            ),
            None => (String::new(), count.to_string()),
        };
        return Err(format!(
            "{}: no step left for request {n}{whose} (the script has {has})",
            script.source
        ));
    };
    *taken = n;
    Ok((n, step))
}

/// Stream the events, then end with the assembled reply or the error.
async fn play(step: Step, tx: &EventSender) -> anyhow::Result<()> {
    let mut content: Vec<AssistantContent> = Vec::new();
    // Argument text streamed for each call, by position in content
    let mut streamed_args: Vec<(usize, String)> = Vec::new();
    for event in step.events {
        match event {
            Event::Text(delta) => {
                if let Some(AssistantContent::Text(text)) = content.last_mut() {
                    text.push_str(&delta);
                } else {
                    content.push(AssistantContent::Text(delta.clone()));
                }
                tx.send(StreamEvent::TextDelta(delta)).await?;
            }
            Event::Thinking(delta) => {
                if let Some(AssistantContent::Thinking { text, .. }) = content.last_mut() {
                    text.push_str(&delta);
                } else {
                    content.push(AssistantContent::Thinking {
                        text: delta.clone(),
                        signature: None,
                    });
                }
                tx.send(StreamEvent::ThinkingDelta(delta)).await?;
            }
            Event::ToolCall {
                id,
                name,
                arguments,
            } => {
                if arguments.is_none() {
                    streamed_args.push((content.len(), String::new()));
                }
                content.push(AssistantContent::ToolCall(ToolCall {
                    id,
                    name: name.clone(),
                    arguments: arguments.unwrap_or(Value::Null),
                }));
                tx.send(StreamEvent::ToolCallStart { name }).await?;
            }
            Event::ToolArgs(delta) => {
                // check() made sure the last call streams its arguments
                if let Some((_, text)) = streamed_args.last_mut() {
                    text.push_str(&delta);
                }
            }
            Event::PauseMs(ms) => {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    // Cancelled: nobody reads the rest, so stop like an adapter whose stream was dropped
                    () = tx.closed() => bail!("no receiver"),
                }
            }
            Event::WaitForFile(path) => {
                while !path.exists() {
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(10)) => {}
                        () = tx.closed() => bail!("no receiver"),
                    }
                }
            }
            Event::Usage(usage) => {
                tx.send(StreamEvent::Usage(Usage {
                    input: usage.input,
                    output: usage.output,
                    cache_read: usage.cache_read,
                    cache_write: usage.cache_write,
                }))
                .await?;
            }
        }
    }
    if let Some(error) = step.error {
        match error
            .status
            .and_then(|s| reqwest::StatusCode::from_u16(s).ok())
        {
            Some(status) => {
                let hints = http::Hints {
                    after: error.retry_after.map(Duration::from_secs),
                    again: None,
                };
                return Err(http::refused(PROVIDER_NAME, status, &error.message, hints));
            }
            None => bail!("{}", error.message),
        }
    }
    // Like the adapters: no arguments is an empty object, text that isn't JSON is kept as a string
    for (index, text) in streamed_args {
        if let AssistantContent::ToolCall(call) = &mut content[index] {
            call.arguments = if text.trim().is_empty() {
                Value::Object(Default::default())
            } else {
                serde_json::from_str(&text).unwrap_or(Value::String(text))
            };
        }
    }
    let has_calls = content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)));
    let stop = match step.stop.as_deref() {
        Some("end_turn") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("refusal") => StopReason::Refusal,
        Some(CONTEXT_FULL) => StopReason::ContextFull,
        Some(other) => StopReason::Other(other.into()),
        None if has_calls => StopReason::ToolUse,
        None => StopReason::EndTurn,
    };
    tx.send(StreamEvent::Done(AssistantMessage { content, stop }))
        .await
}

impl Expect {
    fn check(&self, ctx: &Context) -> Result<(), String> {
        let user = ctx
            .messages
            .iter()
            .rev()
            .find_map(|message| match &**message {
                Message::User(content) => Some(
                    content
                        .iter()
                        .filter_map(|part| match part {
                            UserContent::Text(text) => Some(text.as_str()),
                            UserContent::Image { .. } => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            });
        let user = user.as_deref();
        if let Some(want) = &self.last_user_text
            && user != Some(want.as_str())
        {
            return Err(format!(
                "expected last user text {want:?}, got {}",
                shown(user)
            ));
        }
        if let Some(want) = &self.last_user_contains
            && !user.is_some_and(|text| text.contains(want.as_str()))
        {
            return Err(format!(
                "expected the last user text to contain {want:?}, got {}",
                shown(user)
            ));
        }
        // Tool results after the last assistant message: the ones this request answers
        let start = ctx
            .messages
            .iter()
            .rposition(|message| matches!(**message, Message::Assistant(_)))
            .map_or(0, |i| i + 1);
        let results: Vec<_> = ctx.messages[start..]
            .iter()
            .filter_map(|message| match &**message {
                Message::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect();
        if let Some(want) = &self.tool_results {
            let got: Vec<_> = results.iter().map(|r| r.call_id.as_str()).collect();
            if got != *want {
                return Err(format!("expected tool results {want:?}, got {got:?}"));
            }
        }
        if let Some(want) = &self.tool_result_contains
            && !results.iter().any(|r| r.content.contains(want.as_str()))
        {
            let got: Vec<_> = results.iter().map(|r| r.content.as_str()).collect();
            return Err(format!(
                "expected a tool result containing {want:?}, got {}",
                shown(Some(&got.join(" | ")))
            ));
        }
        if let Some(want) = &self.system_contains
            && !ctx.system.contains(want.as_str())
        {
            return Err(format!("expected the system prompt to contain {want:?}"));
        }
        if let Some(want) = &self.tools {
            if want.is_empty() && !ctx.tools.is_empty() {
                return Err("expected no tools".into());
            }
            let missing: Vec<_> = want
                .iter()
                .filter(|name| !ctx.tools.iter().any(|tool| &tool.name == *name))
                .collect();
            if !missing.is_empty() {
                return Err(format!("expected tools {missing:?} to be offered"));
            }
        }
        if let Some(want) = self.messages
            && ctx.messages.len() != want
        {
            return Err(format!(
                "expected {want} messages, got {}",
                ctx.messages.len()
            ));
        }
        if let Some(want) = self.max_tokens
            && ctx.max_tokens != Some(want)
        {
            let got = ctx.max_tokens;
            return Err(format!("expected max_tokens {want}, got {got:?}"));
        }
        Ok(())
    }
}

/// Quote what capy sent, cut so a long tool output doesn't flood the error.
fn shown(text: Option<&str>) -> String {
    const LIMIT: usize = 300;
    match text {
        None => "no user message".into(),
        Some(text) if text.chars().count() > LIMIT => {
            let cut: String = text.chars().take(LIMIT).collect();
            format!("{cut:?}…")
        }
        Some(text) => format!("{text:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolResult;
    use crate::llm::types::shared;
    use serde_json::json;

    fn leak(script: &str) -> &'static Model {
        Box::leak(Box::new(model(script).unwrap()))
    }

    /// Run one request and collect its events, with the error (if any) last.
    async fn request(model: &'static Model, ctx: &Context) -> (Vec<StreamEvent>, Option<String>) {
        let mut stream = PROVIDER.stream(model, ctx);
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => events.push(event),
                Err(e) => return (events, Some(format!("{e:#}"))),
            }
        }
        (events, None)
    }

    fn done(events: &[StreamEvent]) -> &AssistantMessage {
        match events.last() {
            Some(StreamEvent::Done(reply)) => reply,
            other => panic!("expected Done last, got {other:?}"),
        }
    }

    fn user(text: &str) -> Context {
        Context {
            messages: shared(vec![Message::User(vec![UserContent::Text(text.into())])]),
            ..Context::default()
        }
    }

    #[test]
    fn parsing_skips_comments_and_names_bad_lines() {
        let steps = parse(
            "# a comment\n\n{\"events\":[{\"text\":\"hi\"}]}\n{\"error\":{\"status\":529,\"message\":\"busy\"}}\n",
        )
        .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!((steps[0].line, steps[1].line), (3, 4));

        for (script, needle) in [
            ("{\"events\":[{\"txt\":\"hi\"}]}", "line 1: unknown variant"),
            ("{}\n{\"evnts\":[]}", "line 2: unknown field"),
            ("not json", "line 1:"),
            (
                "{\"events\":[{\"tool_args\":\"{}\"}]}",
                "before any tool_call",
            ),
            (
                "{\"events\":[{\"tool_call\":{\"id\":\"a\",\"name\":\"ls\",\"arguments\":{}}},{\"tool_args\":\"{}\"}]}",
                "already has arguments",
            ),
            (
                "{\"stop\":\"end_turn\",\"error\":{\"message\":\"x\"}}",
                "either stop or error",
            ),
            (
                "{\"error\":{\"status\":42,\"message\":\"x\"}}",
                "isn't an HTTP status",
            ),
            ("{\"expect\":{\"last_user\":\"x\"}}", "unknown field"),
        ] {
            let error = parse(script).unwrap_err();
            assert!(error.contains(needle), "{script}: {error}");
        }
    }

    #[tokio::test]
    async fn a_step_streams_deltas_and_assembles_the_reply() {
        let model = leak(
            r#"{"events":[{"thinking":"let me "},{"thinking":"look"},{"text":"Listing"},{"text":" files."},{"tool_call":{"id":"c1","name":"ls"}},{"tool_args":"{\"pa"},{"tool_args":"th\":\"src\"}"},{"tool_call":{"id":"c2","name":"read_file","arguments":{"path":"a"}}},{"tool_call":{"id":"c3","name":"glob"}},{"usage":{"input":10,"output":3}}]}"#,
        );
        let (events, error) = request(model, &user("hi")).await;
        assert_eq!(error, None);
        let kinds: Vec<_> = events
            .iter()
            .map(|e| match e {
                StreamEvent::TextDelta(t) => format!("text {t}"),
                StreamEvent::ThinkingDelta(t) => format!("thinking {t}"),
                StreamEvent::ToolCallStart { name } => format!("call {name}"),
                StreamEvent::Usage(u) => format!("usage {}", u.total()),
                StreamEvent::Done(_) => "done".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "thinking let me ",
                "thinking look",
                "text Listing",
                "text  files.",
                "call ls",
                "call read_file",
                "call glob",
                "usage 13",
                "done"
            ]
        );
        let reply = done(&events);
        assert_eq!(reply.stop, StopReason::ToolUse);
        assert_eq!(reply.text(), "Listing files.");
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking { text, signature: None } if text == "let me look"
        ));
        let calls: Vec<_> = reply
            .tool_calls()
            .map(|c| (c.id.as_str(), c.arguments.clone()))
            .collect();
        assert_eq!(
            calls,
            [
                ("c1", json!({"path": "src"})),
                ("c2", json!({"path": "a"})),
                ("c3", json!({}))
            ]
        );
    }

    #[tokio::test]
    async fn steps_are_taken_in_order_and_running_out_is_an_error() {
        let model = leak(
            "{\"events\":[{\"text\":\"one\"}]}\n{\"events\":[{\"text\":\"two\"}],\"stop\":\"max_tokens\"}",
        );
        let (events, _) = request(model, &user("a")).await;
        assert_eq!(done(&events).text(), "one");
        assert_eq!(done(&events).stop, StopReason::EndTurn);
        let (events, _) = request(model, &user("b")).await;
        assert_eq!(done(&events).text(), "two");
        assert_eq!(done(&events).stop, StopReason::MaxTokens);
        let (events, error) = request(model, &user("c")).await;
        assert!(events.is_empty());
        let error = error.unwrap();
        assert!(
            error.contains("no step left for request 3 (the script has 2)"),
            "{error}"
        );
        assert_eq!(consumed(model), 2);
    }

    #[tokio::test]
    async fn errors_come_as_a_status_or_mid_stream() {
        let model = leak(
            "{\"error\":{\"status\":429,\"message\":\"slow down\"}}\n{\"events\":[{\"text\":\"partial\"}],\"error\":{\"message\":\"connection lost while reading the reply\"}}",
        );
        let (events, error) = request(model, &user("a")).await;
        assert!(events.is_empty());
        assert_eq!(
            error.as_deref(),
            Some("test returned 429 Too Many Requests: slow down")
        );
        let (events, error) = request(model, &user("a")).await;
        assert!(matches!(&events[..], [StreamEvent::TextDelta(t)] if t == "partial"));
        assert_eq!(
            error.as_deref(),
            Some("connection lost while reading the reply")
        );
    }

    #[tokio::test]
    async fn expectations_check_the_request() {
        let script = r#"{"expect":{"last_user_text":"list files","system_contains":"SYS","tools":["ls"],"messages":1}}
{"expect":{"last_user_contains":"files","tool_results":["c1","c2"],"tool_result_contains":"Cargo.toml"}}
{"expect":{"last_user_text":"other"}}
{"expect":{"tool_results":["c9"]}}"#;
        let model = leak(script);
        let mut ctx = user("list files");
        ctx.system = "SYS prompt".into();
        ctx.tools = vec![crate::llm::ToolSpec {
            name: "ls".into(),
            description: String::new(),
            parameters: json!({}),
        }];
        assert_eq!(request(model, &ctx).await.1, None);

        ctx.messages
            .extend(shared(vec![Message::Assistant(AssistantMessage {
                content: Vec::new(),
                stop: StopReason::ToolUse,
            })]));
        for (id, content) in [("c1", "src/"), ("c2", "Cargo.toml\nsrc/")] {
            ctx.messages
                .extend(shared(vec![Message::ToolResult(ToolResult {
                    call_id: id.into(),
                    content: content.into(),
                    is_error: false,
                    images: Vec::new(),
                })]));
        }
        assert_eq!(request(model, &ctx).await.1, None);

        let error = request(model, &ctx).await.1.unwrap();
        assert_eq!(
            error,
            "scripted request 3 (line 3): expected last user text \"other\", got \"list files\""
        );
        let error = request(model, &ctx).await.1.unwrap();
        assert!(
            error.contains("expected tool results [\"c9\"], got [\"c1\", \"c2\"]"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_pause_waits_and_ends_when_the_stream_is_dropped() {
        let step = |pause: u64| {
            let mut steps = parse(&format!(
                "{{\"events\":[{{\"text\":\"a\"}},{{\"pause_ms\":{pause}}},{{\"text\":\"b\"}}]}}"
            ))
            .unwrap();
            steps.pop().unwrap()
        };
        // A cancelled turn drops the stream mid-pause: the task stops at once instead of waiting out the minute
        let (tx, mut stream) = EventStream::channel();
        let reader = tokio::spawn(async move {
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamEvent::TextDelta(_)))
            ));
        });
        let start = std::time::Instant::now();
        let played = tokio::time::timeout(Duration::from_secs(10), play(step(60_000), &tx)).await;
        reader.await.unwrap();
        assert_eq!(
            played
                .expect("the pause should end with the stream")
                .unwrap_err()
                .to_string(),
            "no receiver"
        );
        assert!(start.elapsed() < Duration::from_secs(10));

        // Otherwise the pause takes the scripted time
        let model = leak("{\"events\":[{\"text\":\"a\"},{\"pause_ms\":200},{\"text\":\"b\"}]}");
        let start = std::time::Instant::now();
        let (events, error) = request(model, &user("x")).await;
        assert_eq!(error, None);
        assert_eq!(done(&events).text(), "ab");
        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn a_stream_can_wait_for_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("go");
        let model = leak(
            &serde_json::json!({"events": [{"text": "a"}, {"wait_for_file": gate}, {"text": "b"}]})
                .to_string(),
        );
        let messages = user("x");
        let running = tokio::spawn(async move { request(model, &messages).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!running.is_finished());
        std::fs::write(&gate, "").unwrap();
        let (events, error) = running.await.unwrap();
        assert_eq!(error, None);
        assert_eq!(done(&events).text(), "ab");
    }

    #[test]
    fn unknown_models_and_unreadable_scripts_fail_clearly() {
        assert_eq!(
            take("never-registered", None).unwrap_err(),
            "no script for test/never-registered"
        );
        register(
            "broken-for-test".into(),
            "CAPY_TEST_LLM_SCRIPT /x".into(),
            Err("line 2: oops".into()),
        );
        assert_eq!(
            take("broken-for-test", None).unwrap_err(),
            "CAPY_TEST_LLM_SCRIPT /x: line 2: oops"
        );
    }

    #[test]
    fn the_registry_starts_with_the_scripted_model_and_never_saves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "model = 'anthropic/claude-opus-5-5'\neffort = 'max'\n",
        )
        .unwrap();
        let mut registry = crate::llm::Registry::load(Some(&path));
        assert!(registry.find("test/scripted").is_none());
        let scripted = model("").unwrap();
        let name = scripted.name();
        registry.add_scripted(scripted);
        let startup = registry.startup();
        assert_eq!(startup.name(), name);
        assert_eq!(registry.startup_effort(), None);
        assert_eq!(
            startup.key_source().as_deref(),
            Some("no key needed (scripted)")
        );
        registry.save_choice(startup, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = 'anthropic/claude-opus-5-5'\neffort = 'max'\n"
        );
        assert!(
            registry
                .describe()
                .contains(&format!("*Startup model*  `{name}`"))
        );
        // config.toml can't name the protocol
        for api in ["scripted", "Scripted"] {
            assert!(serde_json::from_value::<Api>(json!(api)).is_err());
        }
    }

    #[tokio::test]
    async fn every_conversation_has_its_own_lines() {
        let model = leak(
            r#"{"agent":"b","events":[{"text":"b1"}]}
{"events":[{"text":"main1"}]}
{"agent":"a","events":[{"text":"a1"}]}
{"agent":"a","events":[{"text":"a2"}]}
{"events":[{"text":"main2"}]}"#,
        );
        let ctx = |agent: Option<&str>| Context {
            agent: agent.map(str::to_string),
            ..user("hi")
        };
        let text = async |agent| {
            let (events, error) = request(model, &ctx(agent)).await;
            assert_eq!(error, None);
            done(&events).text()
        };
        // At the same time, and in another order than the script's
        let (a, main) = tokio::join!(text(Some("a")), text(None));
        assert_eq!((a.as_str(), main.as_str()), ("a1", "main1"));
        let (main, a, b) = tokio::join!(text(None), text(Some("a")), text(Some("b")));
        assert_eq!(
            (main.as_str(), a.as_str(), b.as_str()),
            ("main2", "a2", "b1")
        );
        assert_eq!(consumed(model), 5);
        for (agent, says) in [
            (None, "no step left for request 3 (the script has 2)"),
            (
                Some("a"),
                "no step left for request 3 of the agent \"a\" (the script has 2 for it)",
            ),
            (
                Some("c"),
                "no step left for request 1 of the agent \"c\" (the script has 0 for it)",
            ),
        ] {
            let (_, error) = request(model, &ctx(agent)).await;
            assert!(error.as_ref().unwrap().contains(says), "{error:?}");
        }
    }
}
