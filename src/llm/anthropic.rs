//! Adapter for the Anthropic Messages protocol (Claude).
//!
//! It differs most from the OpenAI format in these places, which makes it a good test of the unified layer:
//! - system is a top-level field, not a message
//! - tool results aren't their own role; they go in tool_result blocks of the next user message
//! - tool arguments (input) are a JSON object, not a string
//! - thinking blocks are signed and must be sent back unchanged
//! - streaming events are organised by "content block": content_block_start / delta / stop

use std::sync::LazyLock;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};

use super::Provider;
use super::http;
use super::model::{Api, Model};
use super::retry::Kind;
use super::sse::SseParser;
use super::stream::{EventSender, EventStream, StreamEvent};
use super::types::{
    AssistantContent, AssistantMessage, CONTEXT_FULL, Context, Message, StopReason, ToolCall,
    ToolSpec, Usage, UserContent,
};

/// API version, sent in a request header
const API_VERSION: &str = "2026-10-21";
/// Letting another model take over after a refusal (fallbacks) is a beta feature that must be declared in a request header
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub static PROVIDER: LazyLock<AnthropicMessages> = LazyLock::new(|| AnthropicMessages {
    http: http::client(),
});

pub struct AnthropicMessages {
    http: reqwest::Client,
}

impl Provider for AnthropicMessages {
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream {
        let body = request_body(model, ctx);
        let http = self.http.clone();
        let (tx, stream) = EventStream::channel();
        tokio::spawn(async move {
            if let Err(e) = run(&http, model, &body, &tx).await {
                tx.error(e).await;
            }
        });
        stream
    }
}

async fn run(
    http: &reqwest::Client,
    model: &Model,
    body: &Value,
    tx: &EventSender,
) -> anyhow::Result<()> {
    let request = request_builder(http, model, body);
    let request = authorize(request, model).await?;
    let mut response = http::send(request, model).await?;

    let is_stream = http::is_stream(&response);

    let mut sse = SseParser::default();
    let mut partial = Partial::default();
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|e| http::network(model, "connection lost while reading the reply", e))?
    {
        for data in sse.push(&bytes) {
            let event: Value = serde_json::from_str(&data)
                .with_context(|| format!("could not understand this part of the reply: {data}"))?;
            for event in partial.apply(model, &event)? {
                tx.send(event).await?;
            }
        }
    }
    if is_stream && partial.blocks.is_empty() && partial.stop_reason.is_none() {
        return Err(http::no_reply(model));
    }
    tx.send(StreamEvent::Done(partial.finish())).await
}

fn request_builder(http: &reqwest::Client, model: &Model, body: &Value) -> reqwest::RequestBuilder {
    let mut request = http
        .post(format!("{}/v1/messages", model.base_url))
        .header("anthropic-version", API_VERSION)
        .json(body);
    if model.compat.refusal_fallbacks {
        request = request.header("anthropic-beta", FALLBACK_BETA);
    }
    request
}

