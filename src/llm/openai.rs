//! Adapter for the OpenAI Chat Completions protocol. DeepSeek uses it.
//!
//! It does just two things: turn the unified types into request JSON, and turn the pieces of JSON in the SSE stream back into unified events.

use std::sync::LazyLock;

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::Provider;
use super::http;
use super::model::Model;
use super::sse::SseParser;
use super::stream::{EventSender, EventStream, StreamEvent};
use super::types::{
    AssistantContent, AssistantMessage, Context, Message, StopReason, ToolCall, ToolResult,
    ToolSpec, Usage, UserContent,
};

/// One adapter shared by the whole program. LazyLock: created on first use, reused after that
pub static PROVIDER: LazyLock<OpenAiCompletions> = LazyLock::new(|| OpenAiCompletions {
    http: http::client(),
});

pub struct OpenAiCompletions {
    /// reqwest::Client has a connection pool inside; create one and keep reusing it
    http: reqwest::Client,
}

impl Provider for OpenAiCompletions {
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream {
        // The synchronous part: while ctx is still borrowed, turn it into JSON. The background task only takes this JSON and doesn't borrow ctx,
        // so it meets the 'static requirement of tokio::spawn
        let body = request_body(model, ctx);
        // reqwest::Client is an Arc inside, so clone is cheap and it's still the same connection pool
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

/// Send the request, emit delta events while reading the SSE, and finally emit Done
async fn run(
    http: &reqwest::Client,
    model: &Model,
    body: &Value,
    tx: &EventSender,
) -> anyhow::Result<()> {
    let request = http
        .post(format!("{}/chat/completions", model.base_url))
        .bearer_auth(http::api_key(model)?)
        .json(body);
    let mut response = http::send(request, model).await?;

    let is_stream = http::is_stream(&response);

    let mut sse = SseParser::default();
    let mut partial = Partial::default();
    let mut any = false;
    // chunk() gives one chunk of received bytes at a time, which may be half an event or several events; SseParser splits them
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|e| http::network(model, "connection lost while reading the reply", e))?
    {
        for data in sse.push(&bytes) {
            // The last event of the stream, nothing follows
            if data == "[DONE]" {
                any = true;
                continue;
            }
            any = true;
            let chunk: Chunk = serde_json::from_str(&data)
                .with_context(|| format!("could not understand this part of the reply: {data}"))?;
            for event in partial.apply(model, chunk) {
                tx.send(event).await?;
            }
        }
    }
    if is_stream && !any {
        return Err(http::no_reply(model));
    }
    tx.send(StreamEvent::Done(partial.finish())).await
}

// ---- Unified types -> request JSON ----

/// The request body has many fields, some optional; building it with the json! macro is clearer than defining a pile of structs
fn request_body(model: &Model, ctx: &Context) -> Value {
    let mut messages = Vec::new();
    if !ctx.system.is_empty() {
        messages.push(json!({"role": "system", "content": ctx.system}));
    }
    // Tool messages only carry text here. Images from tool results follow the batch's tool messages in one
    // user message (a user message between them would break the batch)
    let mut tool_images = Vec::new();
    for message in &ctx.messages {
        if !matches!(**message, Message::ToolResult(_)) {
            flush_tool_images(&mut messages, &mut tool_images);
        }
        match &**message {
            Message::User(content) => {
                messages.push(json!({"role": "user", "content": user_content(content)}));
            }
            Message::Assistant(reply) => {
                // Some APIs reject an empty reply (which can happen after errors), so skip it
                if !reply.content.is_empty() {
                    messages.push(assistant_json(model, reply));
                }
            }
            Message::ToolResult(result) => {
                messages.push(tool_result_json(result, model.vision));
                if model.vision && !result.images.is_empty() {
                    tool_images.push(json!({
                        "type": "text",
                        "text": format!("Images returned by tool call {}:", result.call_id),
                    }));
                    tool_images.extend(result.images.iter().map(|image| {
                        json!({
                            "type": "image_url",
                            "image_url": {"url": format!("data:{};base64,{}", image.mime, image.data)},
                        })
                    }));
                }
            }
        }
    }
    flush_tool_images(&mut messages, &mut tool_images);

    // stream: true -> the server sends the reply piece by piece over SSE;
    // include_usage asks DeepSeek and other OpenAI-compatible servers to attach usage on the final chunk
    let mut body = json!({
        "model": model.id,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !ctx.tools.is_empty() {
        body["tools"] = ctx.tools.iter().map(tool_json).collect();
    }
    if let Some(max_tokens) = model.output_limit(ctx.max_tokens) {
        body["max_tokens"] = max_tokens.into();
    }
    if let Some(effort) = model.request_effort(ctx.effort) {
        body["reasoning_effort"] = effort.into();
    }
    body
}

/// {"type": "function", "function": {name, description, parameters}}
fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        },
    })
}

