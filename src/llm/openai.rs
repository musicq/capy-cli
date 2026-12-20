//! OpenAI Chat Completions 协议的适配器。DeepSeek 用的就是它。
//!
//! 只做两件事：把统一类型转成请求 JSON，把 SSE 流里的一段段 JSON 转回统一事件。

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
    ToolSpec, UserContent,
};

/// 全程序共用一个适配器。LazyLock：第一次用到时才创建，之后一直复用
pub static PROVIDER: LazyLock<OpenAiCompletions> = LazyLock::new(|| OpenAiCompletions {
    http: reqwest::Client::new(),
});

pub struct OpenAiCompletions {
    /// reqwest::Client 内部有连接池，建一个反复用
    http: reqwest::Client,
}

impl Provider for OpenAiCompletions {
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream {
        // 同步部分：趁 ctx 还借着，先转成 JSON。后台任务只拿走这个 JSON，不再借用 ctx，
        // 所以满足 tokio::spawn 要求的 'static
        let body = request_body(model, ctx);
        // reqwest::Client 内部是 Arc，clone 很便宜，还是同一个连接池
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

/// 发请求，一边读 SSE 一边把增量事件发出去，最后发 Done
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

    let mut sse = SseParser::default();
    let mut partial = Partial::default();
    // chunk() 每次给一块收到的字节，可能是半个事件，也可能是好几个事件，交给 SseParser 切分
    while let Some(bytes) = response.chunk().await.context("读回复时连接断了")? {
        for data in sse.push(&bytes) {
            // 流的最后一个事件，后面没东西了
            if data == "[DONE]" {
                continue;
            }
            let chunk: Chunk =
                serde_json::from_str(&data).with_context(|| format!("看不懂这段回复：{data}"))?;
            for event in partial.apply(model, chunk) {
                tx.send(event).await?;
            }
        }
    }
    tx.send(StreamEvent::Done(partial.finish())).await
}

// ---- 统一类型 → 请求 JSON ----

/// 请求体字段多、还有可选的，用 json! 宏拼比定义一堆 struct 直观
fn request_body(model: &Model, ctx: &Context) -> Value {
    let mut messages = Vec::new();
    if !ctx.system.is_empty() {
        messages.push(json!({"role": "system", "content": ctx.system}));
    }
    for message in &ctx.messages {
        match message {
            Message::User(content) => {
                messages.push(json!({"role": "user", "content": user_content(content)}));
            }
            Message::Assistant(reply) => {
                // 空的回复（出错时可能出现）有的 API 会拒绝，直接跳过
                if !reply.content.is_empty() {
                    messages.push(assistant_json(model, reply));
                }
            }
            Message::ToolResult(result) => messages.push(tool_result_json(result)),
        }
    }

    // stream: true → 服务器用 SSE 一段一段地发回复
    let mut body = json!({"model": model.id, "messages": messages, "stream": true});
    if !ctx.tools.is_empty() {
        body["tools"] = ctx.tools.iter().map(tool_json).collect();
    }
    if let Some(max_tokens) = model.max_tokens {
        body["max_tokens"] = max_tokens.into();
    }
    if let Some(effort) = model.effort {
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

/// 只有文字的时候 content 直接是字符串（各家兼容接口都认，也最省事）。
/// 有图片时改成块数组：图片是 data URL 形式的 image_url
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
            // 别家模型（比如 Claude）的思考也当成思考内容传，签名这个协议用不上
            AssistantContent::Thinking { text: t, .. } => thinking.push_str(t),
            AssistantContent::ToolCall(call) => tool_calls.push(tool_call_json(call)),
            // 别的协议特有的块，这里用不上
            AssistantContent::Opaque { .. } => {}
        }
    }

    let mut message = json!({"role": "assistant", "content": text});
    if !tool_calls.is_empty() {
        // 只调用工具、不说话的时候 content 用 null
        if text.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = Value::Array(tool_calls);
    }
    // DeepSeek：请求带 tools 时，之前每条回复的思考都必须原样传回，不然返回 400；
    // 不带 tools 时传了也会被忽略。所以有就总是传
    if let Some(field) = model.compat.reasoning_field
        && !thinking.is_empty()
    {
        message[field] = Value::String(thinking);
    }
    message
}

/// {"id", "type": "function", "function": {"name", "arguments": "JSON 字符串"}}
fn tool_call_json(call: &ToolCall) -> Value {
    // 这个协议里 arguments 是一个字符串，里面装着 JSON。当初解析失败存下来的原字符串原样送回
    let arguments = match &call.arguments {
        Value::String(raw) => raw.clone(),
        other => other.to_string(),
    };
    json!({
        "id": call.id,
        "type": "function",
        "function": {"name": call.name, "arguments": arguments},
    })
}

fn tool_result_json(result: &ToolResult) -> Value {
    // 有的 API 不接受空的 content
    let content = if result.content.is_empty() {
        "(no output)"
    } else {
        &result.content
    };
    json!({"role": "tool", "tool_call_id": result.call_id, "content": content})
}

// ---- SSE 里的 JSON → 统一事件 ----

/// 流里每个事件是这样一段 JSON。只写我们关心的字段，其他字段 serde 会忽略
#[derive(Deserialize)]
struct Chunk {
    /// 有的服务最后会发一个 choices 为空、只带用量的事件
    #[serde(default)]
    choices: Vec<ChunkChoice>,
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: Delta,
    finish_reason: Option<String>,
}