/// Use the API key if there is one (x-api-key header); otherwise try the account logged in with `ant auth login`,
/// asking ant for a temporary access token (Authorization: Bearer header)
async fn authorize(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::RequestBuilder> {
    match http::api_key(model) {
        Ok(key) => return Ok(request.header("x-api-key", key)),
        Err(_) if model.can_use_ant() => {}
        Err(error) => return Err(error),
    }
    let ant = super::model::ant().unwrap_or_else(|| "ant".into());
    let mut ant = tokio::process::Command::new(ant);
    ant.args(["auth", "print-credentials", "--access-token"]);
    // It starts at once, and the future only waits for it
    let output = crate::start::alone(|| ant.output());
    if let Ok(output) = output.await
        && output.status.success()
        && let Ok(token) = String::from_utf8(output.stdout)
        && !token.trim().is_empty()
    {
        return Ok(request.bearer_auth(token.trim()));
    }
    // What ant itself says stays out of it: that could hold a part of a token
    let name = model.name();
    let variable = model.no_key().variables.first().map(ToString::to_string);
    let variable = variable.unwrap_or_default();
    bail!(
        "no API key for {name}, and `ant` has no login. Run `ant auth login` and try again. \
         Or set {variable}, then start capy again"
    )
}

// ---- Unified types -> request JSON ----

fn request_body(model: &Model, ctx: &Context) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for message in &ctx.messages {
        match &**message {
            Message::User(content) => {
                let blocks = content
                    .iter()
                    .filter_map(|block| match block {
                        // The API rejects empty text blocks (when only images were sent, with no text)
                        UserContent::Text(text) if text.is_empty() => None,
                        UserContent::Text(text) => Some(json!({"type": "text", "text": text})),
                        UserContent::Image { mime, data } => Some(json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": mime, "data": data},
                        })),
                    })
                    .collect();
                push_message(&mut messages, "user", blocks);
            }
            Message::Assistant(reply) => {
                let blocks = assistant_blocks(model, reply);
                // The API rejects empty replies, skip them
                if !blocks.is_empty() {
                    push_message(&mut messages, "assistant", blocks);
                }
            }
            // Tool results go into a user message
            Message::ToolResult(result) => {
                let text = result.text_for(model.vision);
                // With images the content is a list of blocks; the text block goes first, unless it's empty
                let content = if model.vision && !result.images.is_empty() {
                    let text = (!text.is_empty()).then(|| json!({"type": "text", "text": text}));
                    let images = result.images.iter().map(|image| {
                        json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": image.mime, "data": image.data},
                        })
                    });
                    Value::Array(text.into_iter().chain(images).collect())
                } else {
                    Value::String(text)
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_id(&result.call_id),
                    "content": content,
                    "is_error": result.is_error,
                });
                push_message(&mut messages, "user", vec![block]);
            }
        }
    }

    let mut body = json!({
        "model": model.id,
        "max_tokens": model.output_limit(ctx.max_tokens).unwrap_or(16_000),
        "stream": true,
        "messages": messages,
    });
    if model.compat.adaptive_thinking {
        body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
    }
    if model.compat.prompt_caching {
        body["cache_control"] = json!({"type": "ephemeral"});
    }
    if !ctx.system.is_empty() {
        body["system"] = match model.compat.prompt_caching && ctx.agent.is_some() {
            // The mark above is at the end of the request, where sub-agents differ. They share what is before their
            // task, and this one lets the next of them read it from the cache
            true => json!([{
                "type": "text",
                "text": ctx.system,
                "cache_control": {"type": "ephemeral"},
            }]),
            false => ctx.system.clone().into(),
        };
    }
    if !ctx.tools.is_empty() {
        body["tools"] = ctx.tools.iter().map(tool_json).collect();
    }
    if let Some(effort) = model.request_effort(ctx.effort) {
        body["output_config"] = json!({"effort": effort});
    }
    if model.compat.refusal_fallbacks {
        body["fallbacks"] = "default".into();
    }
    body
}

/// Merge consecutive messages from the same role into one:
/// several tool results must be in the same user message, and user input right after them is merged in too
fn push_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(content) = last["content"].as_array_mut()
    {
        content.extend(blocks);
        return;
    }
    messages.push(json!({"role": role, "content": blocks}));
}

fn assistant_blocks(model: &Model, reply: &AssistantMessage) -> Vec<Value> {
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) if !text.is_empty() => {
                Some(json!({"type": "text", "text": text}))
            }
            AssistantContent::Text(_) => None,
            // Signed thinking blocks go back unchanged. Unsigned ones (from DeepSeek and others) aren't accepted by Anthropic, so they're not sent
            AssistantContent::Thinking {
                text,
                signature: Some(signature),
            } if model.compat.adaptive_thinking => {
                Some(json!({"type": "thinking", "thinking": text, "signature": signature}))
            }
            AssistantContent::Thinking { .. } => None,
            AssistantContent::ToolCall(call) => {
                // When the arguments are bad JSON (stored as a string), all we can send is an empty object; the tool result explains what went wrong
                let input = if call.arguments.is_object() {
                    call.arguments.clone()
                } else {
                    json!({})
                };
                Some(json!({
                    "type": "tool_use",
                    "id": tool_id(&call.id),
                    "name": call.name,
                    "input": input,
                }))
            }
            AssistantContent::Opaque {
                api: Api::AnthropicMessages,
                block,
            } if model.compat.refusal_fallbacks
                || (model.compat.adaptive_thinking && block["type"] != "fallback") =>
            {
                Some(block.clone())
            }
            AssistantContent::Opaque { .. } => None,
        })
        .collect()
}

