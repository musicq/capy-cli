//! Anthropic Messages 协议的适配器（Claude）。
//!
//! 和 OpenAI 格式差别最大的几处，正好用来检验统一层：
//! - system 是顶层字段，不是一条消息
//! - 工具结果不是单独的 role，而是放进下一条 user 消息的 tool_result 块
//! - 工具参数（input）是 JSON 对象，不是字符串
//! - 思考块带签名，要原样传回
//! - 流式事件按“内容块”组织：content_block_start / delta / stop

use std::sync::LazyLock;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};

use super::Provider;
use super::http;
use super::model::{Api, Model};
use super::sse::SseParser;
use super::stream::{EventSender, EventStream, StreamEvent};
use super::types::{
    AssistantContent, AssistantMessage, Context, Message, StopReason, ToolCall, ToolSpec,
    UserContent,
};

/// API 版本，放在请求头里
const API_VERSION: &str = "2026-10-21";
/// 被拒绝时换模型接手（fallbacks）是 beta 功能，要在请求头里声明
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub static PROVIDER: LazyLock<AnthropicMessages> = LazyLock::new(|| AnthropicMessages {
    http: reqwest::Client::new(),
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
    let mut request = http
        .post(format!("{}/v1/messages", model.base_url))
        .header("anthropic-version", API_VERSION)
        .json(body);
    if model.compat.refusal_fallbacks {
        request = request.header("anthropic-beta", FALLBACK_BETA);
    }
    let request = authorize(request, model).await?;
    let mut response = http::send(request, model).await?;

    let mut sse = SseParser::default();
    let mut partial = Partial::default();
    while let Some(bytes) = response.chunk().await.context("读回复时连接断了")? {
        for data in sse.push(&bytes) {
            let event: Value =
                serde_json::from_str(&data).with_context(|| format!("看不懂这段回复：{data}"))?;
            for event in partial.apply(&event)? {
                tx.send(event).await?;
            }
        }
    }
    tx.send(StreamEvent::Done(partial.finish())).await
}

/// 有 API key 就用 key（x-api-key 头）；没有的话试试 `ant auth login` 登录过的账号，
/// 让 ant 给一个临时的 access token（Authorization: Bearer 头）
async fn authorize(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::RequestBuilder> {
    if let Ok(key) = http::api_key(model) {
        return Ok(request.header("x-api-key", key));
    }
    let output = tokio::process::Command::new("ant")
        .args(["auth", "print-credentials", "--access-token"])
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Ok(request.bearer_auth(token))
        }
        _ => bail!(
            "没有 Claude 的凭据：运行 `ant auth login` 登录，或者设置环境变量 {}",
            model.api_key_env
        ),
    }
}

// ---- 统一类型 → 请求 JSON ----

fn request_body(model: &Model, ctx: &Context) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for message in &ctx.messages {
        match message {
            Message::User(content) => {
                let blocks = content
                    .iter()
                    .filter_map(|block| match block {
                        // 空的文字块 API 会拒绝（只发了图片、没写字的时候）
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
                let blocks = assistant_blocks(reply);
                // 空的回复会被 API 拒绝，跳过
                if !blocks.is_empty() {
                    push_message(&mut messages, "assistant", blocks);
                }
            }
            // 工具结果放进 user 消息
            Message::ToolResult(result) => {
                let content = if result.content.is_empty() {
                    "(no output)"
                } else {
                    &result.content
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
        "max_tokens": model.max_tokens.unwrap_or(16_000),
        "stream": true,
        "messages": messages,
        // 思考的摘要也发回来，界面才有东西显示（默认是空的）
        "thinking": {"type": "adaptive", "display": "summarized"},
        // 自动缓存：agent 每次请求都带着整段历史，缓存命中的部分便宜很多
        "cache_control": {"type": "ephemeral"},
    });
    if !ctx.system.is_empty() {
        body["system"] = ctx.system.clone().into();
    }
    if !ctx.tools.is_empty() {
        body["tools"] = ctx.tools.iter().map(tool_json).collect();
    }
    if let Some(effort) = model.effort {
        body["output_config"] = json!({"effort": effort});
    }
    if model.compat.refusal_fallbacks {
        body["fallbacks"] = "default".into();
    }
    body
}

/// 同一个角色连着的两条消息合成一条：
/// 好几个工具结果要放在同一条 user 消息里，后面紧跟的用户输入也并进去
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

fn assistant_blocks(reply: &AssistantMessage) -> Vec<Value> {
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) if !text.is_empty() => {
                Some(json!({"type": "text", "text": text}))
            }
            AssistantContent::Text(_) => None,
            // 带签名的思考块原样送回。没有签名的（来自 DeepSeek 等别家）Anthropic 不认，不发
            AssistantContent::Thinking {
                text,
                signature: Some(signature),
            } => Some(json!({"type": "thinking", "thinking": text, "signature": signature})),
            AssistantContent::Thinking { .. } => None,
            AssistantContent::ToolCall(call) => {
                // 参数是坏 JSON 时（存成了字符串），只能发一个空对象，工具结果里会说明哪里错了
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
            } => Some(block.clone()),
            AssistantContent::Opaque { .. } => None,
        })
        .collect()
}

/// Anthropic 要求工具调用 id 只有字母、数字、_ 和 -。
/// 中途从别家模型换过来时，那边生成的 id 可能有别的字符，换成 _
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
        // 参数边生成边发过来，写大文件时不用干等。
        // 拼完后我们自己用 serde 严格解析，解析不了就当坏 JSON 处理
        "eager_input_streaming": true,
    })
}