/// With text only, content is a plain string (every compatible API accepts it, and it's simplest).
/// With images it becomes an array of blocks: each image is an image_url with a data URL
fn user_content(content: &[UserContent]) -> Value {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in content {
        match block {
            UserContent::Text(t) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            UserContent::Image { mime, data } => images.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{mime};base64,{data}")},
            })),
        }
    }
    if images.is_empty() {
        return Value::String(text);
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.extend(images);
    Value::Array(parts)
}

fn assistant_json(model: &Model, reply: &AssistantMessage) -> Value {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    for block in &reply.content {
        match block {
            AssistantContent::Text(t) => text.push_str(t),
            // Thinking from other vendors' models (e.g. Claude) is sent as thinking too; this protocol has no use for the signature
            AssistantContent::Thinking { text: t, .. } => thinking.push_str(t),
            AssistantContent::ToolCall(call) => {
                tool_calls.push(tool_call_json(call, reply.stop == StopReason::MaxTokens));
            }
            // Blocks specific to other protocols are no use here
            AssistantContent::Opaque { .. } => {}
        }
    }

    let mut message = json!({"role": "assistant", "content": text});
    if !tool_calls.is_empty() {
        // When it only calls tools and says nothing, content is null
        if text.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = Value::Array(tool_calls);
    }
    // DeepSeek: when the request has tools, the thinking of every earlier reply must be sent back unchanged, or it returns 400;
    // without tools it's ignored anyway. So always send it when there is some
    if let Some(field) = model.compat.reasoning_field
        && !thinking.is_empty()
    {
        message[field] = Value::String(thinking);
    }
    message
}

/// {"id", "type": "function", "function": {"name", "arguments": "a JSON string"}}
fn tool_call_json(call: &ToolCall, cut_off: bool) -> Value {
    // Keep the call id for its result, but don't replay a potentially huge half-written
    // JSON object on every retry. The result explains why the call didn't run.
    let arguments = match &call.arguments {
        Value::String(_) if cut_off => "{}".to_string(),
        Value::String(raw) => raw.clone(),
        other => other.to_string(),
    };
    json!({
        "id": call.id,
        "type": "function",
        "function": {"name": call.name, "arguments": arguments},
    })
}

fn tool_result_json(result: &ToolResult, vision: bool) -> Value {
    let mut content = result.text_for(vision);
    // Some APIs don't accept empty content; the images follow in a user message
    if content.is_empty() {
        content.push_str("(see the images below)");
    }
    json!({"role": "tool", "tool_call_id": result.call_id, "content": content})
}

fn flush_tool_images(messages: &mut Vec<Value>, images: &mut Vec<Value>) {
    if !images.is_empty() {
        messages.push(json!({"role": "user", "content": std::mem::take(images)}));
    }
}

// ---- JSON in the SSE -> unified events ----