/// Anthropic requires tool call ids to contain only letters, digits, _ and -.
/// Ids generated by another vendor's model before a switch may contain other characters; replace them with _
fn tool_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.parameters,
        // Arguments are sent while they're being generated, so writing a big file doesn't mean waiting.
        // Once complete we parse them strictly with serde ourselves; if that fails, it's treated as bad JSON
        "eager_input_streaming": true,
    })
}

// ---- SSE events -> unified events ----

/// One content block assembled halfway
enum Block {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    Tool {
        id: String,
        name: String,
        json: String,
    },
    /// A block we don't recognise, kept as is
    Opaque(Value),
}

/// A reply assembled halfway. Blocks are stored by their index in the stream; dropped blocks are None
#[derive(Default)]
struct Partial {
    blocks: Vec<Option<Block>>,
    stop_reason: Option<String>,
    /// Cumulative usage already forwarded for this reply, so later message_delta events emit only the increase
    reported_usage: Usage,
}

impl Partial {
    /// Anthropic's message_start and message_delta carry cumulative counts for this reply.
    /// Merge whichever fields are present and emit only the delta since the last report
    fn apply_usage(&mut self, usage: &Value, events: &mut Vec<StreamEvent>) {
        if !usage.is_object() {
            return;
        }
        let mut cumulative = self.reported_usage;
        if let Some(n) = usage["input_tokens"].as_u64() {
            cumulative.input = cumulative.input.max(n);
        }
        if let Some(n) = usage["output_tokens"].as_u64() {
            cumulative.output = cumulative.output.max(n);
        }
        if let Some(n) = usage["cache_read_input_tokens"].as_u64() {
            cumulative.cache_read = cumulative.cache_read.max(n);
        }
        if let Some(n) = usage["cache_creation_input_tokens"].as_u64() {
            cumulative.cache_write = cumulative.cache_write.max(n);
        }
        let delta = cumulative.saturating_sub(self.reported_usage);
        self.reported_usage = cumulative;
        if !delta.is_empty() {
            events.push(StreamEvent::Usage(delta));
        }
    }

    /// The JSON of the events varies a lot, so fields are read directly instead of defining a struct per event
    fn apply(&mut self, model: &Model, event: &Value) -> anyhow::Result<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let index = event["index"].as_u64().unwrap_or(0) as usize;
        match event["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.apply_usage(&event["message"]["usage"], &mut events);
            }
            "content_block_start" => {
                let block = &event["content_block"];
                let block = match block["type"].as_str().unwrap_or("") {
                    "text" => Block::Text(String::new()),
                    "thinking" => Block::Thinking {
                        text: String::new(),
                        signature: String::new(),
                    },
                    "tool_use" => {
                        let name = block["name"].as_str().unwrap_or("").to_string();
                        events.push(StreamEvent::ToolCallStart { name: name.clone() });
                        Block::Tool {
                            id: block["id"].as_str().unwrap_or("").to_string(),
                            name,
                            json: String::new(),
                        }
                    }
                    "fallback" => {
                        // The original model refused and another model took over. By the rules, when sending back,
                        // thinking blocks and tool calls before the fallback block are dropped (those tool calls must not run either);
                        // text stays, and the fallback block itself stays in place
                        for slot in &mut self.blocks {
                            if matches!(slot, Some(Block::Thinking { .. } | Block::Tool { .. })) {
                                *slot = None;
                            }
                        }
                        Block::Opaque(block.clone())
                    }
                    _ => Block::Opaque(block.clone()),
                };
                if self.blocks.len() <= index {
                    self.blocks.resize_with(index + 1, || None);
                }
                self.blocks[index] = Some(block);
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                let text = |key: &str| delta[key].as_str().unwrap_or("").to_string();
                match (self.blocks.get_mut(index), delta["type"].as_str()) {
                    (Some(Some(Block::Text(t))), Some("text_delta")) => {
                        t.push_str(&text("text"));
                        events.push(StreamEvent::TextDelta(text("text")));
                    }
                    (Some(Some(Block::Thinking { text: t, .. })), Some("thinking_delta")) => {
                        t.push_str(&text("thinking"));
                        events.push(StreamEvent::ThinkingDelta(text("thinking")));
                    }
                    (Some(Some(Block::Thinking { signature, .. })), Some("signature_delta")) => {
                        signature.push_str(&text("signature"));
                    }
                    (Some(Some(Block::Tool { json, .. })), Some("input_json_delta")) => {
                        json.push_str(&text("partial_json"));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
                self.apply_usage(&event["usage"], &mut events);
            }
            "error" => {
                let message = event["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown error");
                let text = format!("Anthropic returned an error: {message}");
                let kind = match event["error"]["type"].as_str() {
                    Some("overloaded_error") => Kind::Overloaded,
                    Some("rate_limit_error") => Kind::RateLimit,
                    Some("timeout_error") => Kind::Slow,
                    Some("api_error") => Kind::Server(None),
                    _ => return Err(anyhow!(text)),
                };
                return Err(http::reported(model, kind, text, message));
            }
            // content_block_stop, message_stop, ping: nothing to do
            _ => {}
        }
        Ok(events)
    }