// ---- SSE 事件 → 统一事件 ----

/// 拼到一半的一个内容块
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
    /// 不认识的块，原样留着
    Opaque(Value),
}

/// 拼到一半的回复。块按流里的 index 存；被丢掉的块是 None
#[derive(Default)]
struct Partial {
    blocks: Vec<Option<Block>>,
    stop_reason: Option<String>,
}

impl Partial {
    /// 事件的 JSON 结构变化多，这里直接按字段取，不为每种事件定义 struct
    fn apply(&mut self, event: &Value) -> anyhow::Result<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let index = event["index"].as_u64().unwrap_or(0) as usize;
        match event["type"].as_str().unwrap_or("") {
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
                        // 原来的模型拒绝了，换了一个模型接着写。按规定，送回去时
                        // fallback 块之前的思考块和工具调用都不要（那些工具调用也不能执行），
                        // 文字留着，fallback 块本身原样留在原位置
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
            }
            "error" => {
                let message = event["error"]["message"].as_str().unwrap_or("未知错误");
                return Err(anyhow!("Anthropic 返回错误：{message}"));
            }
            // message_start、content_block_stop、message_stop、ping：没有要处理的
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

/// 拼好的参数字符串解析成对象。没有参数时是空字符串；坏 JSON 原样留成字符串，交给工具报错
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
        Some(other) => StopReason::Other(other.to_string()),
        None => StopReason::Other("(没有 stop_reason)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ToolResult, find};

    fn claude() -> &'static Model {
        find("anthropic/claude-opus-5-5").unwrap()
    }

    fn replay(sse_text: &str) -> (Vec<StreamEvent>, AssistantMessage) {
        let mut parser = SseParser::default();
        let mut partial = Partial::default();
        let mut events = Vec::new();
        for bytes in sse_text.as_bytes().chunks(7) {
            for data in parser.push(bytes) {
                let event: Value = serde_json::from_str(&data).unwrap();
                events.extend(partial.apply(&event).unwrap());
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
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"读一下"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"我看看"}}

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
        assert_eq!(events.len(), 3);
        assert_eq!(reply.stop, StopReason::ToolUse);
        assert_eq!(reply.text(), "我看看");
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking { text, signature: Some(s) } if text == "读一下" && s == "sig"
        ));
        let call = reply.tool_calls().next().unwrap();
        assert_eq!(call.arguments, json!({"path": "a.rs"}));

        // 送回去：思考带签名、tool_use 的 input 是对象、工具结果和后面的用户输入并成一条 user 消息
        let ctx = Context {
            system: "你是 wren".to_string(),
            messages: vec![
                Message::User(vec![UserContent::Text("看看 a.rs".to_string())]),
                Message::Assistant(reply),
                Message::ToolResult(ToolResult {
                    call_id: "toolu_1".to_string(),
                    content: "fn main() {}".to_string(),
                    is_error: false,
                }),
                Message::User(vec![UserContent::Text("继续".to_string())]),
            ],
            tools: Vec::new(),
        };
        let body = request_body(claude(), &ctx);
        assert_eq!(body["system"], "你是 wren");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "看看 a.rs"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "读一下", "signature": "sig"},
                    {"type": "text", "text": "我看看"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "fn main() {}", "is_error": false},
                    {"type": "text", "text": "继续"},
                ]},
            ])
        );
    }

    #[test]
    fn fallback_drops_earlier_thinking_and_tools() {
        let sse = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"开头"}}

data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{}}}

data: {"type":"content_block_start","index":3,"content_block":{"type":"fallback","from":{"model":"a"},"to":{"model":"b"}}}

data: {"type":"content_block_start","index":4,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":"接着写"}}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}

"#;
        let (_, reply) = replay(sse);
        assert_eq!(reply.tool_calls().count(), 0);
        assert_eq!(
            assistant_blocks(&reply),
            vec![
                json!({"type": "text", "text": "开头"}),
                json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}),
                json!({"type": "text", "text": "接着写"}),
            ]
        );
    }

    #[test]
    fn foreign_history_is_converted() {
        // 从 DeepSeek 换过来：思考没有签名（不发），工具 id 里的怪字符换掉
        let reply = AssistantMessage {
            content: vec![
                AssistantContent::Thinking {
                    text: "想".to_string(),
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
            assistant_blocks(&reply),
            vec![json!({"type": "tool_use", "id": "call_1", "name": "read_file", "input": {}})]
        );
    }

    #[test]
    fn image_block() {
        let ctx = Context {
            messages: vec![
                Message::User(vec![
                    UserContent::Text("看这张图".to_string()),
                    UserContent::Image {
                        mime: "image/png".to_string(),
                        data: "iVBOR".to_string(),
                    },
                ]),
                // 只有图、没有文字：不塞空的文字块（API 会拒绝）
                Message::User(vec![UserContent::Image {
                    mime: "image/jpeg".to_string(),
                    data: "AA".to_string(),
                }]),
            ],
            ..Context::default()
        };
        assert_eq!(
            request_body(claude(), &ctx)["messages"],
            json!([{"role": "user", "content": [
                {"type": "text", "text": "看这张图"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "AA"}},
            ]}])
        );
    }

    #[test]
    fn error_event() {
        let mut partial = Partial::default();
        let event = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
        assert!(partial.apply(&event).is_err());
    }
}