/// 这一小段新增的内容
#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<DeltaToolCall>>,
    /// 其他字段都收在这里。思考内容的字段名各家不一样（看 Compat），没法写死成 struct 字段
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// 工具调用也是一段段来的：第一段带 id 和名字，后面每段带一截参数字符串，
/// 靠 index 知道是第几个工具调用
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

/// 拼到一半的回复
#[derive(Default)]
struct Partial {
    thinking: String,
    text: String,
    tools: Vec<PartialTool>,
    finish_reason: Option<String>,
}

#[derive(Default)]
struct PartialTool {
    id: String,
    name: String,
    /// 参数字符串的片段拼起来，等流结束才能当 JSON 解析
    arguments: String,
}

impl Partial {
    /// 把一段增量拼进来，返回要发给上层的事件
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
        events
    }

    /// 流结束了，拼成完整的回复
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

/// 把 JSON 字符串形式的参数解析成对象。模型偶尔会写出坏 JSON：这时不报错中断，
/// 原字符串存下来，执行工具时告诉模型“参数不是合法 JSON”，让它自己重试
fn parse_arguments(raw: String) -> Value {
    // 不带参数的工具，有的模型会给空字符串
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
        None => StopReason::Other("(没有 finish_reason)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{DEFAULT_MODEL, find};

    fn deepseek() -> &'static Model {
        find(DEFAULT_MODEL).unwrap()
    }

    fn user(text: &str) -> Message {
        Message::User(vec![UserContent::Text(text.to_string())])
    }

    /// 把一段 SSE 文字喂进去，故意切成 7 字节一块，模拟网络上随便断开的样子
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
    fn request_json() {
        let ctx = Context {
            messages: vec![user("你好")],
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &ctx),
            json!({
                "model": "deepseek-flash",
                "messages": [{"role": "user", "content": "你好"}],
                "stream": true,
            })
        );
    }

    #[test]
    fn system_prompt_and_thinking_are_sent() {
        let reply = AssistantMessage {
            content: vec![
                AssistantContent::Thinking {
                    text: "想一想".to_string(),
                    signature: None,
                },
                AssistantContent::Text("你好！".to_string()),
            ],
            stop: StopReason::EndTurn,
        };
        let ctx = Context {
            system: "你是 wren".to_string(),
            messages: vec![user("你好"), Message::Assistant(reply), user("再见")],
            tools: Vec::new(),
        };
        assert_eq!(
            request_body(deepseek(), &ctx)["messages"],
            json!([
                {"role": "system", "content": "你是 wren"},
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": "你好！", "reasoning_content": "想一想"},
                {"role": "user", "content": "再见"},
            ])
        );
    }

    #[test]
    fn image_content_becomes_parts() {
        let ctx = Context {
            messages: vec![Message::User(vec![
                UserContent::Text("这个按钮为什么歪了".to_string()),
                UserContent::Image {
                    mime: "image/png".to_string(),
                    data: "iVBOR".to_string(),
                },
            ])],
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &ctx)["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"type": "text", "text": "这个按钮为什么歪了"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR"}},
                ],
            }])
        );

        // 只发图片、没写字：没有文字块，只有一个图片块
        let only_image = Context {
            messages: vec![Message::User(vec![UserContent::Image {
                mime: "image/jpeg".to_string(),
                data: "AA".to_string(),
            }])],
            ..Context::default()
        };
        assert_eq!(
            request_body(deepseek(), &only_image)["messages"][0]["content"],
            json!([{"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AA"}}])
        );
    }

    #[test]
    fn stream_text_and_thinking() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null,\"reasoning_content\":\"想\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\"一想\"}}]}\n\n",
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"！\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, reply) = replay(sse);
        assert!(matches!(&events[0], StreamEvent::ThinkingDelta(t) if t == "想"));
        assert!(matches!(&events[2], StreamEvent::TextDelta(t) if t == "你好"));
        assert_eq!(events.len(), 4);
        assert_eq!(reply.text(), "你好！");
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking { text, .. } if text == "想一想"
        ));
    }

    #[test]
    fn tool_round_trip() {
        // 模型要求调用两个工具，参数一截一截地来；第二个的参数是坏 JSON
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
        // 坏 JSON 原样留着
        assert_eq!(calls[1].arguments, json!("{oops"));

        // 下一次请求：带上工具定义、刚才的调用和工具结果
        let ctx = Context {
            system: String::new(),
            messages: vec![
                Message::Assistant(reply),
                Message::ToolResult(ToolResult {
                    call_id: "call_1".to_string(),
                    content: String::new(),
                    is_error: false,
                }),
            ],
            tools: vec![ToolSpec {
                name: "read_file".to_string(),
                description: "读文件".to_string(),
                parameters: json!({"type": "object"}),
            }],
        };
        assert_eq!(
            request_body(deepseek(), &ctx),
            json!({
                "model": "deepseek-flash",
                "stream": true,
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
                    "name": "read_file", "description": "读文件", "parameters": {"type": "object"},
                }}],
            })
        );
    }

    #[test]
    fn truncated_response() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"写到一半\"},\"finish_reason\":\"length\"}]}\n\n";
        let (_, reply) = replay(sse);
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(reply.content.len(), 1);
    }
}