    fn finish(self) -> AssistantMessage {
        let content = self
            .blocks
            .into_iter()
            .flatten()
            .filter_map(|block| match block {
                Block::Text(text) if text.is_empty() => None,
                Block::Text(text) => Some(AssistantContent::Text(text)),
                Block::Thinking { text, signature } => Some(AssistantContent::Thinking {
                    text,
                    signature: Some(signature),
                }),
                Block::Tool { id, name, json } => Some(AssistantContent::ToolCall(ToolCall {
                    id,
                    name,
                    arguments: parse_arguments(json),
                })),
                Block::Opaque(block) => Some(AssistantContent::Opaque {
                    api: Api::AnthropicMessages,
                    block,
                }),
            })
            .collect();
        AssistantMessage {
            content,
            stop: stop_reason(self.stop_reason.as_deref()),
        }
    }
}

/// Parse the assembled arguments string into an object. Empty when there are no arguments; bad JSON stays a string, and the tool reports the error
fn parse_arguments(raw: String) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
}

fn stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("refusal") => StopReason::Refusal,
        Some(CONTEXT_FULL) => StopReason::ContextFull,
        Some(other) => StopReason::Other(other.to_string()),
        None => StopReason::Other("(no stop_reason)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::retry;
    use crate::llm::types::shared;
    use crate::llm::{ToolResult, find};

    fn claude() -> &'static Model {
        find("anthropic/claude-opus-5-5").unwrap()
    }

    #[test]
    fn claude_capabilities_match_the_wire_request() {
        let client = reqwest::Client::new();
        for (id, effort, fallback) in [
            ("claude-fable-5-2", "high", true),
            ("claude-opus-5-6", "medium", true),
            ("claude-opus-5-5", "high", true),
            ("claude-sonnet-5-6", "medium", true),
            ("claude-sonnet-5-5", "high", true),
            ("claude-haiku-5-5", "medium", false),
        ] {
            let model = find(&format!("anthropic/{id}")).unwrap();
            assert!(model.vision);
            let body = request_body(model, &Context::default());
            assert_eq!(body["model"], id);
            assert_eq!(body["max_tokens"], 128_000);
            assert_eq!(body["thinking"]["type"], "adaptive");
            assert_eq!(body["output_config"]["effort"], effort);
            assert_eq!(body.get("fallbacks"), fallback.then_some(&json!("default")));
            let request = request_builder(&client, model, &body).build().unwrap();
            assert_eq!(
                request
                    .headers()
                    .get("anthropic-beta")
                    .map(|h| h.to_str().unwrap()),
                fallback.then_some(FALLBACK_BETA)
            );
        }
    }

    #[test]
    fn session_effort_overrides_the_default_for_this_turn_only() {
        let ctx = Context {
            effort: Some("xhigh"),
            ..Context::default()
        };
        assert_eq!(
            request_body(claude(), &ctx)["output_config"]["effort"],
            "xhigh"
        );
        assert_eq!(
            request_body(claude(), &Context::default())["output_config"]["effort"],
            "high"
        );
    }

    #[test]
    fn compatible_endpoints_get_no_optional_claude_extensions() {
        let model = Model::new("compatible", "custom", Api::AnthropicMessages);
        let ctx = Context {
            effort: Some("max"),
            messages: shared(vec![Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantContent::Thinking {
                        text: "private".into(),
                        signature: Some("sig".into()),
                    },
                    AssistantContent::Opaque {
                        api: Api::AnthropicMessages,
                        block: json!({"type": "fallback"}),
                    },
                    AssistantContent::Text("answer".into()),
                ],
                stop: StopReason::EndTurn,
            })]),
            ..Context::default()
        };
        let body = request_body(&model, &ctx);
        assert_eq!(
            body,
            json!({
                "model": "custom", "max_tokens": 16000, "stream": true,
                "messages": [{"role":"assistant","content":[{"type":"text","text":"answer"}]}]
            })
        );
        assert!(!model.can_use_ant());
    }

    fn replay(sse_text: &str) -> (Vec<StreamEvent>, AssistantMessage) {
        let mut parser = SseParser::default();
        let mut partial = Partial::default();
        let mut events = Vec::new();
        for bytes in sse_text.as_bytes().chunks(7) {
            for data in parser.push(bytes) {
                let event: Value = serde_json::from_str(&data).unwrap();
                events.extend(partial.apply(claude(), &event).unwrap());
            }
        }
        (events, partial.finish())
    }

    #[test]
    fn stream_thinking_text_and_tool() {
        let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-5"}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"let me read"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"let me look"}}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\": "}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}