/// Each event in the stream is a piece of JSON like this. Only the fields we care about; serde ignores the rest
#[derive(Deserialize)]
struct Chunk {
    /// Some services send a final event with empty choices that only carries usage
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    /// Token usage attached to the final chunk (null on earlier chunks when include_usage is true)
    usage: Option<ChunkUsage>,
}

/// DeepSeek reports prompt_cache_hit_tokens and prompt_cache_miss_tokens (whose sum is prompt_tokens);
/// standard OpenAI-compatible servers report prompt_tokens and prompt_tokens_details.cached_tokens.
/// https://api-docs.deepseek.com/api/create-chat-completion/
#[derive(Deserialize)]
struct ChunkUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_cache_hit_tokens: Option<u64>,
    prompt_cache_miss_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: Delta,
    finish_reason: Option<String>,
}

/// The newly added content in this piece
#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<DeltaToolCall>>,
    /// All other fields end up here. The name of the thinking field differs between vendors (see Compat), so it can't be a fixed struct field
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// Tool calls also come in pieces: the first carries the id and name, every later one a chunk of the arguments string;
/// index tells which tool call it belongs to
#[derive(Deserialize)]
struct DeltaToolCall {
    index: usize,
    id: Option<String>,
    function: Option<DeltaFunction>,
}

#[derive(Deserialize)]
struct DeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

/// A reply assembled halfway
#[derive(Default)]
struct Partial {
    thinking: String,
    text: String,
    tools: Vec<PartialTool>,
    finish_reason: Option<String>,
    /// Cumulative usage already forwarded for this reply
    reported_usage: Usage,
}

#[derive(Default)]
struct PartialTool {
    id: String,
    name: String,
    /// The pieces of the arguments string joined; only parseable as JSON once the stream ends
    arguments: String,
}

impl Partial {
    /// Add one delta, returning the events to send to the layer above
    fn apply(&mut self, model: &Model, chunk: Chunk) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        for choice in chunk.choices {
            let mut delta = choice.delta;
            if let Some(field) = model.compat.reasoning_field
                && let Some(Value::String(thinking)) = delta.rest.remove(field)
                && !thinking.is_empty()
            {
                self.thinking.push_str(&thinking);
                events.push(StreamEvent::ThinkingDelta(thinking));
            }
            if let Some(text) = delta.content
                && !text.is_empty()
            {
                self.text.push_str(&text);
                events.push(StreamEvent::TextDelta(text));
            }
            for call in delta.tool_calls.unwrap_or_default() {
                if self.tools.len() <= call.index {
                    self.tools.resize_with(call.index + 1, PartialTool::default);
                }
                let tool = &mut self.tools[call.index];
                if let Some(id) = call.id {
                    tool.id = id;
                }
                if let Some(function) = call.function {
                    if let Some(name) = function.name
                        && tool.name.is_empty()
                    {
                        tool.name = name.clone();
                        events.push(StreamEvent::ToolCallStart { name });
                    }
                    if let Some(arguments) = function.arguments {
                        tool.arguments.push_str(&arguments);
                    }
                }
            }
            if choice.finish_reason.is_some() {
                self.finish_reason = choice.finish_reason;
            }
        }
        if let Some(usage) = chunk.usage {
            let cache_read = usage
                .prompt_cache_hit_tokens
                .or_else(|| {
                    usage
                        .prompt_tokens_details
                        .as_ref()
                        .and_then(|details| details.cached_tokens)
                })
                .unwrap_or(0);
            let input = usage
                .prompt_cache_miss_tokens
                .unwrap_or_else(|| usage.prompt_tokens.unwrap_or(0).saturating_sub(cache_read));
            let output = usage.completion_tokens.unwrap_or(0);
            let cumulative = Usage {
                input: self.reported_usage.input.max(input),
                output: self.reported_usage.output.max(output),
                cache_read: self.reported_usage.cache_read.max(cache_read),
                cache_write: self.reported_usage.cache_write,
            };
            let delta = cumulative.saturating_sub(self.reported_usage);
            self.reported_usage = cumulative;
            if !delta.is_empty() {
                events.push(StreamEvent::Usage(delta));
            }
        }
        events
    }

    /// The stream ended: assemble the complete reply
    fn finish(self) -> AssistantMessage {
        let mut content = Vec::new();
        if !self.thinking.is_empty() {
            content.push(AssistantContent::Thinking {
                text: self.thinking,
                signature: None,
            });
        }
        if !self.text.is_empty() {
            content.push(AssistantContent::Text(self.text));
        }
        for tool in self.tools {
            content.push(AssistantContent::ToolCall(ToolCall {
                id: tool.id,
                name: tool.name,
                arguments: parse_arguments(tool.arguments),
            }));
        }
        AssistantMessage {
            content,
            stop: stop_reason(self.finish_reason.as_deref()),
        }
    }
}