event: ping
data: {"type":"ping"}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}

event: message_stop
data: {"type":"message_stop"}

"#;
        let (events, reply) = replay(sse);
        assert_eq!(events.len(), 4);
        assert!(matches!(
            events[3],
            StreamEvent::Usage(Usage {
                input: 0,
                output: 9,
                cache_read: 0,
                cache_write: 0,
            })
        ));
        assert_eq!(reply.stop, StopReason::ToolUse);
        assert_eq!(reply.text(), "let me look");
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking { text, signature: Some(s) } if text == "let me read" && s == "sig"
        ));
        let call = reply.tool_calls().next().unwrap();
        assert_eq!(call.arguments, json!({"path": "a.rs"}));

        // Sent back: thinking with its signature, tool_use input as an object, the tool result and the following user input merged into one user message
        let ctx = Context {
            system: "you are capy".to_string(),
            messages: shared(vec![
                Message::User(vec![UserContent::Text("look at a.rs".to_string())]),
                Message::Assistant(reply),
                Message::ToolResult(ToolResult {
                    call_id: "toolu_1".to_string(),
                    content: "fn main() {}".to_string(),
                    is_error: false,
                    images: Vec::new(),
                }),
                Message::User(vec![UserContent::Text("go on".to_string())]),
            ]),
            ..Context::default()
        };
        let body = request_body(claude(), &ctx);
        assert_eq!(body["system"], "you are capy");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "look at a.rs"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "let me read", "signature": "sig"},
                    {"type": "text", "text": "let me look"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "fn main() {}", "is_error": false},
                    {"type": "text", "text": "go on"},
                ]},
            ])
        );
    }

    #[test]
    fn tool_result_images_become_image_blocks() {
        let image = crate::llm::Image {
            mime: "image/png".into(),
            data: "iVBOR".into(),
        };
        let result = |content: &str| {
            Message::ToolResult(ToolResult {
                call_id: "toolu_1".into(),
                content: content.into(),
                is_error: false,
                images: vec![image.clone()],
            })
        };
        let ctx = Context {
            messages: shared(vec![result("a chart"), result("")]),
            ..Context::default()
        };
        let body = request_body(claude(), &ctx);
        let png = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR"}});
        assert_eq!(
            body["messages"][0]["content"][0]["content"],
            json!([{"type": "text", "text": "a chart"}, png])
        );
        // No empty text block when the tool only returned the image
        assert_eq!(body["messages"][0]["content"][1]["content"], json!([png]));
    }

    #[test]
    fn fallback_drops_earlier_thinking_and_tools() {
        let sse = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"start"}}

data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{}}}

data: {"type":"content_block_start","index":3,"content_block":{"type":"fallback","from":{"model":"a"},"to":{"model":"b"}}}

data: {"type":"content_block_start","index":4,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":"carrying on"}}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}

"#;
        let (_, reply) = replay(sse);
        assert_eq!(reply.tool_calls().count(), 0);
        assert_eq!(
            assistant_blocks(claude(), &reply),
            vec![
                json!({"type": "text", "text": "start"}),
                json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}),
                json!({"type": "text", "text": "carrying on"}),
            ]
        );
    }

    #[test]
    fn foreign_history_is_converted() {
        // Switched over from DeepSeek: thinking without a signature (not sent), odd characters in the tool id replaced
        let reply = AssistantMessage {
            content: vec![
                AssistantContent::Thinking {
                    text: "hmm".to_string(),
                    signature: None,
                },
                AssistantContent::ToolCall(ToolCall {
                    id: "call:1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!("{oops"),
                }),
            ],
            stop: StopReason::ToolUse,
        };
        assert_eq!(
            assistant_blocks(claude(), &reply),
            vec![json!({"type": "tool_use", "id": "call_1", "name": "read_file", "input": {}})]
        );
    }

    #[test]
    fn image_block() {
        let ctx = Context {
            messages: shared(vec![
                Message::User(vec![
                    UserContent::Text("look at this image".to_string()),
                    UserContent::Image {
                        mime: "image/png".to_string(),
                        data: "iVBOR".to_string(),
                    },
                ]),
                // Only an image, no text: no empty text block (the API would reject it)
                Message::User(vec![UserContent::Image {
                    mime: "image/jpeg".to_string(),
                    data: "AA".to_string(),
                }]),
            ]),
            ..Context::default()
        };
        assert_eq!(
            request_body(claude(), &ctx)["messages"],
            json!([{"role": "user", "content": [
                {"type": "text", "text": "look at this image"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "AA"}},
            ]}])
        );
    }

    #[test]
    fn error_event() {
        let mut partial = Partial::default();
        let event = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
        let error = partial.apply(claude(), &event).unwrap_err();
        let trouble = retry::trouble(&error).unwrap();
        assert_eq!(trouble.reason(), "Claude is overloaded");
        assert_eq!(error.to_string(), "Anthropic returned an error: Overloaded");
        let event =
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "No"}});
        let error = partial.apply(claude(), &event).unwrap_err();
        assert!(retry::trouble(&error).is_none());
    }

    #[test]
    fn stream_usage_from_message_start_and_cumulative_message_delta() {
        let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":120,"cache_creation_input_tokens":500,"cache_read_input_tokens":10000,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":null},"usage":{"output_tokens":10}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}

event: message_stop
data: {"type":"message_stop"}

"#;
        let (events, _) = replay(sse);
        let usages: Vec<Usage> = events
            .into_iter()
            .filter_map(|e| match e {
                StreamEvent::Usage(u) => Some(u),
                _ => None,
            })
            .collect();
        // message_start reports input/cache early; later cumulative message_delta events emit only the delta
        assert_eq!(
            usages,
            vec![
                Usage {
                    input: 120,
                    output: 1,
                    cache_read: 10_000,
                    cache_write: 500,
                },
                Usage {
                    input: 0,
                    output: 9,
                    cache_read: 0,
                    cache_write: 0,
                },
                Usage {
                    input: 0,
                    output: 32,
                    cache_read: 0,
                    cache_write: 0,
                },
            ]
        );
        let mut total = Usage::default();
        for u in usages {
            total.add(u);
        }
        assert_eq!(
            total,
            Usage {
                input: 120,
                output: 42,
                cache_read: 10_000,
                cache_write: 500,
            }
        );
    }

    #[test]
    fn sub_agents_share_the_cache_up_to_their_task() {
        let mut ctx = Context {
            system: "You look.".into(),
            ..Context::default()
        };
        assert_eq!(request_body(claude(), &ctx)["system"], "You look.");
        ctx.agent = Some("x".into());
        assert_eq!(
            request_body(claude(), &ctx)["system"],
            json!([{"type": "text", "text": "You look.", "cache_control": {"type": "ephemeral"}}])
        );
        // Unknown endpoints may not know the field
        let other = Model::new("compatible", "custom", Api::AnthropicMessages);
        assert_eq!(request_body(&other, &ctx)["system"], "You look.");
    }
}