/// Parse arguments given as a JSON string into an object. Models occasionally write bad JSON: instead of failing,
/// keep the raw string, and when running the tool tell the model "the arguments are not valid JSON" so it can retry itself
fn parse_arguments(raw: String) -> Value {
    // For tools without arguments, some models send an empty string
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
}

fn stop_reason(finish_reason: Option<&str>) -> StopReason {
    match finish_reason {
        Some("stop") => StopReason::EndTurn,
        Some("tool_calls") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal,
        Some(other) => StopReason::Other(other.to_string()),
        None => StopReason::Other("(no finish_reason)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::shared;
    use crate::llm::{DEFAULT_MODEL, find};

    fn deepseek() -> &'static Model {
        find(DEFAULT_MODEL).unwrap()
    }

    fn user(text: &str) -> Message {
        Message::User(vec![UserContent::Text(text.to_string())])
    }

    /// Feed in some SSE text, deliberately cut into 7-byte chunks, like the network splitting it anywhere
    fn replay(sse_text: &str) -> (Vec<StreamEvent>, AssistantMessage) {
        let mut parser = SseParser::default();
        let mut partial = Partial::default();
        let mut events = Vec::new();
        for bytes in sse_text.as_bytes().chunks(7) {
            for data in parser.push(bytes) {
                if data != "[DONE]" {
                    events.extend(partial.apply(deepseek(), serde_json::from_str(&data).unwrap()));
                }
            }
        }
        (events, partial.finish())
    }

    #[test]
    fn deepseek_request_uses_supported_session_effort_or_high_by_default() {
        for id in ["deepseek-flash", "deepseek-v4-pro"] {
            let model = find(&format!("deepseek/{id}")).unwrap();
            assert_eq!(model.efforts, ["none", "low", "high", "max"]);
            for (effort, expected) in [
                (None, "high"),
                (Some("none"), "none"),
                (Some("low"), "low"),
                (Some("high"), "high"),
                (Some("max"), "max"),
                (Some("xhigh"), "high"),
            ] {
                let ctx = Context {
                    effort,
                    messages: shared(vec![user("hi")]),
                    ..Context::default()
                };
                assert_eq!(
                    request_body(model, &ctx),
                    json!({
                        "model": id,
                        "max_tokens": 393_216,
                        "reasoning_effort": expected,
                        "messages": [{"role": "user", "content": "hi"}],
                        "stream": true,
                        "stream_options": {"include_usage": true},
                    })
                );
            }
        }
    }

    #[test]
    fn unsupported_model_omits_effort_even_with_an_override() {
        let model = Model::new("custom", "plain", crate::llm::Api::OpenAiCompletions);
        let ctx = Context {
            effort: Some("high"),
            ..Context::default()
        };
        assert!(request_body(&model, &ctx).get("reasoning_effort").is_none());
    }

    #[test]
    fn system_prompt_and_thinking_are_sent() {
        let reply = AssistantMessage {
            content: vec![
                AssistantContent::Thinking {
                    text: "let me think".to_string(),
                    signature: None,
                },
                AssistantContent::Text("hi!".to_string()),
            ],
            stop: StopReason::EndTurn,
        };
        let ctx = Context {
            system: "you are capy".to_string(),
            messages: shared(vec![user("hi"), Message::Assistant(reply), user("bye")]),
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &ctx)["messages"],
            json!([
                {"role": "system", "content": "you are capy"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hi!", "reasoning_content": "let me think"},
                {"role": "user", "content": "bye"},
            ])
        );
    }

    #[test]
    fn image_content_becomes_parts() {
        let ctx = Context {
            messages: shared(vec![Message::User(vec![
                UserContent::Text("why is this button crooked".to_string()),
                UserContent::Image {
                    mime: "image/png".to_string(),
                    data: "iVBOR".to_string(),
                },
            ])]),
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &ctx)["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"type": "text", "text": "why is this button crooked"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR"}},
                ],
            }])
        );

        // Only an image, no text: no text block, just one image block
        let only_image = Context {
            messages: shared(vec![Message::User(vec![UserContent::Image {
                mime: "image/jpeg".to_string(),
                data: "AA".to_string(),
            }])]),
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &only_image)["messages"][0]["content"],
            json!([{"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA"}}])
        );
    }

    #[test]
    fn text_only_stream_has_no_empty_thinking_block() {
        let (events, reply) = replay(
            r#"data: {"choices":[{"delta":{"role":"assistant","content":null}}]}

data: {"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}]}

data: [DONE]

"#,
        );
        assert!(matches!(events.as_slice(), [StreamEvent::TextDelta(t)] if t == "hello"));
        assert!(matches!(reply.content.as_slice(), [AssistantContent::Text(t)] if t == "hello"));
        assert_eq!(
            assistant_json(deepseek(), &reply),
            json!({"role":"assistant","content":"hello"})
        );
    }

    #[test]
    fn stream_text_and_thinking() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null,\"reasoning_content\":\"let me\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\" think\"}}]}\n\n",
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, reply) = replay(sse);
        assert!(matches!(&events[0], StreamEvent::ThinkingDelta(t) if t == "let me"));
        assert!(matches!(&events[2], StreamEvent::TextDelta(t) if t == "hi"));
        assert!(matches!(
            events[4],
            StreamEvent::Usage(Usage {
                input: 5,
                output: 0,
                cache_read: 0,
                cache_write: 0,
            })
        ));
        assert_eq!(events.len(), 5);
        assert_eq!(reply.text(), "hi!");
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking { text, .. } if text == "let me think"
        ));
    }

    #[test]
    fn tool_round_trip() {
        // The model calls two tools, with the arguments arriving chunk by chunk; the second one's arguments are bad JSON
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\": \"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_2\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{oops\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, reply) = replay(sse);
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], StreamEvent::ToolCallStart { name } if name == "read_file"));
        assert_eq!(reply.stop, StopReason::ToolUse);
        let calls: Vec<_> = reply.tool_calls().collect();
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments, json!({"path": "a.rs"}));
        // Bad JSON is kept as is
        assert_eq!(calls[1].arguments, json!("{oops"));

        // The next request: with the tool definitions, the calls just made and the tool results
        let ctx = Context {
            messages: shared(vec![
                Message::Assistant(reply),
                Message::ToolResult(ToolResult {
                    call_id: "call_1".to_string(),
                    content: String::new(),
                    is_error: false,
                    images: Vec::new(),
                }),
            ]),
            tools: vec![ToolSpec {
                name: "read_file".to_string(),
                description: "read a file".to_string(),
                parameters: json!({"type": "object"}),
            }],
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &ctx),
            json!({
                "model": "deepseek-flash",
                "max_tokens": 393_216,
                "reasoning_effort": "high",
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": [
                    {"role": "assistant", "content": null, "tool_calls": [
                        {"id": "call_1", "type": "function",
                         "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}},
                        {"id": "call_2", "type": "function",
                         "function": {"name": "read_file", "arguments": "{oops"}},
                    ]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "(no output)"},
                ],
                "tools": [{"type": "function", "function": {
                    "name": "read_file", "description": "read a file", "parameters": {"type": "object"},
                }}],
            })
        );
    }

    #[test]
    fn cutoff_replays_thinking_and_call_id_without_partial_json() {
        let sse = r#"data: {"choices":[{"delta":{"reasoning_content":"planning"}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{\"path\":"}}]},"finish_reason":"length"}]}

"#;
        let (_, reply) = replay(sse);
        let message = assistant_json(deepseek(), &reply);
        assert_eq!(message["reasoning_content"], "planning");
        assert_eq!(message["tool_calls"][0]["id"], "call_1");
        assert_eq!(message["tool_calls"][0]["function"]["arguments"], "{}");
    }

    #[test]
    fn truncated_response() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"half writ\"},\"finish_reason\":\"length\"}]}\n\n";
        let (_, reply) = replay(sse);
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(reply.content.len(), 1);
    }

    #[test]
    fn tool_result_images_follow_the_batch_in_a_user_message() {
        let image = crate::llm::Image {
            mime: "image/png".into(),
            data: "iVBOR".into(),
        };
        let result = |id: &str, images: Vec<crate::llm::Image>| {
            Message::ToolResult(ToolResult {
                call_id: id.into(),
                content: String::new(),
                is_error: false,
                images,
            })
        };
        let ctx = Context {
            messages: shared(vec![
                result("a", vec![image.clone()]),
                result("b", Vec::new()),
                Message::User(vec![UserContent::Text("next".into())]),
            ]),
            ..Context::default()
        };
        // Flash has vision: both tool messages first, then the images, then the user's text
        let body = request_body(find("deepseek/deepseek-flash").unwrap(), &ctx);
        assert_eq!(
            body["messages"],
            json!([
                {"role": "tool", "tool_call_id": "a", "content": "(see the images below)"},
                {"role": "tool", "tool_call_id": "b", "content": "(no output)"},
                {"role": "user", "content": [
                    {"type": "text", "text": "Images returned by tool call a:"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR"}},
                ]},
                {"role": "user", "content": "next"},
            ])
        );
        // Pro can't see images: a note instead, and no user message
        let body = request_body(find("deepseek/deepseek-v4-pro").unwrap(), &ctx);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[0]["content"],
            "[1 image not shown: this model can't see images]"
        );
    }

    #[test]
    fn deepseek_stream_maps_cache_hit_and_miss_tokens() {
        // DeepSeek sends usage: null on intermediate chunks and attaches usage to the final chunk with finish_reason
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":null}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1024,\"completion_tokens\":150,\"total_tokens\":1174,\"prompt_cache_hit_tokens\":1000,\"prompt_cache_miss_tokens\":24,\"prompt_tokens_details\":{\"cached_tokens\":1000}}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, reply) = replay(sse);
        assert_eq!(reply.text(), "ok");
        assert_eq!(reply.stop, StopReason::EndTurn);
        let usages: Vec<Usage> = events
            .into_iter()
            .filter_map(|e| match e {
                StreamEvent::Usage(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(
            usages,
            vec![Usage {
                input: 24,
                output: 150,
                cache_read: 1000,
                cache_write: 0,
            }]
        );
    }

    #[test]
    fn openai_cached_tokens_fallback() {
        // Standard OpenAI-compatible servers report cached_tokens under prompt_tokens_details without hit/miss fields
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":800}}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, _) = replay(sse);
        let usages: Vec<Usage> = events
            .into_iter()
            .filter_map(|e| match e {
                StreamEvent::Usage(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(
            usages,
            vec![Usage {
                input: 200,
                output: 50,
                cache_read: 800,
                cache_write: 0,
            }]
        );
    }
}
